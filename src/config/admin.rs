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
//! `[admin]` and `[performance]`: the admin UI and what its Performance tab records.

use super::{default_true, FrontendTlsVersionMode};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// One operator account for the browser administration UI.
///
/// Separate from `[auth]`: those are AE-title-scoped JWT clients that read and
/// write *data*, these are people who administer the gateway. Conflating them
/// would let a vendor's transfer credential reconfigure the instance.
#[derive(Debug, Clone, Deserialize)]
pub struct AdminUserConfig {
    pub name: String,
    /// argon2id PHC string, written by the password tooling — never a plaintext
    /// password. An account whose hash is empty can never authenticate.
    #[serde(default)]
    pub password_hash: String,
    /// May read the audit repository (plan 44). Off by default: the audit
    /// log names patients and who looked at them.
    #[serde(default)]
    pub audit_reader: bool,
}

/// Browser administration and observation UI, served by the instance itself.
///
/// Each instance serves its own UI on its own port, so several gateways sharing
/// a deployment folder stay independently observable.
#[derive(Debug, Clone, Deserialize)]
pub struct AdminConfig {
    /// Serve the UI at all. Off by default: an instance nobody asked to
    /// administer from a browser opens no extra port.
    #[serde(default)]
    pub enabled: bool,
    /// Address to serve on. Loopback by default — reaching the UI across the
    /// network is an explicit decision, and one that carries requirements (see
    /// [`AdminConfig::listen_refusal`]).
    #[serde(default = "default_admin_bind_addr")]
    pub bind_addr: String,
    /// TLS certificate for the admin listener. Deliberately independent of the
    /// `[frontend]` material — see [`AdminConfig::tls_material`].
    pub tls_cert: Option<PathBuf>,
    /// Private key matching `tls_cert`.
    pub tls_key: Option<PathBuf>,
    /// TLS protocol versions for the admin listener. Defaults to TLS 1.3 only.
    #[serde(default)]
    pub tls_version_mode: FrontendTlsVersionMode,
    /// Demand a client certificate on top of the session login, verified
    /// against `tls_client_ca`.
    #[serde(default)]
    pub require_client_cert: bool,
    /// CA bundle the admin UI verifies operator certificates against.
    ///
    /// Separate from `[frontend] tls_client_ca`, which also trusts the gateway
    /// CA once clients are onboarded: a certificate issued to a modality must
    /// not open the admin UI. Unset, the frontend's CA is used — but never when
    /// that is the gateway CA or the bundle that contains it.
    pub tls_client_ca: Option<PathBuf>,
    /// How long a login stays valid.
    #[serde(default = "default_session_ttl_minutes")]
    pub session_ttl_minutes: u64,
    /// Permit the UI to write the configuration file.
    #[serde(default = "default_true")]
    pub allow_config_write: bool,
    /// Serve `/api/backend/auth-token`, which replaces the relaying backend's
    /// fallback `auth_token` at runtime, without a restart (plan 40). The
    /// endpoint takes no session and no CSRF header, so a rotator script can
    /// call it; it relies on the listener's binding, TLS and client
    /// certificate alone. Off by default.
    #[serde(default)]
    pub allow_token_api: bool,
    /// Waive the account requirement for a non-loopback `bind_addr`, so the
    /// UI can be served across the network without a login. Meant for closed
    /// test networks; TLS is still required. Configured accounts still demand
    /// a login — this only permits running without any.
    #[serde(default)]
    pub allow_network_without_login: bool,
    /// Waive the TLS requirement for a non-loopback `bind_addr`, so the UI can
    /// be served across the network over plain HTTP. Meant for closed test
    /// networks. A login, if accounts are configured, then travels in clear.
    #[serde(default)]
    pub allow_network_without_tls: bool,
    #[serde(default)]
    pub users: Vec<AdminUserConfig>,
}

impl Default for AdminConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: default_admin_bind_addr(),
            tls_cert: None,
            tls_key: None,
            tls_version_mode: FrontendTlsVersionMode::default(),
            require_client_cert: false,
            tls_client_ca: None,
            session_ttl_minutes: default_session_ttl_minutes(),
            allow_config_write: true,
            allow_token_api: false,
            allow_network_without_login: false,
            allow_network_without_tls: false,
            users: Vec::new(),
        }
    }
}

impl AdminConfig {
    /// Parsed listen address, or the parse error.
    pub fn socket_addr(&self) -> Result<std::net::SocketAddr> {
        self.bind_addr
            .parse()
            .map_err(|e| anyhow!("Invalid [admin] bind_addr {:?}: {e}", self.bind_addr))
    }

    /// Certificate and key for the admin listener, or `None` for plain HTTP.
    ///
    /// Deliberately does **not** fall back to the `[frontend]` certificate.
    /// Inheriting it would mean that merely enabling the UI on a TLS-configured
    /// instance silently produced an HTTPS listener, leaving the operator to
    /// guess the scheme — and guessing wrong answers a browser with a TLS alert
    /// rendered as line noise. The scheme is now a direct consequence of
    /// whether these two keys are set.
    pub fn tls_material(&self) -> Option<(&Path, &Path)> {
        match (&self.tls_cert, &self.tls_key) {
            (Some(cert), Some(key)) => Some((cert.as_path(), key.as_path())),
            _ => None,
        }
    }

