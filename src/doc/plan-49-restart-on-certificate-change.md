# Plan 49 — Restart when a certificate changes

> *Status: written 2026-12-13; steps 1–5 implemented 2026-12-15, unit-tested, not verified on a live instance.*

## Problem

A separate service renews the certificates over EST (RFC 7030) and replaces
the files that `config.toml` names. The gateway reads most of them once, at
startup, and watches only `config.toml`. A renewed certificate is therefore not
used until someone restarts the instance, and the old one eventually expires
while its replacement lies next to it.

## Goal

The gateway notices replaced certificate files and restarts itself, the same
way it does for a changed `config.toml`. No script, API call or service-control
rights are needed on the renewing side: it only has to replace the files.

## Why not simply add the files to the config watcher

`spawn_config_watcher` restarts on any change of one file's modification time.
For certificates that is not safe enough:

- **Two files belong together.** If the key is renewed too, certificate and key
  are replaced one after the other. A restart in between finds a pair that does
  not match, and the frontend refuses to start.
- **A bad file does damage quietly.** With unusable TLS material, the admin UI
  is left out and the gateway runs on without it (`admin::prepare`). FHIR push
  falls back to a client with neither the pinned CA nor the client certificate
  (`FhirPushClient::new`). Both only write a log line.
- **Nobody is watching.** A config save has an operator waiting for the result.
  A renewal happens unattended.

So the new files are checked **before** the restart. If they are not usable, the
gateway keeps running with the certificates it has already loaded.

## Which files are watched

Only files that are read once at startup, and only where the configuration
uses them:

| Files | Used when |
|---|---|
| `[frontend]` `tls_cert`, `tls_key` | TLS is on for an active frontend, for `[atna.repository] listen_tls`, or as the fallback client certificate of `[atna.audit]` |
| `[frontend] tls_client_ca` | Client authentication is on for an active frontend, for `listen_tls`, or as the admin UI's fallback |
| `[admin]` `tls_cert`, `tls_key`, `tls_client_ca` | The admin UI uses TLS / requires client certificates |
| `[dicomweb]` `tls_ca_cert`, `tls_client_cert`, `tls_client_key` | DICOMweb backend with TLS |
| `[fhir]` `tls_ca_cert`, `tls_client_cert`, `tls_client_key`, `[fhir.oauth] tls_ca_cert` | Remote FHIR push |
| `[atna.audit]` `tls_ca_cert`, `tls_client_cert`, `tls_client_key` | Audit sender over TLS |

Not watched:

| Files | Reason |
|---|---|
| `[dimse_client]` and `[[move_destinations]]` certificates | Read again for every new association (`build_client_tls`), so a renewed file is already picked up without a restart |
| `[pki] ca_cert`, `ca_key` | Used for issuing client certificates, not loaded by a listener at startup |
| `[frontend] tls_crl` | See decision 5 |

## Decisions

| # | Decision | Choice |
|---|---|---|
| 1 | Restart or reload in place | **Restart**, through the existing path (`restart_requested` + `stop_tx`). It works the same for every listener and client, on Linux and Windows. The cost is that a renewal interrupts running DIMSE associations, as a config save does. |
| 2 | How a change is detected | Read the watched files every **10 s** and compare SHA-256 hashes. There are only a few small files. Unlike the modification time, this ignores a file rewritten with the same contents and notices one copied with its old timestamp. Symlinks are followed. Only hashes are kept, never key contents. |
| 3 | When the files count as complete | When two reads in a row give the same hashes **and** the check in step 2 passes. |
| 4 | Unusable files | Keep running, log one `warn!` per distinct set of contents, and look again when the files change. A missing or unreadable file counts as unusable. |
| 5 | CRL changes | **Not watched.** CAs reissue CRLs on a schedule, often daily, and each one would interrupt running transfers. A CRL the gateway writes itself comes with a config save, which restarts anyway. An operator's own CRL needs a restart, as today; the manual will say so. |
| 6 | When to restart | **At once**, like a config change. Waiting for an idle moment would need an upper limit and a view of all running work. It can be added later if the interruptions are a problem in practice. |
| 7 | Setting to switch it off | **None**, like the config watcher. |

## Steps

### 1. List the watched files

New module `src/cert_watch.rs` with

```rust
/// The TLS files this configuration reads once, at startup.
fn watched_files(config: &Config) -> Vec<PathBuf>
```

following the table above, without duplicates. The conditions must match the
ones the listeners and clients use, so reuse the existing helpers
(`dimse_tls_enabled`, `dicomweb_tls_enabled`, `tls_material`,
`use_tls_enabled`, `audit_sender`) instead of restating them.

### 2. Check the new files

```rust
/// Build every TLS configuration the startup would build from these files.
fn check(config: &Config, config_path: &Path) -> Result<()>
```

It calls the same builders as startup and discards the result:

| Part | Builder |
|---|---|
| Frontends | `frontend_tls::for_listener`, for each active listener |
| Admin UI | `admin::tls_config` (make it `pub(crate)`) |
| Audit receiver | the `build_server_tls` call in `audit/repo/receive.rs`, moved into a small function |
| Audit sender | `Target::from_config` |
| DICOMweb backend | `dicomweb::client::build_http_client` |
| FHIR push | the client construction in `FhirPushClient::new`, moved into a function that returns the error instead of falling back |

