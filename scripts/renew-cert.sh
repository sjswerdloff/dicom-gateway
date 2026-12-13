#!/bin/bash
#
# EST Certificate Renewal for dicom-gateway (formerly dicom-broker)
#
# Checks the gateway's TLS certificate and renews it via EST /simplereenroll
# before it expires. Intended to run as a daily cron job or systemd timer.
#
# The gateway watches only its config file (it restarts when that file changes), not the
# certificate files, so a renewed certificate is not in use until the service restarts. So after installing a renewed certificate this script restarts the service with
#   dicom-gateway --config "$GATEWAY_CONFIG" service restart --scope "$SERVICE_SCOPE"
# Without GATEWAY_CONFIG it installs the certificate, says it is NOT in use yet, and exits 2.
#
# Usage: ./renew-cert.sh [--force]
# Exit: 0 nothing to do, or renewed and the service restarted; 1 error (nothing installed, or
#       the restart failed: the new certificate is installed but not in use); 2 installed, restart needed.
#
# Configuration: edit the variables below or set them as environment variables.
#
# Cron example (daily at 3am):
#   0 3 * * * GATEWAY_CONFIG=/etc/dicom-gateway/gateway.toml /opt/dicom-gateway/scripts/renew-cert.sh >> /var/log/dicom-gateway-renew.log 2>&1
#

set -euo pipefail

# ── Configuration ─────────────────────────────────────────────────────────────

# EST server
EST_SERVER="${EST_SERVER:-https://est-server:8443}"

# EST credentials (HTTP Basic auth for renewal)
EST_USERNAME="${EST_USERNAME:-device1}"
EST_PASSWORD="${EST_PASSWORD:-}"

# Certificate paths (must match the TLS paths in the gateway's config file)
CERT_DIR="${CERT_DIR:-/etc/dicom-gateway/certs}"
CERT_FILE="${CERT_DIR}/adapter.crt"
KEY_FILE="${CERT_DIR}/adapter.key"
CA_FILE="${CERT_DIR}/ca-trust.pem"

# The gateway: its config file (the one the service was installed with), binary, and service scope
GATEWAY_CONFIG="${GATEWAY_CONFIG:-}"
GATEWAY_BIN="${GATEWAY_BIN:-dicom-gateway}"
SERVICE_SCOPE="${SERVICE_SCOPE:-system}"   # user or system, as given to 'service install'

# Renew when certificate expires within this many seconds (default: 30 days)
RENEW_THRESHOLD="${RENEW_THRESHOLD:-2592000}"

# ── Helpers ───────────────────────────────────────────────────────────────────

log() { echo "[$(date -Iseconds)] $*"; }

die() { log "ERROR: $*" >&2; exit 1; }

# ── Pre-flight checks ────────────────────────────────────────────────────────

command -v openssl >/dev/null 2>&1 || die "openssl is required but not installed"
command -v curl    >/dev/null 2>&1 || die "curl is required but not installed"

[ -f "$CERT_FILE" ] || die "Certificate not found: $CERT_FILE"
[ -f "$KEY_FILE"  ] || die "Private key not found: $KEY_FILE"
[ -f "$CA_FILE"   ] || die "CA trust anchor not found: $CA_FILE"

if [ -z "$EST_PASSWORD" ]; then
    die "EST_PASSWORD must be set (export EST_PASSWORD=... or edit this script)"
fi

# ── Check expiry ──────────────────────────────────────────────────────────────

FORCE=false
if [ "${1:-}" = "--force" ]; then
    FORCE=true
fi

if [ "$FORCE" = false ]; then
    if openssl x509 -in "$CERT_FILE" -checkend "$RENEW_THRESHOLD" -noout 2>/dev/null; then
        EXPIRY=$(openssl x509 -in "$CERT_FILE" -enddate -noout | cut -d= -f2)
        log "Certificate still valid until $EXPIRY — no renewal needed"
        exit 0
    fi
fi

EXPIRY=$(openssl x509 -in "$CERT_FILE" -enddate -noout 2>/dev/null | cut -d= -f2 || echo "unknown")
log "Certificate expires: $EXPIRY — renewing via EST"

