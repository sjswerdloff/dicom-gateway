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
//! `[atna]`: the audit trail's sender and repository, and what `enforce` refuses.

use super::{
    default_true, BackendMode, Config, FhirMode, FrontendClientAuthMode, FrontendMode,
};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

/// IHE ATNA audit trail (plans 43 and 44).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AtnaConfig {
    /// ITI-19 strict mode: refuse a configuration in which any connection
    /// carrying PHI is not mutually authenticated TLS ([`atna_refusals`]).
    #[serde(default)]
    pub enforce: bool,
    /// `AuditSourceID` of every audit message. Defaults to `name`, else the
    /// host name.
    pub audit_source_id: Option<String>,
    /// `AuditEnterpriseSiteID`, e.g. the hospital's name.
    pub enterprise_site_id: Option<String>,
    /// The audit record repository inside the gateway.
    pub repository: Option<AuditRepositoryConfig>,
    /// A remote Audit Record Repository every message is sent to (ITI-20).
    pub audit: Option<AuditSenderConfig>,
}

/// How audit messages reach a remote ARR.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditTransport {
    /// Syslog over TLS, RFC 5425.
    #[default]
    Tls,
    /// Syslog over UDP, RFC 5426: neither authenticated nor encrypted.
    Udp,
}

impl AuditTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            AuditTransport::Tls => "tls",
            AuditTransport::Udp => "udp",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AuditSenderConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    /// Defaults to 6514 for TLS (RFC 5425) and 514 for UDP (RFC 5426).
    pub port: Option<u16>,
    #[serde(default)]
    pub transport: AuditTransport,
    /// CA (or the ARR's own certificate) to trust; without it the OS store.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate for mutual TLS; defaults to `[frontend] tls_cert`.
    pub tls_client_cert: Option<PathBuf>,
    /// Defaults to `[frontend] tls_key`.
    pub tls_client_key: Option<PathBuf>,
    /// Where messages wait until the ARR has them. Defaults to
    /// `audit/<instance>-spool` next to the config.
    pub spool_dir: Option<PathBuf>,
    /// Spool size beyond which new messages are dropped (and counted).
    #[serde(default = "default_audit_spool_max_bytes")]
    pub spool_max_bytes: u64,
}

impl AuditSenderConfig {
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(match self.transport {
            AuditTransport::Tls => 6514,
            AuditTransport::Udp => 514,
        })
    }
}

fn default_audit_spool_max_bytes() -> u64 { 100 * 1024 * 1024 }

#[derive(Debug, Clone, Deserialize)]
pub struct AuditRepositoryConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// SQLite file. Defaults to `audit/<instance>.db` next to the config, so
    /// instances sharing a folder keep separate logs.
    pub db: Option<PathBuf>,
    /// Longest message stored whole, in bytes; longer ones are stored
    /// truncated and flagged.
    #[serde(default = "default_audit_max_message")]
    pub max_message: usize,
    /// Days a record is kept; `0` keeps everything. Six years by default, a
    /// common regulatory minimum (plan 44 open decision 2).
    #[serde(default = "default_audit_retain_days")]
    pub retain_days: u64,
    /// Receive other systems' audit messages (ITI-20) as syslog over TLS,
    /// RFC 5425, e.g. `"0.0.0.0:6514"`. Uses the `[frontend]` certificate and
    /// requires a client certificate verified against `[frontend]
    /// tls_client_ca` (plan 44 part B).
    pub listen_tls: Option<String>,
    /// Receive them as syslog over UDP, RFC 5426, e.g. `"0.0.0.0:514"`:
    /// neither encrypted nor authenticated.
    pub listen_udp: Option<String>,
    /// Senders accepted on both listeners, as `address/prefix` or a single
    /// address. Empty accepts every sender (TLS still needs a certificate).
    #[serde(default)]
    pub allowed_networks: Vec<String>,
}

impl AuditRepositoryConfig {
    /// `listen_tls`, parsed; `validate` has checked it.
    pub fn listen_tls_addr(&self) -> Result<Option<SocketAddr>> {
        parse_listen(&self.listen_tls, "listen_tls")
    }

    pub fn listen_udp_addr(&self) -> Result<Option<SocketAddr>> {
        parse_listen(&self.listen_udp, "listen_udp")
    }

    pub fn networks(&self) -> Result<Vec<IpNetwork>> {
        self.allowed_networks
            .iter()
            .map(|n| n.parse().map_err(|e| anyhow!("[atna.repository] allowed_networks: {e}")))
            .collect()
    }

