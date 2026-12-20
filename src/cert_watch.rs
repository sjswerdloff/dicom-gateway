/*
 * DICOM Gateway: A DICOM gateway translating DIMSE <-> DICOMWeb
 * Copyright (C) 2026 IHE-RO Tooling Group
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, version 3.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY. See the GNU Affero General Public License
 * for more details (https://www.gnu.org/licenses/).
 */
//! Restart when a certificate file is renewed (plan 49).
//!
//! A separate service renews the certificates and replaces the files
//! `config.toml` names. Most of them are read once, at startup, so the
//! gateway watches them and restarts — through the same path as a changed
//! `config.toml` — once the new files are complete and usable. Files that do
//! not work leave the running gateway with the certificates it has.
//!
//! Not watched: the DIMSE backend's and C-MOVE destinations' certificates,
//! read again for every association; `[pki]`, which no listener loads; and
//! `[frontend] tls_crl`, which CAs reissue too often to restart for.

use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::{
    check_pem, AuditTransport, BackendMode, Config, FhirMode, FrontendMode, Pem,
};
use crate::frontend_tls::FrontendListener;

/// How often the files are read.
const POLL: Duration = Duration::from_secs(10);

/// One thing the gateway builds from TLS files at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    DimseFrontend,
    DicomWebFrontend,
    AuditReceiver,
    Admin,
    AuditSender,
    DicomWebBackend,
    FhirPush,
    Telemetry,
}

impl Part {
    fn label(self) -> &'static str {
        match self {
            Part::DimseFrontend => "DIMSE frontend",
            Part::DicomWebFrontend => "DICOMweb frontend",
            Part::AuditReceiver => "audit receiver ([atna.repository] listen_tls)",
            Part::Admin => "admin UI",
            Part::AuditSender => "audit sender ([atna.audit])",
            Part::DicomWebBackend => "DICOMweb backend",
            Part::FhirPush => "FHIR push",
            Part::Telemetry => "metrics export ([otel])",
        }
    }
}

/// A file one of the parts reads, and what it has to hold.
#[derive(Clone, Debug)]
struct File {
    path: PathBuf,
    kind: Pem,
    /// The setting that names it, for messages.
    key: &'static str,
}

/// The parts this configuration builds from TLS files at startup. The
/// conditions follow the ones startup uses.
fn parts(config: &Config) -> Vec<Part> {
    let fe = &config.frontend;
    let dimse = matches!(fe.mode, FrontendMode::Dimse | FrontendMode::Both);
    let web = matches!(fe.mode, FrontendMode::DicomWeb | FrontendMode::Both);
    let mut parts = Vec::new();
    if dimse && fe.dimse_tls_enabled() {
        parts.push(Part::DimseFrontend);
    }
    if web && fe.dicomweb_tls_enabled() {
        parts.push(Part::DicomWebFrontend);
    }
    if config
        .audit_repository()
        .and_then(|r| r.listen_tls_addr().ok().flatten())
        .is_some()
    {
        parts.push(Part::AuditReceiver);
    }
    if config.admin.enabled
        && config.admin.listen_refusal().is_none()
        && config.admin.tls_material().is_some()
    {
        parts.push(Part::Admin);
    }
    if config.audit_sender().is_some_and(|s| s.transport == AuditTransport::Tls) {
        parts.push(Part::AuditSender);
    }
    // A combined frontend always serves the local archive.
    if config.backend.mode == BackendMode::DicomWeb
        && fe.mode != FrontendMode::Both
        && config.dicomweb.is_some()
    {
        parts.push(Part::DicomWebBackend);
    }
    if web && config.fhir.as_ref().is_some_and(|f| f.mode == FhirMode::Remote) {
        parts.push(Part::FhirPush);
    }
    if config.telemetry().is_some() {
        parts.push(Part::Telemetry);
    }
    parts
}