    /// URL scheme this listener answers on.
    pub fn scheme(&self) -> &'static str {
        if self.tls_material().is_some() { "https" } else { "http" }
    }

    /// URL to point a browser at, or `None` when the UI is switched off.
    ///
    /// A wildcard bind is an address to *listen* on, not one to *connect* to:
    /// `http://0.0.0.0:8443` is refused outright by some browsers and resolved
    /// unpredictably by others. Loopback is the one address a wildcard listener
    /// is always reachable on from the machine running it, which is where the
    /// tray offering this link also runs.
    pub fn browse_url(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let addr = self.socket_addr().ok()?;
        let host = match addr.ip() {
            std::net::IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
            std::net::IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_string(),
            std::net::IpAddr::V4(ip) => ip.to_string(),
            // A literal IPv6 host in a URL has to be bracketed.
            std::net::IpAddr::V6(ip) => format!("[{ip}]"),
        };
        Some(format!("{}://{host}:{}/", self.scheme(), addr.port()))
    }

    /// Why this listener must not be started, or `None` when it may be.
    ///
    /// Everything admin-related refuses the *listener*, never the gateway: a
    /// typo in a UI setting must not take DICOM service off the air. The caller
    /// logs the reason at ERROR and carries on serving.
    ///
    /// The payload behind this port is the same transfer metadata the observe
    /// endpoint restricts to the owning user — study, series and SOP instance
    /// UIDs, peer AE titles — so exposing it beyond loopback is gated on TLS
    /// and on there being an account to authenticate against.
    pub fn listen_refusal(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }

        let addr = match self.socket_addr() {
            Ok(addr) => addr,
            Err(e) => return Some(e.to_string()),
        };

        if addr.ip().is_loopback() {
            return None;
        }

        if !self.allow_network_without_tls && self.tls_material().is_none() {
            return Some(format!(
                "[admin] bind_addr {addr} is not loopback, which requires TLS: set \
                 admin.tls_cert and admin.tls_key \
                 (or admin.allow_network_without_tls = true on a closed test network)"
            ));
        }

        if !self.allow_network_without_login
            && self.users.iter().all(|u| u.password_hash.trim().is_empty())
        {
            return Some(format!(
                "[admin] bind_addr {addr} is not loopback, which requires at least one \
                 [[admin.users]] entry carrying a password_hash \
                 (or admin.allow_network_without_login = true on a closed test network)"
            ));
        }

        None
    }
}

/// One kind of operation the admin UI's Performance tab can record.
#[derive(Debug)]
pub struct PerfOperation {
    /// Identifier used in `[performance] exclude` and on the wire.
    pub id: &'static str,
    pub label: &'static str,
}

/// Every recordable operation kind, in the order the Performance tab lists them.
///
/// Plain data beside the configuration that names it, apart from the gateway's
/// own `OpKind`, so the config editor's form can list it without the
/// measurement code. A test in the gateway pins the two to each other.
pub const PERF_OPERATIONS: &[PerfOperation] = &[
    PerfOperation { id: "c_echo", label: "C-ECHO" },
    PerfOperation { id: "c_find", label: "C-FIND" },
    PerfOperation { id: "c_get", label: "C-GET" },
    PerfOperation { id: "c_move", label: "C-MOVE" },
    PerfOperation { id: "c_store", label: "C-STORE" },
    PerfOperation { id: "qido_studies", label: "QIDO-RS studies" },
    PerfOperation { id: "qido_series", label: "QIDO-RS series" },
    PerfOperation { id: "qido_instances", label: "QIDO-RS instances" },
    PerfOperation { id: "wado_study", label: "WADO-RS study" },
    PerfOperation { id: "wado_series", label: "WADO-RS series" },
    PerfOperation { id: "wado_instance", label: "WADO-RS instance" },
    PerfOperation { id: "wado_metadata", label: "WADO-RS metadata" },
    PerfOperation { id: "wado_bulkdata", label: "WADO-RS bulk data" },
    PerfOperation { id: "wado_frames", label: "WADO-RS frames" },
    PerfOperation { id: "stow", label: "STOW-RS" },
    PerfOperation { id: "delete", label: "DELETE" },
    PerfOperation { id: "send_rs", label: "SEND-RS" },
    PerfOperation { id: "changes", label: "Changes feed" },
    PerfOperation { id: "fhir", label: "FHIR" },
];

/// What the admin UI's Performance tab records.
#[derive(Debug, Clone, Deserialize)]
pub struct PerformanceConfig {
    /// Operation kinds not recorded at all, by [`PerfOperation::id`]. The tab
    /// can switch one back on until the next restart.
    ///
    /// Defaults to the change feed: clients poll it continuously, and every
    /// poll would otherwise be a near-identical row crowding out the rest.
    /// An id that names no operation is logged and ignored, never fatal.
    #[serde(default = "default_perf_exclude")]
    pub exclude: Vec<String>,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self { exclude: default_perf_exclude() }
    }
}

fn default_perf_exclude() -> Vec<String> { vec!["changes".to_string()] }
fn default_admin_bind_addr() -> String { "127.0.0.1:8443".to_string() }
fn default_session_ttl_minutes() -> u64 { 60 }