    /// Whether this repository receives messages from other systems.
    pub fn receives(&self) -> bool {
        self.listen_tls.is_some() || self.listen_udp.is_some()
    }
}

fn parse_listen(value: &Option<String>, key: &str) -> Result<Option<SocketAddr>> {
    value
        .as_deref()
        .map(|v| {
            v.trim()
                .parse()
                .map_err(|_| anyhow!("[atna.repository] {key} = {v:?} is not an address and port, e.g. \"0.0.0.0:6514\""))
        })
        .transpose()
}

/// An IP network, `10.20.0.0/16`, or a single address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNetwork {
    addr: IpAddr,
    prefix: u8,
}

impl IpNetwork {
    /// Whether `ip` is in this network; an IPv4-mapped IPv6 address counts
    /// as the IPv4 address it maps.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip.to_canonical()) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.prefix)).unwrap_or(0);
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

impl std::str::FromStr for IpNetwork {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, String> {
        let s = s.trim();
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };
        let addr: IpAddr = addr.parse().map_err(|_| format!("{s:?} is not an address or a network like 10.20.0.0/16"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(p) => p.parse::<u8>().ok().filter(|&p| p <= max).ok_or_else(|| format!("{s:?}: the prefix must be 0 to {max}"))?,
            None => max,
        };
        Ok(IpNetwork { addr, prefix })
    }
}

fn default_audit_max_message() -> usize { 65536 }
fn default_audit_retain_days() -> u64 { 2190 }

/// RFC 5425 requires a receiver to accept messages of at least this size.
pub const AUDIT_MIN_MESSAGE: usize = 2048;

/// The ITI-20 receiver of `[atna.repository]` (plan 44 part B): parseable
/// addresses and networks, the frontend's certificate and client CA for TLS,
/// and no forwarding back into itself.
pub(super) fn validate_audit_receiver(config: &Config, repo: &AuditRepositoryConfig) -> Result<()> {
    let tls = repo.listen_tls_addr()?;
    let udp = repo.listen_udp_addr()?;
    repo.networks()?;
    if tls.is_some() {
        let fe = &config.frontend;
        if fe.tls_cert.is_none() || fe.tls_key.is_none() {
            return Err(anyhow!(
                "[atna.repository] listen_tls needs the gateway's certificate: set [frontend] tls_cert and tls_key"
            ));
        }
        if fe.tls_client_ca.is_none() {
            return Err(anyhow!(
                "[atna.repository] listen_tls authenticates its senders by certificate (ITI-19): set [frontend] tls_client_ca"
            ));
        }
    }
    if let Some(sender) = config.audit_sender() {
        let listener = match sender.transport {
            AuditTransport::Tls => tls,
            AuditTransport::Udp => udp,
        };
        if let Some(listener) = listener
            && listener.port() == sender.port()
            && is_this_host(sender.host.trim(), listener.ip())
        {
            return Err(anyhow!(
                "[atna.audit] host {}:{} is this instance's own [atna.repository] listener: records would be \
                 forwarded to themselves",
                sender.host.trim(),
                sender.port()
            ));
        }
    }
    Ok(())
}

/// Whether `host` names the machine a listener bound to `bind` runs on, as
/// far as that can be told without DNS: a loopback name or address, or the
/// bind address itself.
fn is_this_host(host: &str, bind: IpAddr) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified() || ip == bind)
}