/// The files `part` reads: only those its builder actually opens.
fn files(config: &Config, part: Part) -> Vec<File> {
    let file = |path: &Option<PathBuf>, kind, key| {
        path.as_ref().map(|p| File { path: p.clone(), kind, key })
    };
    // A certificate is only loaded together with its key.
    let pair = |cert: &Option<PathBuf>, key: &Option<PathBuf>, cert_key, key_key| {
        if cert.is_some() && key.is_some() {
            vec![file(cert, Pem::Certificates, cert_key), file(key, Pem::PrivateKey, key_key)]
        } else {
            Vec::new()
        }
    };
    let fe = &config.frontend;
    let frontend_pair = || pair(&fe.tls_cert, &fe.tls_key, "[frontend] tls_cert", "[frontend] tls_key");
    let frontend_ca = || file(&fe.tls_client_ca, Pem::Certificates, "[frontend] tls_client_ca");

    let found: Vec<Option<File>> = match part {
        Part::DimseFrontend | Part::DicomWebFrontend => {
            let client_auth = match part {
                Part::DimseFrontend => fe.tls_client_auth_dimse,
                _ => fe.tls_client_auth_dicomweb,
            };
            let mut found = frontend_pair();
            if client_auth.enabled() {
                found.push(frontend_ca());
            }
            found
        }
        Part::AuditReceiver => {
            let mut found = frontend_pair();
            found.push(frontend_ca());
            found
        }
        Part::Admin => {
            let admin = &config.admin;
            let mut found = pair(&admin.tls_cert, &admin.tls_key, "[admin] tls_cert", "[admin] tls_key");
            if admin.require_client_cert {
                found.push(match &admin.tls_client_ca {
                    Some(_) => file(&admin.tls_client_ca, Pem::Certificates, "[admin] tls_client_ca"),
                    None => frontend_ca(),
                });
            }
            found
        }
        Part::AuditSender => {
            let Some(sender) = config.audit_sender() else { return Vec::new() };
            let mut found = vec![file(&sender.tls_ca_cert, Pem::Certificates, "[atna.audit] tls_ca_cert")];
            // The frontend's pair is the fallback client identity.
            let own = pair(
                &sender.tls_client_cert,
                &sender.tls_client_key,
                "[atna.audit] tls_client_cert",
                "[atna.audit] tls_client_key",
            );
            found.extend(if own.is_empty() { frontend_pair() } else { own });
            found
        }
        Part::DicomWebBackend => {
            let Some(dw) = &config.dicomweb else { return Vec::new() };
            let mut found = vec![file(&dw.tls_ca_cert, Pem::Certificates, "[dicomweb] tls_ca_cert")];
            found.extend(pair(
                &dw.tls_client_cert,
                &dw.tls_client_key,
                "[dicomweb] tls_client_cert",
                "[dicomweb] tls_client_key",
            ));
            found
        }
        Part::FhirPush => {
            let Some(fhir) = &config.fhir else { return Vec::new() };
            let oauth_ca = fhir.oauth.as_ref().and_then(|o| o.tls_ca_cert.clone());
            let mut found = vec![
                file(&fhir.tls_ca_cert, Pem::Certificates, "[fhir] tls_ca_cert"),
                file(&oauth_ca, Pem::Certificates, "[fhir.oauth] tls_ca_cert"),
            ];
            found.extend(pair(
                &fhir.tls_client_cert,
                &fhir.tls_client_key,
                "[fhir] tls_client_cert",
                "[fhir] tls_client_key",
            ));
            found
        }
        Part::Telemetry => {
            let Some(otel) = config.telemetry() else { return Vec::new() };
            vec![file(&otel.tls_ca_cert, Pem::Certificates, "[otel] tls_ca_cert")]
        }
    };
    found.into_iter().flatten().collect()
}

/// The TLS files this configuration reads once, at startup, without
/// duplicates.
fn watched_files(config: &Config) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for part in parts(config) {
        for f in files(config, part) {
            if !paths.contains(&f.path) {
                paths.push(f.path);
            }
        }
    }
    paths
}

