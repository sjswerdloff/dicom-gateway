# Certificate Renewal for dicom-broker

## How It Works

dicom-broker already watches `config.toml` for changes and restarts automatically. Certificate renewal exploits this: an external script (or future built-in module) replaces the cert file, the broker detects the change, and restarts with the new certificate. No downtime coordination needed.

The renewal uses EST (RFC 7030) `/simplereenroll` — the same protocol the EST adapter serves.

## Scripts

Three scripts are provided. All follow the same flow:

1. Check if the current certificate expires within the threshold (default: 30 days)
2. Generate a CSR using the existing private key and subject
3. POST to EST `/simplereenroll` with HTTP Basic auth
4. Verify the new certificate (chain validation + key match)
5. Replace the cert file — broker auto-restarts

### Linux (bash)

```bash
# Configure via environment
export EST_SERVER=https://est-server:8443
export EST_USERNAME=device1
export EST_PASSWORD=secret
export CERT_DIR=/etc/dicom-broker/certs

# Run
./renew-cert.sh

# Force renewal regardless of expiry
./renew-cert.sh --force

# Cron (daily at 3am)
0 3 * * * /opt/dicom-broker/scripts/renew-cert.sh >> /var/log/dicom-broker-renew.log 2>&1
```

Requires: `openssl`, `curl`, `base64`

### Windows (PowerShell 5.1+)

```powershell
# Works on Windows PowerShell 5.1 (pre-installed on Windows 10/Server 2016+)
.\Renew-BrokerCertificate-5.1.ps1 `
    -EstServer https://est-server:8443 `
    -EstUsername device1 `
    -EstPassword secret `
    -CertDir C:\ProgramData\dicom-broker\certs

# Skip TLS verification during bootstrap
.\Renew-BrokerCertificate-5.1.ps1 -SkipCertificateCheck -Force

# Task Scheduler (daily at 3am)
schtasks /create /tn "DicomBrokerCertRenew" `
    /tr "powershell -ExecutionPolicy Bypass -File C:\dicom-broker\scripts\Renew-BrokerCertificate-5.1.ps1" `
    /sc daily /st 03:00 /ru SYSTEM
```

Requires: `openssl` in PATH

### Windows (PowerShell 7+)

```powershell
# Uses HttpClient — requires PowerShell 7 / .NET Core
.\Renew-BrokerCertificate.ps1 -EstServer https://est-server:8443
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

**Use `reqwest` (already a dependency) for the EST HTTP calls.** The broker already uses reqwest for DICOMWeb client operations with custom CA trust and mTLS. The same `reqwest::Client` builder pattern applies to EST:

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
                        // No need to signal the broker —
                        // config file watcher detects the cert change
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

When present, `spawn_renewal_watcher()` starts alongside the DIMSE/DICOMWeb listeners. When absent, the broker behaves exactly as it does today.

### Dependencies to Add

```toml
# Cargo.toml additions (all lightweight, no OpenSSL)
rcgen = "0.13"              # CSR generation (~50KB)
x509-parser = "0.16"        # cert expiry parsing
# reqwest, rustls already present
```

### What This Enables

- **Single binary deployment**: no `openssl` CLI, no scripts, no cron/Task Scheduler
- **Zero-touch renewal**: broker manages its own certificate lifecycle
- **Same config file**: renewal settings live next to TLS settings in `config.toml`
- **Graceful restart**: cert file write triggers the existing config watcher restart
