# Certificate Renewal for dicom-gateway (formerly dicom-broker)

## How It Works

dicom-gateway watches only its config file (it restarts when that file changes, polling every 2 s), not the certificate files, so a renewed certificate is not in use until the service restarts. So an external script (or a future built-in module) replaces the cert file and then restarts the service through the gateway's own command, `dicom-gateway --config <file> service restart --scope <user|system>`. A renewal that cannot restart leaves the old certificate in use, and the scripts exit 2 and say so.

The renewal uses EST (RFC 7030) `/simplereenroll` — the same protocol the EST adapter serves.

## Scripts

Three scripts are provided. All follow the same flow:

1. Check if the current certificate expires within the threshold (default: 30 days)
2. Generate a CSR using the existing private key and subject
3. POST to EST `/simplereenroll` with HTTP Basic auth
4. Verify the new certificate (chain validation + key match)
5. Replace the cert file, then restart the service (`GATEWAY_CONFIG` / `-GatewayConfig` names its config file)

### Linux (bash)

```bash
# Configure via environment
export EST_SERVER=https://est-server:8443
export EST_USERNAME=device1
export EST_PASSWORD=secret
export CERT_DIR=/etc/dicom-gateway/certs

# Run
./renew-cert.sh

# Force renewal regardless of expiry
./renew-cert.sh --force

# Cron (daily at 3am)
0 3 * * * GATEWAY_CONFIG=/etc/dicom-gateway/gateway.toml /opt/dicom-gateway/scripts/renew-cert.sh >> /var/log/dicom-gateway-renew.log 2>&1
```

Requires: `openssl`, `curl`, `base64`

### Windows (PowerShell 5.1+)

```powershell
# Works on Windows PowerShell 5.1 (pre-installed on Windows 10/Server 2016+)
.\Renew-GatewayCertificate-5.1.ps1 `
    -EstServer https://est-server:8443 `
    -EstUsername device1 `
    -EstPassword secret `
    -CertDir C:\DicomGateway\certs

# Skip TLS verification during bootstrap
.\Renew-GatewayCertificate-5.1.ps1 -SkipCertificateCheck -Force

# Task Scheduler (daily at 3am)
schtasks /create /tn "DicomGatewayCertRenew" `
    /tr "powershell -ExecutionPolicy Bypass -File C:\DicomGateway\scripts\Renew-GatewayCertificate-5.1.ps1" `
    /sc daily /st 03:00 /ru SYSTEM
```

Requires: `openssl` in PATH

### Windows (PowerShell 7+)

```powershell
# Uses HttpClient — requires PowerShell 7 / .NET Core
.\Renew-GatewayCertificate.ps1 -EstServer https://est-server:8443
```

## Certificate Paths

The scripts expect the same paths referenced in `config.toml`:

```
certs/
├── adapter.crt      # renewed by these scripts
├── adapter.key      # unchanged (CSR reuses existing key)
└── ca-trust.pem     # EST CA trust anchor (from initial /cacerts)
```

The private key is never regenerated. If you need to rekey, use `/simpleenroll` instead of `/simplereenroll` with a new key pair.

## Implementing Renewal Directly in Rust

The external scripts work well for production, but a built-in renewal module would eliminate the `openssl` CLI dependency and simplify deployment to a single binary.

### Suggested Architecture

```
src/
└── cert_renewal/
    ├── mod.rs          # public API: spawn_renewal_watcher()
    ├── est_client.rs   # EST /cacerts, /simpleenroll, /simplereenroll
    └── csr.rs          # CSR generation from existing key
```

### Key Design Decisions

**Use `reqwest` (already a dependency) for the EST HTTP calls.** The gateway already uses reqwest for DICOMWeb client operations with custom CA trust and mTLS. The same `reqwest::Client` builder pattern applies to EST:

```rust
let client = reqwest::Client::builder()
    .add_root_certificate(ca_cert)       // trust the EST server
    .identity(client_identity)            // mTLS with current cert (for /simplereenroll)
    .build()?;
```

**Use `rcgen` for CSR generation.** Lightweight, pure Rust, no OpenSSL dependency. Alternatively, the `x509-cert` + `p10` crates from RustCrypto provide PKCS#10 support.

**Use `x509-parser` (already used by `rustls`) to read certificate expiry.** Parse `NotAfter` from the current cert to decide when to renew.

### Sketch

```rust
// src/cert_renewal/mod.rs

use std::path::PathBuf;
use std::time::Duration;
use tokio::time;

pub struct RenewalConfig {
    pub est_server: String,
    pub est_username: String,
    pub est_password: String,
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub ca_path: PathBuf,
    pub check_interval: Duration,    // e.g. every 24 hours
    pub renew_before_expiry: Duration, // e.g. 30 days
}

pub fn spawn_renewal_watcher(config: RenewalConfig) {
    tokio::spawn(async move {
        let mut interval = time::interval(config.check_interval);
        loop {
            interval.tick().await;
            match check_and_renew(&config).await {
                Ok(renewed) => {
                    if renewed {
                        tracing::info!("Certificate renewed via EST");
                        // The gateway watches its config file, never the certs: reload
                        // the TLS acceptor here or restart the service, or the old cert stays in use
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "Certificate renewal failed");
                }
            }
        }
    });
}

async fn check_and_renew(config: &RenewalConfig) -> anyhow::Result<bool> {
    let cert_pem = tokio::fs::read(&config.cert_path).await?;
    let (_, cert) = x509_parser::pem::parse_x509_pem(&cert_pem)?;
    let parsed = cert.parse_x509()?;

    let expiry = parsed.validity().not_after.to_datetime();
    let now = time::OffsetDateTime::now_utc();
    let remaining = expiry - now;

    if remaining > config.renew_before_expiry {
        return Ok(false); // not yet
    }

    // Generate CSR with existing key, call EST, write new cert
    let new_cert = est_client::simplereenroll(config).await?;
    tokio::fs::write(&config.cert_path, &new_cert).await?;
    Ok(true)
}
```

### Config Integration

Add an optional `[cert_renewal]` section to `config.toml`:

```toml
[cert_renewal]
est_server = "https://est-server:8443"
est_username = "device1"
est_password = "secret"
check_interval_hours = 24
renew_before_expiry_days = 30
```

When present, `spawn_renewal_watcher()` starts alongside the DIMSE/DICOMWeb listeners. When absent, the gateway behaves exactly as it does today.

### Dependencies to Add

```toml
# Cargo.toml additions (all lightweight, no OpenSSL)
rcgen = "0.13"              # CSR generation (~50KB)
x509-parser = "0.16"        # cert expiry parsing
# reqwest, rustls already present
```

### What This Enables

- **Single binary deployment**: no `openssl` CLI, no scripts, no cron/Task Scheduler
- **Zero-touch renewal**: the gateway manages its own certificate lifecycle
- **Same config file**: renewal settings live next to TLS settings in `config.toml`
- **Graceful restart**: needs building. The config watcher never looks at the certificate files, so the module must reload TLS or restart the service itself (touching the config file is an existing restart path, but an explicit restart is clearer)