/// Build what startup builds for `part` from the files as they are now, and
/// throw the result away.
fn build(config: &Config, config_path: &Path, part: Part) -> Result<()> {
    // The builders accept some files that hold nothing: an empty CA file pins
    // nothing, and the client would fall back to the system roots.
    for f in files(config, part) {
        check_pem(&f.path, f.kind, f.key)?;
    }
    match part {
        Part::DimseFrontend => {
            crate::frontend_tls::for_listener(&config.frontend, FrontendListener::Dimse).map(drop)
        }
        Part::DicomWebFrontend => {
            crate::frontend_tls::for_listener(&config.frontend, FrontendListener::DicomWeb).map(drop)
        }
        Part::AuditReceiver => crate::audit::repo::receive::server_tls(config).map(drop),
        Part::Admin => crate::admin::tls_config(config, config_path).map(drop),
        Part::AuditSender => match config.audit_sender() {
            Some(sender) => crate::audit::sender::Target::from_config(config, sender).map(drop),
            None => Ok(()),
        },
        Part::DicomWebBackend => match &config.dicomweb {
            Some(dw) => crate::dicomweb::client::build_http_client(dw).map(drop),
            None => Ok(()),
        },
        Part::FhirPush => match &config.fhir {
            Some(fhir) => crate::fhir::backend_push::build_http_client(fhir).map(drop),
            None => Ok(()),
        },
        // `check_pem` above is all its CA can fail on. The client itself is a
        // blocking one, which must not be built on the watcher's runtime.
        Part::Telemetry => Ok(()),
    }
}

/// Contents of each watched file; `None` for one that cannot be read.
type Hashes = Vec<Option<[u8; 32]>>;

fn hash_all(files: &[PathBuf]) -> Hashes {
    files
        .iter()
        .map(|p| std::fs::read(p).ok().map(|bytes| Sha256::digest(&bytes).into()))
        .collect()
}

/// The files and their contents when the gateway started, and what the new
/// files have to pass before a restart.
pub(crate) struct Baseline {
    config: Config,
    config_path: PathBuf,
    files: Vec<PathBuf>,
    hashes: Hashes,
    /// The parts that could be built at startup.
    required: Vec<Part>,
}

impl Baseline {
    /// Take it before anything reads a certificate: a file replaced during
    /// startup is then seen as a change instead of missed.
    pub(crate) fn take(config: &Config, config_path: &Path) -> Self {
        let files = watched_files(config);
        let hashes = hash_all(&files);
        // A part that already fails now runs without TLS, falls back, or not
        // at all (the admin UI, FHIR push). Requiring it later would hold back
        // every renewal for good.
        let required = parts(config)
            .into_iter()
            .filter(|&p| build(config, config_path, p).is_ok())
            .collect();
        Baseline {
            config: config.clone(),
            config_path: config_path.to_path_buf(),
            files,
            hashes,
            required,
        }
    }

    /// Whether every part that worked at startup still works.
    fn check(&self) -> Result<()> {
        for &part in &self.required {
            build(&self.config, &self.config_path, part).with_context(|| part.label())?;
        }
        Ok(())
    }

    /// The files whose contents differ from the baseline, for messages.
    fn changed(&self, hashes: &Hashes) -> String {
        self.files
            .iter()
            .zip(self.hashes.iter().zip(hashes))
            .filter(|(_, (old, new))| old != new)
            .map(|(p, _)| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Log the new frontend certificate's expiry, warning if it has passed.
    fn log_expiry(&self) {
        let fe = &self.config.frontend;
        let Some(cert) = fe.tls_cert.as_ref().filter(|p| self.files.contains(p)) else { return };
        let Ok(pem) = std::fs::read(cert) else { return };
        let Some(Ok(der)) = rustls_pemfile::certs(&mut pem.as_slice()).next() else { return };
        let Ok((_, parsed)) = x509_parser::parse_x509_certificate(der.as_ref()) else { return };
        let validity = parsed.validity();
        if validity.time_to_expiration().is_none() {
            warn!(cert = %cert.display(), not_after = %validity.not_after, "The new frontend certificate has already expired");
        } else {
            info!(cert = %cert.display(), not_after = %validity.not_after, "New frontend certificate");
        }
    }
}

/// When the frontend certificate this configuration serves expires, in seconds
/// since the unix epoch; `None` without one.
pub(crate) fn frontend_expiry(config: &Config) -> Option<i64> {
    let cert = config.frontend.tls_cert.as_ref().filter(|p| watched_files(config).contains(p))?;
    let pem = std::fs::read(cert).ok()?;
    let der = rustls_pemfile::certs(&mut pem.as_slice()).next()?.ok()?;
    let (_, parsed) = x509_parser::parse_x509_certificate(der.as_ref()).ok()?;
    Some(parsed.validity().not_after.timestamp())
}

/// What to do with a read of the files.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Nothing,
    /// Complete and new: check them.
    Check,
}

/// The rules of decisions 2–4, without I/O.
struct Tracker {
    /// What the running gateway loaded.
    current: Hashes,
    /// The previous read, while it differs from `current`.
    pending: Option<Hashes>,
    /// The contents last refused, so each set is warned about once.
    refused: Option<Hashes>,
}

impl Tracker {
    fn new(current: Hashes) -> Self {
        Tracker { current, pending: None, refused: None }
    }

