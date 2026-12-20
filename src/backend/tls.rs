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
use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme, SupportedProtocolVersion,
};
use sha2::{Digest, Sha256};

pub struct OutboundTlsPaths<'a> {
    pub ca_cert: Option<&'a Path>,
    pub client_cert: Option<&'a Path>,
    pub client_key: Option<&'a Path>,
}

/// rustls `ClientConfig` for DIMSE-TLS (consumed by `dicom-ul`). TLS 1.3 only.
pub fn build_rustls_client_config(paths: OutboundTlsPaths<'_>) -> Result<Arc<ClientConfig>> {
    let buf: [&Path; 1];
    let ca_certs: &[&Path] = match paths.ca_cert {
        Some(p) => {
            buf = [p];
            &buf
        }
        None => &[],
    };
    let config = build_pinned_rustls_client_config(
        ca_certs,
        paths.client_cert,
        paths.client_key,
        &[&rustls::version::TLS13],
    )?;
    Ok(Arc::new(config))
}

/// reqwest `Client` pinned against any of `ca_certs`. Use when a single client
/// needs to reach multiple servers (e.g. FHIR endpoint + OAuth token endpoint)
/// behind different self-signed certs.
pub fn build_reqwest_client_multi_pin(
    ca_certs: &[&Path],
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
) -> Result<reqwest::Client> {
    reqwest_builder_multi_pin(ca_certs, client_cert, client_key)?
        .build()
        .context("Failed to build TLS-enabled HTTP client")
}

/// reqwest client builder whose TLS backend is the pinning verifier, for the
/// caller to finish. TLS 1.2 + 1.3.
pub fn reqwest_builder(paths: OutboundTlsPaths<'_>) -> Result<reqwest::ClientBuilder> {
    let ca_certs: Vec<&Path> = paths.ca_cert.into_iter().collect();
    reqwest_builder_multi_pin(&ca_certs, paths.client_cert, paths.client_key)
}

/// [`reqwest_builder`] for a blocking client, trusting `ca_cert`. Build and
/// drop the client outside any Tokio runtime.
pub fn blocking_reqwest_builder(ca_cert: Option<&Path>) -> Result<reqwest::blocking::ClientBuilder> {
    let ca_certs: Vec<&Path> = ca_cert.into_iter().collect();
    let tls_config = build_pinned_rustls_client_config(
        &ca_certs,
        None,
        None,
        &[&rustls::version::TLS13, &rustls::version::TLS12],
    )?;
    Ok(reqwest::blocking::ClientBuilder::new().use_preconfigured_tls(tls_config))
}

fn reqwest_builder_multi_pin(
    ca_certs: &[&Path],
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
) -> Result<reqwest::ClientBuilder> {
    let tls_config = build_pinned_rustls_client_config(
        ca_certs,
        client_cert,
        client_key,
        &[&rustls::version::TLS13, &rustls::version::TLS12],
    )?;
    Ok(reqwest::ClientBuilder::new().use_preconfigured_tls(tls_config))
}

/// Build a rustls `ClientConfig` whose verifier pins the SHA-256 fingerprint
/// of every certificate in `ca_certs`, and otherwise falls back to webpki
/// against the OS trust store. Pinning is required on Windows where
/// `rustls-platform-verifier` ignores extra roots for self-signed leaf certs
/// (see fix history in commit message for details).
pub fn build_pinned_rustls_client_config(
    ca_certs: &[&Path],
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
    protocol_versions: &[&'static SupportedProtocolVersion],
) -> Result<ClientConfig> {
    let provider = crypto_provider();
    let verifier = build_verifier(ca_certs, provider.clone())?;

    let builder = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(protocol_versions)
        .context("Unsupported rustls protocol version selection")?
        .dangerous()
        .with_custom_certificate_verifier(verifier);

    let config = match (client_cert, client_key) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_cert_chain(cert_path)?;
            let key = load_private_key(key_path)?;
            builder
                .with_client_auth_cert(certs, key)
                .context("Invalid client certificate/private key")?
        }
        _ => builder.with_no_client_auth(),
    };

    Ok(config)
}

// ── Pinning verifier ──────────────────────────────────────────────────────────

/// Every certificate in `ca_certs` becomes a trust anchor beside the OS roots, so a
/// server's chain must be signed up to one of them and must name the server (#13).
/// A root and an intermediate both work as an anchor. A self-signed leaf is also
/// remembered by fingerprint, matched only as the server's end-entity certificate.
fn build_verifier(
    ca_certs: &[&Path],
    provider: Arc<CryptoProvider>,
) -> Result<Arc<PinnedThenWebPkiVerifier>> {
    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }

    let mut pinned = HashSet::new();
    for ca_path in ca_certs {
        for cert in load_cert_chain(ca_path)? {
            pinned.insert(cert_fingerprint(&cert));
            // A certificate webpki cannot use as an anchor stays pinned only as an
            // exact end-entity; anything signed by it is then refused (fail closed).
            let _ = roots.add(cert);
        }
    }

    let inner = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider)
        .build()
        .context("Failed to build webpki verifier")?;
    Ok(Arc::new(PinnedThenWebPkiVerifier { pinned, inner }))
}

#[derive(Debug)]
struct PinnedThenWebPkiVerifier {
    pinned: HashSet<[u8; 32]>,
    inner: Arc<WebPkiServerVerifier>,
}