# ── Generate CSR using existing key ───────────────────────────────────────────

# Extract the subject from the current certificate so the renewal matches
SUBJECT=$(openssl x509 -in "$CERT_FILE" -noout -subject -nameopt RFC2253 | sed 's/^subject=//')
log "Renewing for subject: $SUBJECT"

WORK_DIR=$(mktemp -d)
trap 'rm -rf "$WORK_DIR"' EXIT

# Create CSR with same subject and key
openssl req -new \
    -key "$KEY_FILE" \
    -subj "/$( echo "$SUBJECT" | sed 's/,/\//g' )" \
    -outform DER \
    -out "$WORK_DIR/renew.der" \
    2>/dev/null

# Base64 encode for EST wire format
base64 < "$WORK_DIR/renew.der" > "$WORK_DIR/renew.b64"

# ── Call EST /simplereenroll ──────────────────────────────────────────────────

log "Calling $EST_SERVER/.well-known/est/simplereenroll"

HTTP_CODE=$(curl -s -w "%{http_code}" \
    --cacert "$CA_FILE" \
    -u "$EST_USERNAME:$EST_PASSWORD" \
    -X POST "$EST_SERVER/.well-known/est/simplereenroll" \
    -H "Content-Type: application/pkcs10" \
    --data-binary @"$WORK_DIR/renew.b64" \
    -o "$WORK_DIR/response.b64")

if [ "$HTTP_CODE" != "200" ]; then
    log "EST server returned HTTP $HTTP_CODE"
    cat "$WORK_DIR/response.b64" >&2
    die "Certificate renewal failed"
fi

# ── Decode and install new certificate ────────────────────────────────────────

base64 -d < "$WORK_DIR/response.b64" > "$WORK_DIR/response.der" 2>/dev/null || \
    cat "$WORK_DIR/response.b64" | tr -d '\r\n' | base64 -d > "$WORK_DIR/response.der"

openssl pkcs7 -in "$WORK_DIR/response.der" -inform DER -print_certs \
    -out "$WORK_DIR/new_cert.pem" 2>/dev/null

# Verify the new cert was signed by our CA
if ! openssl verify -CAfile "$CA_FILE" "$WORK_DIR/new_cert.pem" >/dev/null 2>&1; then
    die "New certificate fails chain verification — not installing"
fi

# Verify the new cert matches our private key
CERT_MOD=$(openssl x509 -in "$WORK_DIR/new_cert.pem" -noout -modulus 2>/dev/null | md5sum)
KEY_MOD=$(openssl rsa -in "$KEY_FILE" -noout -modulus 2>/dev/null | md5sum)
if [ "$CERT_MOD" != "$KEY_MOD" ]; then
    die "New certificate does not match private key — not installing"
fi

# Back up current cert
cp "$CERT_FILE" "${CERT_FILE}.bak"

# Install new cert (atomic-ish: write to temp, then move)
cp "$WORK_DIR/new_cert.pem" "${CERT_FILE}.tmp"
mv "${CERT_FILE}.tmp" "$CERT_FILE"

NEW_EXPIRY=$(openssl x509 -in "$CERT_FILE" -enddate -noout | cut -d= -f2)
NEW_SERIAL=$(openssl x509 -in "$CERT_FILE" -serial -noout | cut -d= -f2)
log "Renewed certificate installed: serial=$NEW_SERIAL, expires=$NEW_EXPIRY"
if [ -z "$GATEWAY_CONFIG" ]; then
    log "WARNING: GATEWAY_CONFIG is not set, so the service was NOT restarted."
    log "The new certificate is installed but NOT in use until the gateway restarts:"
    log "  $GATEWAY_BIN --config <its config file> service restart --scope $SERVICE_SCOPE"
    exit 2
fi
if restart_out=$("$GATEWAY_BIN" --config "$GATEWAY_CONFIG" service restart --scope "$SERVICE_SCOPE" 2>&1); then
    log "Gateway restarted with the new certificate ($GATEWAY_CONFIG, scope $SERVICE_SCOPE)"
else
    log "ERROR: the restart failed; the new certificate is installed but NOT in use: $restart_out" >&2
    exit 1
fi