    fn observe(&mut self, hashes: &Hashes) -> Action {
        if *hashes == self.current {
            // Unchanged, or the old contents were put back.
            self.pending = None;
            return Action::Nothing;
        }
        if self.pending.as_ref() != Some(hashes) {
            // Still being written: wait for a second read that agrees.
            self.pending = Some(hashes.clone());
            return Action::Nothing;
        }
        if self.refused.as_ref() == Some(hashes) {
            return Action::Nothing;
        }
        Action::Check
    }

    fn refuse(&mut self, hashes: Hashes) {
        self.refused = Some(hashes);
    }
}

/// Watch the baseline's files and restart once they are renewed and usable.
pub(crate) fn spawn(
    baseline: Baseline,
    stop_tx: Arc<watch::Sender<bool>>,
    restart_requested: Arc<AtomicBool>,
) {
    if baseline.files.is_empty() {
        return;
    }
    let baseline = Arc::new(baseline);
    tokio::spawn(async move {
        let mut tracker = Tracker::new(baseline.hashes.clone());
        let mut interval = tokio::time::interval(POLL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await; // the first tick is immediate
        loop {
            interval.tick().await;
            if *stop_tx.borrow() {
                break;
            }
            let b = Arc::clone(&baseline);
            let Ok(hashes) = tokio::task::spawn_blocking(move || hash_all(&b.files)).await else {
                break;
            };
            if tracker.observe(&hashes) != Action::Check {
                continue;
            }
            let b = Arc::clone(&baseline);
            let Ok(result) = tokio::task::spawn_blocking(move || b.check()).await else {
                break;
            };
            let changed = baseline.changed(&hashes);
            match result {
                Ok(()) => {
                    if *stop_tx.borrow() {
                        break;
                    }
                    info!(files = %changed, "Certificate files changed — restarting");
                    baseline.log_expiry();
                    restart_requested.store(true, Ordering::SeqCst);
                    stop_tx.send(true).ok();
                    break;
                }
                Err(e) => {
                    warn!(
                        files = %changed,
                        error = %format!("{e:#}"),
                        "Certificate files changed but cannot be used; keeping the loaded certificates"
                    );
                    tracker.refuse(hashes);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};

    fn key() -> KeyPair {
        KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap()
    }

    fn cert_for(key: &KeyPair) -> String {
        CertificateParams::new(vec!["localhost".to_string()])
            .unwrap()
            .self_signed(key)
            .unwrap()
            .pem()
    }

    /// A folder with a frontend certificate and key, and a config naming them.
    struct Instance {
        dir: tempfile::TempDir,
        config_path: PathBuf,
    }

    impl Instance {
        fn new(extra: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let k = key();
            std::fs::write(dir.path().join("cert.pem"), cert_for(&k)).unwrap();
            std::fs::write(dir.path().join("key.pem"), k.serialize_pem()).unwrap();
            let config_path = dir.path().join("gw.toml");
            std::fs::write(
                &config_path,
                format!("[frontend]\ntls_cert = \"cert.pem\"\ntls_key = \"key.pem\"\n{extra}"),
            )
            .unwrap();
            Instance { dir, config_path }
        }

        fn config(&self) -> Config {
            crate::config::parse_file(&self.config_path).unwrap()
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn write(&self, name: &str, contents: &str) {
            std::fs::write(self.path(name), contents).unwrap();
        }

        fn baseline(&self) -> Baseline {
            Baseline::take(&self.config(), &self.config_path)
        }

        /// Two reads of the files, as the watcher makes them.
        fn settle(&self, baseline: &Baseline, tracker: &mut Tracker) -> Action {
            let hashes = hash_all(&baseline.files);
            tracker.observe(&hashes);
            tracker.observe(&hashes)
        }
    }

    /// What the watcher would do once the files have settled: `Some(true)`
    /// restart, `Some(false)` warn, `None` nothing.
    fn outcome(inst: &Instance, baseline: &Baseline, tracker: &mut Tracker) -> Option<bool> {
        match inst.settle(baseline, tracker) {
            Action::Nothing => None,
            Action::Check => {
                let ok = baseline.check().is_ok();
                if !ok {
                    tracker.refuse(hash_all(&baseline.files));
                }
                Some(ok)
            }
        }
    }

    fn setup(extra: &str) -> (Instance, Baseline, Tracker) {
        let inst = Instance::new(extra);
        let baseline = inst.baseline();
        let tracker = Tracker::new(baseline.hashes.clone());
        (inst, baseline, tracker)
    }

    #[test]
    fn nothing_changes_no_restart() {
        let (inst, b, mut t) = setup("");
        assert_eq!(b.files.len(), 2);
        assert_eq!(outcome(&inst, &b, &mut t), None);
    }

    #[test]
    fn rewritten_with_same_contents_no_restart() {
        let (inst, b, mut t) = setup("");
        let same = std::fs::read_to_string(inst.path("cert.pem")).unwrap();
        inst.write("cert.pem", &same);
        assert_eq!(outcome(&inst, &b, &mut t), None);
    }

    #[test]
    fn matching_pair_replaced_restarts() {
        let (inst, b, mut t) = setup("");
        let k = key();
        inst.write("cert.pem", &cert_for(&k));
        inst.write("key.pem", &k.serialize_pem());
        assert_eq!(outcome(&inst, &b, &mut t), Some(true));
    }

    #[test]
    fn certificate_renewed_for_the_same_key_restarts() {
        let (inst, b, mut t) = setup("");
        let pem = std::fs::read_to_string(inst.path("key.pem")).unwrap();
        let k = KeyPair::from_pem(&pem).unwrap();
        inst.write("cert.pem", &cert_for(&k));
        assert_eq!(outcome(&inst, &b, &mut t), Some(true));
    }

    #[test]
    fn certificate_before_its_key_warns_once_then_restarts() {
        let (inst, b, mut t) = setup("");
        let k = key();
        inst.write("cert.pem", &cert_for(&k));
        assert_eq!(outcome(&inst, &b, &mut t), Some(false));
        // Same contents again: no second warning.
        assert_eq!(outcome(&inst, &b, &mut t), None);
        inst.write("key.pem", &k.serialize_pem());
        assert_eq!(outcome(&inst, &b, &mut t), Some(true));
    }

    #[test]
    fn a_file_still_changing_is_not_checked() {
        let (inst, b, mut t) = setup("");
        inst.write("cert.pem", "-----BEGIN CERT");
        assert_eq!(t.observe(&hash_all(&b.files)), Action::Nothing);
        inst.write("cert.pem", &cert_for(&key()));
        assert_eq!(t.observe(&hash_all(&b.files)), Action::Nothing);
    }

    #[test]
    fn missing_empty_or_not_pem_warns() {
        for broken in [None, Some(""), Some("not a certificate\n")] {
            let (inst, b, mut t) = setup("");
            match broken {
                None => std::fs::remove_file(inst.path("cert.pem")).unwrap(),
                Some(text) => inst.write("cert.pem", text),
            }
            assert_eq!(outcome(&inst, &b, &mut t), Some(false), "{broken:?}");
            assert_eq!(outcome(&inst, &b, &mut t), None, "{broken:?}");
        }
    }

    #[test]
    fn old_contents_put_back_no_restart() {
        let (inst, b, mut t) = setup("");
        let old = std::fs::read_to_string(inst.path("cert.pem")).unwrap();
        inst.write("cert.pem", &cert_for(&key()));
        assert_eq!(outcome(&inst, &b, &mut t), Some(false));
        inst.write("cert.pem", &old);
        assert_eq!(outcome(&inst, &b, &mut t), None);
    }

    #[test]
    fn broken_admin_certificate_holds_back_a_good_frontend_renewal() {
        let (inst, b, mut t) = {
            let inst = Instance::new(
                "[admin]\nenabled = true\ntls_cert = \"admin-cert.pem\"\ntls_key = \"admin-key.pem\"\n",
            );
            let k = key();
            inst.write("admin-cert.pem", &cert_for(&k));
            inst.write("admin-key.pem", &k.serialize_pem());
            let b = inst.baseline();
            let t = Tracker::new(b.hashes.clone());
            (inst, b, t)
        };
        assert_eq!(b.required, vec![Part::DimseFrontend, Part::Admin]);
        let k = key();
        inst.write("cert.pem", &cert_for(&k));
        inst.write("key.pem", &k.serialize_pem());
        inst.write("admin-cert.pem", "");
        assert_eq!(outcome(&inst, &b, &mut t), Some(false));
    }

    #[test]
    fn a_part_broken_at_startup_does_not_block_renewals() {
        let inst = Instance::new(
            "[admin]\nenabled = true\ntls_cert = \"admin-cert.pem\"\ntls_key = \"admin-key.pem\"\n",
        );
        let b = inst.baseline();
        let mut t = Tracker::new(b.hashes.clone());
        assert_eq!(b.required, vec![Part::DimseFrontend]);
        let k = key();
        inst.write("cert.pem", &cert_for(&k));
        inst.write("key.pem", &k.serialize_pem());
        assert_eq!(outcome(&inst, &b, &mut t), Some(true));
    }

    #[test]
    fn backend_crl_and_pki_files_are_not_watched() {
        let inst = Instance::new(
            "tls_client_ca = \"ca.pem\"\ntls_crl = \"crl.pem\"\ntls_client_auth_dimse = \"required\"\n\
             [backend]\nmode = \"dimse\"\n\
             [dimse_client]\nhost = \"pacs\"\nport = 104\ncalling_ae_title = \"GW\"\ncalled_ae_title = \"PACS\"\n\
             tls_ca_cert = \"pacs-ca.pem\"\ntls_client_cert = \"dimse-cert.pem\"\ntls_client_key = \"dimse-key.pem\"\n\
             [[move_destinations]]\nae_title = \"DEST\"\nhost = \"h\"\nport = 104\ntls_client_cert = \"dest-cert.pem\"\ntls_client_key = \"dest-key.pem\"\n\
             [pki]\nca_cert = \"pki-ca.pem\"\nca_key = \"pki-ca.key\"\n",
        );
        let files = watched_files(&inst.config());
        assert_eq!(files, vec![inst.path("cert.pem"), inst.path("key.pem"), inst.path("ca.pem")]);
    }

    #[test]
    fn tls_off_watches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gw.toml");
        std::fs::write(&path, "[frontend]\nmode = \"dimse\"\n").unwrap();
        assert!(watched_files(&crate::config::parse_file(&path).unwrap()).is_empty());

        let inst = Instance::new("tls_dimse_enabled = false\n");
        assert!(watched_files(&inst.config()).is_empty());
    }

    #[test]
    fn client_side_builder_rejects_a_mismatched_pair() {
        let inst = Instance::new("");
        inst.write("other-key.pem", &key().serialize_pem());
        let err = crate::backend::tls::build_pinned_rustls_client_config(
            &[],
            Some(&inst.path("cert.pem")),
            Some(&inst.path("other-key.pem")),
            &[&rustls::version::TLS13],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("Invalid client certificate"), "{err:#}");
    }

    #[test]
    fn collector_ca_is_watched_and_frontend_expiry_is_read() {
        let inst = Instance::new("[otel]\nendpoint = \"https://c:4318\"\ntls_ca_cert = \"otel-ca.pem\"\n");
        let config = inst.config();
        let files: Vec<_> = files(&config, Part::Telemetry).into_iter().map(|f| f.path).collect();
        assert_eq!(files, vec![inst.path("otel-ca.pem")]);
        assert!(parts(&config).contains(&Part::Telemetry));
        inst.write("cert.pem", &cert_for(&key()));
        assert!(frontend_expiry(&config).is_some_and(|t| t > 0));
    }

    #[test]
    fn audit_sender_falls_back_to_the_frontend_pair() {
        let inst = Instance::new(
            "[atna.audit]\nenabled = true\nhost = \"arr\"\ntls_ca_cert = \"arr-ca.pem\"\n",
        );
        let config = inst.config();
        let files: Vec<_> = files(&config, Part::AuditSender).into_iter().map(|f| f.path).collect();
        assert_eq!(files, vec![inst.path("arr-ca.pem"), inst.path("cert.pem"), inst.path("key.pem")]);
    }
}