`with_single_cert` already rejects a certificate and key that do not match, so
a half-finished replacement fails here. Confirm in a test that the client-side
builder (`build_pinned_rustls_client_config`) rejects a mismatch too, and add
the check if it does not.

Validity dates are not a reason to refuse. Log the new frontend certificate's
expiry date with the restart message, and warn if it has already expired.

### 3. Watch

```rust
pub(crate) fn spawn(
    baseline: Baseline,
    stop_tx: Arc<watch::Sender<bool>>,
    restart_requested: Arc<AtomicBool>,
)
```

- `Baseline::take(&config, &config_path)` holds the file list, the hashes and
  what `check` needs. Take it **before** anything reads a certificate, that is
  before `admin::prepare`. A file replaced during startup is then seen as a
  change rather than missed.
- Keep the decision itself in a small state machine without I/O
  (`fn observe(&mut self, hashes) -> Action`, with `Nothing` or `Check`), so
  the rules in decisions 2–4 can be unit-tested without waiting.
- Run the reads and `check` in `spawn_blocking`.
- On success: `info!("Certificate files changed — restarting")` with the names
  of the changed files, set `restart_requested`, send `stop_tx`.
- Stop watching when a shutdown is already under way, as the config watcher
  does. Do not spawn anything if the list is empty.

Call it next to `spawn_config_watcher` in both places: `Command::Run` in
`main.rs` and `run_service` in `service.rs`. The rest of the restart is shared
and stays as it is: `exec()` on Linux, exit code 3 and the SCM on Windows.
Change the Windows log line "Configuration changed — stopping so the SCM
restarts the service" so that it covers both causes.

**Overlap with a config save.** The Clients page and the tray's certificate
dialog write certificate files and then `config.toml` right after. The config
watcher reacts within about 2.5 s, the certificate watcher after 10 s at the
earliest, so there is one restart, and the new process takes a fresh baseline.

### 4. Clean up two leftovers

Both were found while looking at the restart path:

- **`[admin] allow_restart`**: declared and documented, but never read. Remove
  the field from `config.rs` and the row from the configuration reference.
  Files that still set it keep loading, since unknown keys are ignored; cover
  this with a test.
- **Tray certificate dialog** (`src/bin/service_gui/cert.rs`): on Windows it
  still says "Restart the instance to use it." The service has had a config
  watcher since plan 27, so remove the message and the outdated comment.

### 5. Documentation

- **Manual `05_tls.md`**: new section "Renewing certificates" with the
  requirements below, what happens on a renewal, and the CRL exception.
- **Manual `06_operations.md`**: a renewed certificate restarts the instance,
  which ends admin sessions and interrupts running associations.
- **arc42**: the runtime view's startup sequence (section 6) and the decision
  on the config watcher (section 9).

## What the renewing service has to do

For the manual, and for whoever sets up the EST client:

- Replace the files **at the same paths** that `config.toml` names.
- Write **PEM**. EST delivers PKCS#7, so it has to be converted.
- Put the **whole chain** in the certificate file: the gateway's certificate
  first, then any intermediate CAs.
- Write the private key **unencrypted**, readable by the gateway's service
  account and by nobody else who does not need it.
- Preferably write to a temporary file in the same folder and rename it.

Peers that trust the gateway's exact certificate rather than the issuing CA
will reject the renewed one. They have to be switched to the CA beforehand.

## Tests

Unit tests, with certificates generated by `rcgen` as in `frontend_tls.rs`:

| Case | Expected |
|---|---|
| Nothing changes | No restart |
| File rewritten with the same contents | No restart |
| Certificate and key replaced with a matching pair | Restart |
| Only the certificate replaced, with a new key to follow | No restart, one warning; restart once the key is there |
| Certificate renewed for the same key | Restart |
| File still changing between two reads | No check yet |
| File missing, empty or not PEM | No restart, one warning |
| Old contents put back | No restart |
| Admin certificate broken, frontend fine | No restart |
| DIMSE backend client certificate, CRL or `[pki]` files | Not in the list |
| TLS off | Empty list |

## Verification

On a scratch instance with HTTPS and DIMSE TLS, on Linux and as a Windows
service:

| # | Check | Expected |
|---|---|---|
| 1 | Note the serial with `openssl s_client -connect host:port`, replace certificate and key, wait 20 s (Windows: up to 50 s) | New serial on both listeners; the log names the changed files |
| 2 | Replace only the certificate by one with a different key | One warning, old serial still served, no restart |
| 3 | Then replace the key | Restart, new serial |
| 4 | `touch` the files | Nothing happens |
| 5 | Replace the files during a running C-STORE | The association is interrupted and the sender's retry succeeds after the restart |
| 6 | Issue a frontend certificate in the tray | Exactly one restart |
| 7 | Linux: `systemctl status` after check 1 | Same PID, service active |
| 8 | Full renewal with the real EST service | As check 1 |

## Out of scope

- Reloading certificates without a restart. All server listeners use
  `build_server_tls`, so this can replace the restart for them later; the list
  and the check from steps 1 and 2 would be reused.
- An EST client in the gateway.
- Warning about certificates that are about to expire. This is worth a separate
  change: if a renewal fails, the files do not change and this watcher has
  nothing to report.