impl ServerCertVerifier for PinnedThenWebPkiVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        // Only the server's own certificate may match a pin: the handshake signature
        // proves the server holds its key. A pinned CA certificate is public, so a match
        // among `intermediates` proves nothing (#13); CAs are trust anchors in `inner`.
        if self.pinned.contains(&cert_fingerprint(end_entity)) {
            return Ok(ServerCertVerified::assertion());
        }
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// The crypto provider for every rustls config and verifier the gateway
/// builds: the process default if one is installed, aws-lc-rs otherwise.
///
/// rustls 0.23.49 deprecated the builders that pick a provider implicitly,
/// so callers pass this one explicitly.
pub fn crypto_provider() -> Arc<CryptoProvider> {
    match CryptoProvider::get_default() {
        Some(p) => p.clone(),
        None => Arc::new(rustls::crypto::aws_lc_rs::default_provider()),
    }
}

fn cert_fingerprint(cert: &CertificateDer<'_>) -> [u8; 32] {
    Sha256::digest(cert.as_ref()).into()
}

fn load_cert_chain(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read certificate file {}", path.display()))?;
    let certs: std::result::Result<Vec<_>, _> =
        rustls_pemfile::certs(&mut Cursor::new(pem)).collect();
    certs.with_context(|| format!("Invalid certificate PEM in {}", path.display()))
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let pem = std::fs::read(path)
        .with_context(|| format!("Cannot read private key {}", path.display()))?;
    rustls_pemfile::private_key(&mut Cursor::new(pem))
        .with_context(|| format!("Cannot parse private key in {}", path.display()))?
        .context("No private key found in PEM file")
}

#[cfg(test)]
mod pin_tests {
    //! #13: a pinned CA is a trust anchor, never a fingerprint to find somewhere in the chain.
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
    use std::io::Write;

    struct Pki {
        root: CertificateDer<'static>,
        intermediate: CertificateDer<'static>,
        leaf: CertificateDer<'static>,
    }

    fn ca_params(cn: &str) -> CertificateParams {
        let mut p = CertificateParams::new(Vec::<String>::new()).expect("params");
        p.distinguished_name.push(DnType::CommonName, cn);
        p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        p
    }

    /// Root -> intermediate -> leaf for `localhost`, as step-ca issues them.
    fn pki() -> Pki {
        let root_key = KeyPair::generate().expect("key");
        let root_params = ca_params("Test Root");
        let root = root_params.self_signed(&root_key).expect("root");
        let root_issuer = Issuer::new(root_params, root_key);

        let int_key = KeyPair::generate().expect("key");
        let int_params = ca_params("Test Intermediate");
        let intermediate = int_params
            .signed_by(&int_key, &root_issuer)
            .expect("intermediate");
        let int_issuer = Issuer::new(int_params, int_key);

        let leaf_key = KeyPair::generate().expect("key");
        let leaf_params = CertificateParams::new(vec!["localhost".to_string()]).expect("params");
        let leaf = leaf_params.signed_by(&leaf_key, &int_issuer).expect("leaf");
        Pki {
            root: root.der().clone(),
            intermediate: intermediate.der().clone(),
            leaf: leaf.der().clone(),
        }
    }

    fn self_signed(name: &str) -> CertificateDer<'static> {
        let key = KeyPair::generate().expect("key");
        let params = CertificateParams::new(vec![name.to_string()]).expect("params");
        params.self_signed(&key).expect("cert").der().clone()
    }

    fn pem_file(certs: &[&CertificateDer<'_>]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().expect("temp file");
        use base64::Engine as _;
        for c in certs {
            let b64 = base64::engine::general_purpose::STANDARD.encode(c.as_ref());
            writeln!(f, "-----BEGIN CERTIFICATE-----").expect("write");
            for line in b64.as_bytes().chunks(64) {
                f.write_all(line).expect("write");
                writeln!(f).expect("write");
            }
            writeln!(f, "-----END CERTIFICATE-----").expect("write");
        }
        f
    }

    fn verify(
        pinned: &[&CertificateDer<'_>],
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &str,
    ) -> bool {
        let file = pem_file(pinned);
        let verifier =
            build_verifier(&[file.path()], crypto_provider()).expect("verifier");
        let server = ServerName::try_from(name.to_string()).expect("name");
        verifier
            .verify_server_cert(end_entity, intermediates, &server, &[], UnixTime::now())
            .is_ok()
    }

    #[test]
    fn a_server_chained_to_a_pinned_root_is_trusted() {
        let p = pki();
        assert!(verify(
            &[&p.root],
            &p.leaf,
            std::slice::from_ref(&p.intermediate),
            "localhost"
        ));
    }

    #[test]
    fn a_server_chained_to_a_pinned_intermediate_is_trusted() {
        let p = pki();
        assert!(verify(
            &[&p.intermediate],
            &p.leaf,
            std::slice::from_ref(&p.intermediate),
            "localhost"
        ));
    }

    #[test]
    fn a_self_signed_impostor_carrying_the_pinned_ca_is_refused() {
        let p = pki();
        let rogue = self_signed("evil.example");
        assert!(!verify(
            &[&p.intermediate],
            &rogue,
            std::slice::from_ref(&p.intermediate),
            "localhost"
        ));
        assert!(!verify(
            &[&p.root],
            &rogue,
            &[p.intermediate.clone(), p.root.clone()],
            "localhost"
        ));
    }

    #[test]
    fn a_trusted_chain_for_another_name_is_refused() {
        let p = pki();
        assert!(!verify(
            &[&p.root],
            &p.leaf,
            std::slice::from_ref(&p.intermediate),
            "pacs.example.org"
        ));
    }

    #[test]
    fn a_pinned_self_signed_leaf_is_trusted_as_the_server_certificate() {
        let leaf = self_signed("devserver.local");
        assert!(verify(&[&leaf], &leaf, &[], "devserver.local"));
    }
}
