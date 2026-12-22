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
//! `[auth]` and `[pki]`: who may call the gateway, and its own certificate authority.

use super::default_true;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct ClientAuthConfig {
    pub ae_title: String,
    #[serde(default)]
    pub description: String,
    /// hex(SHA-256(jwt_string)) — the plaintext token is never stored.
    /// Empty for a client that has no token (one adopted on the Clients page).
    #[serde(default)]
    pub token_hash: String,
    /// Serial (hex) of the certificate the gateway CA issued to this client.
    /// What revoking the client adds to the CRL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_serial: Option<String>,
    /// SHA-256 of that certificate, hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_fingerprint: Option<String>,
    /// When that certificate expires, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cert_not_after: Option<String>,
    /// When the client was onboarded, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthConfig {
    /// 32-byte HMAC-SHA256 signing key, hex-encoded (64 hex chars).
    pub secret_key: String,
    #[serde(default)]
    pub clients: Vec<ClientAuthConfig>,
    /// Tie a token to the identity it was issued for: a DIMSE caller's AE
    /// title, and the common name of any client certificate, must equal the
    /// token's subject. On by default; `false` restores the behaviour before
    /// plan 31, where any registered token was accepted from any caller.
    #[serde(default = "default_true")]
    pub bind_identity: bool,
}

/// Where the gateway keeps its own certificate authority.
///
/// Every key is optional: the default is a folder per instance next to the
/// configuration, `pki/<instance>/`, see [`crate::pki::PkiPaths`].
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PkiConfig {
    /// CA certificate, PEM.
    pub ca_cert: Option<PathBuf>,
    /// CA private key, PEM. Written 0600 and never overwritten.
    pub ca_key: Option<PathBuf>,
    /// The CRL the CA signs when a client is revoked.
    pub crl: Option<PathBuf>,
}