/// Every connection that `[atna] enforce = true` refuses, each naming the
/// key to change (plan 43 step 5). Empty when the configuration meets
/// ITI-19: every listener requires a client certificate, every outbound
/// connection is TLS with a client certificate of its own.
///
/// One path is decided at runtime instead: the C-MOVE auto-route
/// `RET<port>`, which the C-MOVE handler refuses under `enforce`.
pub fn atna_refusals(config: &Config) -> Vec<String> {
    let mut refusals = Vec::new();
    let mut refuse = |text: String| refusals.push(text);
    let https = |url: &str| url.trim_start().to_ascii_lowercase().starts_with("https://");
    let fe = &config.frontend;

    // Listeners.
    let dimse = matches!(fe.mode, FrontendMode::Dimse | FrontendMode::Both);
    let dicomweb = matches!(fe.mode, FrontendMode::DicomWeb | FrontendMode::Both);
    if dimse && !fe.dimse_tls_enabled() {
        refuse("the DIMSE listener has no TLS: set [frontend] tls_dimse_enabled = true with tls_cert and tls_key".into());
    }
    if dimse && fe.tls_client_auth_dimse != FrontendClientAuthMode::Required {
        refuse("the DIMSE listener accepts callers without a certificate: set [frontend] tls_client_auth_dimse = \"required\"".into());
    }
    if dicomweb && !fe.dicomweb_tls_enabled() {
        refuse("the DICOMweb listener has no TLS: set [frontend] tls_dicomweb_enabled = true with tls_cert and tls_key".into());
    }
    if dicomweb && fe.tls_client_auth_dicomweb != FrontendClientAuthMode::Required {
        refuse("the DICOMweb listener accepts clients without a certificate: set [frontend] tls_client_auth_dicomweb = \"required\"".into());
    }
    if config.admin.enabled && config.admin.socket_addr().is_ok_and(|a| !a.ip().is_loopback()) {
        if config.admin.tls_material().is_none() {
            refuse("[admin] bind_addr is not loopback and has no TLS: set [admin] tls_cert and tls_key".into());
        }
        if !config.admin.require_client_cert {
            refuse("[admin] bind_addr is not loopback: set [admin] require_client_cert = true".into());
        }
    }
    if let Some(archive) = config.archive_browser()
        && archive.browser_socket_addr().is_ok_and(|a| !a.ip().is_loopback())
    {
        refuse("the archive browser has neither TLS nor a login: set [archive] browser_bind_addr to a loopback address".into());
    }

    // Outbound connections.
    if config.backend.mode == BackendMode::DicomWeb
        && let Some(dw) = &config.dicomweb
    {
        if !dw.use_tls_enabled() || !https(&dw.base_url) {
            refuse("[dicomweb] base_url is not https".into());
        }
        if dw.tls_client_cert.is_none() {
            refuse("[dicomweb] has no client certificate: set tls_client_cert and tls_client_key".into());
        }
    }
    if config.backend.mode == BackendMode::Dimse
        && let Some(dc) = &config.dimse_client
    {
        if !dc.use_tls_enabled() {
            refuse("[dimse_client] has no TLS: set use_tls = true".into());
        }
        if dc.tls_client_cert.is_none() {
            refuse("[dimse_client] has no client certificate: set tls_client_cert and tls_client_key".into());
        }
    }
    for dest in &config.move_destinations {
        let name = dest.ae_title.trim();
        if dest.host.is_some() && dest.tls_server_name.is_none() {
            refuse(format!("[[move_destinations]] {name} has no TLS: set tls_server_name"));
        }
        if dest.send_rs_url.as_deref().is_some_and(|u| !https(u)) {
            refuse(format!("[[move_destinations]] {name} send_rs_url is not https"));
        }
        if dest.tls_client_cert.is_none() {
            refuse(format!("[[move_destinations]] {name} has no client certificate: set tls_client_cert and tls_client_key"));
        }
    }
    if let Some(fhir) = &config.fhir
        && fhir.mode == FhirMode::Remote
    {
        if !https(fhir.endpoint.as_deref().unwrap_or("")) {
            refuse("[fhir] endpoint is not https".into());
        }
        if fhir.tls_client_cert.is_none() {
            refuse("[fhir] has no client certificate: set tls_client_cert and tls_client_key".into());
        }
        if fhir.oauth.as_ref().is_some_and(|o| !https(&o.token_endpoint)) {
            refuse("[fhir.oauth] token_endpoint is not https".into());
        }
    }
    if config.audit_repository().is_some_and(|r| r.listen_udp.is_some()) {
        refuse("[atna.repository] listen_udp receives audit messages neither encrypted nor authenticated: remove it, and use listen_tls".into());
    }
    if let Some(sender) = config.audit_sender() {
        match sender.transport {
            AuditTransport::Udp => {
                refuse("[atna.audit] transport = \"udp\" is neither encrypted nor authenticated: use \"tls\"".into())
            }
            AuditTransport::Tls => {
                if sender.tls_ca_cert.is_none() {
                    refuse("[atna.audit] has no tls_ca_cert to authenticate the Audit Record Repository".into());
                }
                if sender.tls_client_cert.is_none() && fe.tls_cert.is_none() {
                    refuse("[atna.audit] has no client certificate: set tls_client_cert and tls_client_key, or [frontend] tls_cert".into());
                }
            }
        }
    }
    refusals
}
