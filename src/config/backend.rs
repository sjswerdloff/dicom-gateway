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
//! `[backend]` and the three backends it chooses from: `[dicomweb]`, `[archive]` and
//! `[dimse_client]`. Also `[render]`, which decodes what a backend holds.

use super::{
    default_acquire_timeout_secs, default_max_associations, default_max_pdu, default_true,
    BackendEncoding, DicomWebService, DimseService,
};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackendMode {
    DicomWeb,
    #[default]
    Archive,
    Dimse,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BackendConfig {
    #[serde(default)]
    pub mode: BackendMode,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DicomWebConfig {
    pub base_url: String,
    /// Explicitly enable TLS for the outbound DICOMWeb backend connection.
    ///
    /// If omitted, TLS is inferred from `base_url` (https://) and TLS material.
    pub use_tls: Option<bool>,
    /// Optional hostname override for TLS verification/SNI.
    pub tls_server_name: Option<String>,
    /// Custom CA certificate (PEM) used to verify HTTPS server cert.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS.
    pub tls_client_cert: Option<PathBuf>,
    /// Private key (PEM) for the client certificate.
    pub tls_client_key: Option<PathBuf>,
    /// Fallback bearer token for clients that cannot supply one themselves.
    /// Used only when the client presented no credential; a client-presented
    /// credential is always relayed in preference to this.
    pub auth_token: Option<String>,
    /// Minimum number of instances in a series to trigger parallel WADO-RS retrieval.
    /// When absent (default), the single-request series-level GET is always used.
    #[serde(default)]
    pub parallel_retrieve_threshold: Option<usize>,
    /// Maximum concurrent WADO-RS instance-level connections when parallel retrieval
    /// is active. Ignored when `parallel_retrieve_threshold` is absent.
    #[serde(default = "default_max_parallel_connections")]
    pub max_parallel_connections: usize,
    /// How long a retrieve may wait for a slot in the WADO-RS connection pool
    /// before failing. Without a bound, a caller queued behind long transfers
    /// waits indefinitely with no way to signal back-pressure. `0` waits
    /// forever (the pre-timeout behaviour). Default: 300.
    #[serde(default = "default_acquire_timeout_secs")]
    pub acquire_timeout_secs: u64,
    /// Services the gateway does not use toward this server. An operation that
    /// needs one fails instead; where QIDO-RS only speeds something up (the
    /// parallel retrieve, the SOP classes proposed for a C-GET) it is done
    /// without it. SEND-RS is not a backend service.
    #[serde(default)]
    pub disabled_services: Vec<DicomWebService>,
    /// `"binary"` (the default) or `"json"`: see [`BackendEncoding`].
    #[serde(default)]
    pub encoding: BackendEncoding,
    /// `retrieve_cache*`: see [`RetrieveCacheConfig`]. Used only behind the
    /// DICOMweb frontend offering JSON, with `encoding = "binary"`.
    #[serde(flatten)]
    pub cache: RetrieveCacheConfig,
}

fn default_max_parallel_connections() -> usize {
    20
}

impl DicomWebConfig {
    pub fn service_enabled(&self, service: DicomWebService) -> bool {
        !self.disabled_services.contains(&service)
    }

    /// Ceiling on the wait for a pool slot, or `None` to wait indefinitely.
    pub fn acquire_timeout(&self) -> Option<std::time::Duration> {
        (self.acquire_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.acquire_timeout_secs))
    }

    pub fn use_tls_enabled(&self) -> bool {
        self.use_tls.unwrap_or_else(|| {
            self.base_url
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("https://")
                || self.tls_server_name.is_some()
                || self.tls_ca_cert.is_some()
                || self.tls_client_cert.is_some()
                || self.tls_client_key.is_some()
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArchiveConfig {
    pub dir: PathBuf,
    #[serde(default = "default_true")]
    pub accept_any_aet: bool,
    #[serde(default)]
    pub allowed_callers: Vec<AllowedCaller>,
    /// Enable the non-standard DICOMWeb DELETE extension (study / series /
    /// instance removal). Only honoured by the local archive backend.
    #[serde(default = "default_true")]
    pub allow_delete: bool,
    /// Allow correcting, merging and moving patients on the admin UI's
    /// Patients page (plan 32). Off, the page only lists them.
    #[serde(default)]
    pub allow_patient_edit: bool,
    /// Enable the non-standard `{mount}/changes` feed — a monotonic change log
    /// a client polls with a cursor instead of re-running QIDO. Only honoured
    /// by the local archive backend.
    #[serde(default = "default_true")]
    pub changes: bool,
    /// How many change-log entries to keep. Older entries are pruned after each
    /// recorder flush; `0` is unbounded. Retention is by count, not age, so the
    /// disk cost is bounded by a number an operator can reason about.
    #[serde(default = "default_changes_retain")]
    pub changes_retain: u64,
    /// Serve the archive browser: a read-only page that searches the archive
    /// over QIDO-RS, on a listener of its own. Off by default.
    ///
    /// No login and no TLS yet — it is a test feature. Anyone who can reach
    /// `browser_bind_addr` can read every patient's studies, which is why the
    /// address is loopback unless changed.
    #[serde(default)]
    pub browser: bool,
    #[serde(default = "default_browser_bind_addr")]
    pub browser_bind_addr: String,
}

impl ArchiveConfig {
    /// The archive browser's parsed listen address, or the parse error.
    pub fn browser_socket_addr(&self) -> Result<std::net::SocketAddr> {
        self.browser_bind_addr
            .trim()
            .parse()
            .map_err(|e| anyhow!("Invalid [archive] browser_bind_addr {:?}: {e}", self.browser_bind_addr))
    }
}

fn default_changes_retain() -> u64 {
    100_000
}

pub fn default_browser_bind_addr() -> String { "127.0.0.1:8090".to_string() }

#[derive(Debug, Clone, Deserialize)]
pub struct AllowedCaller {
    pub ip: Option<String>,
    pub aet: Option<String>,
}

/// Retrieval method used by the DIMSE SCU backend.
#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetrieveMethod {
    #[default]
    CGet,
    CMove,
}

/// Configuration for the DIMSE SCU (outbound connections to a PACS).
/// Used both as the backend when frontend.mode = "dicom_web",
/// and as the backend when backend.mode = "dimse".
#[derive(Debug, Clone, Deserialize)]
pub struct DimseClientConfig {
    pub host: String,
    pub port: u16,
    pub calling_ae_title: String,
    pub called_ae_title: String,
    #[serde(default = "default_max_associations")]
    pub max_connections: usize,
    /// How long an operation may wait for a slot in the outbound association
    /// pool before failing. A permit is held for a whole C-GET/C-MOVE transfer,
    /// so without a bound a queued caller can wait for minutes with no way to
    /// signal back-pressure. `0` waits forever (the pre-timeout behaviour).
    /// Default: 300.
    #[serde(default = "default_acquire_timeout_secs")]
    pub acquire_timeout_secs: u64,
    /// Smallest number of instances in a retrieve scope worth splitting over
    /// several C-GET associations.
    ///
    /// `dicom-ul` negotiates no Asynchronous Operations Window, so one C-GET
    /// association costs a network round trip per instance; several in parallel
    /// are the achievable form of the same win. Reaching the split costs one
    /// C-FIND for the scope's inventory, which is why small retrieves stay on
    /// one association. `0` keeps one association whatever the size — for a
    /// PACS that tolerates only one.
    #[serde(default = "default_parallel_retrieve_threshold")]
    pub parallel_retrieve_threshold: usize,
    /// C-GET associations one split retrieve may use at once. Ignored when
    /// `parallel_retrieve_threshold` is `0`; clamped to at least 1.
    #[serde(default = "default_retrieve_associations")]
    pub retrieve_associations: usize,
    /// Seconds a C-FIND or C-ECHO association stays open after its operation,
    /// for the next one with the same credential to reuse instead of
    /// negotiating a new one. At most two are kept per credential, none is
    /// reused once a minute old, and they count against `max_connections`:
    /// an operation that finds no association free closes an idle one. Kept
    /// below the idle timeouts PACSes commonly use. `0` closes every
    /// association after its operation. Default: 20.
    #[serde(default = "default_idle_association_secs")]
    pub idle_association_secs: u64,
    /// Largest PDU the gateway accepts on an association it opens, in bytes.
    ///
    /// On a C-GET this is what bounds the C-STORE PDUs the PACS sends back, so
    /// a small value costs a round trip per fragment of every instance. The
    /// default matches `frontend.scp.max_pdu_length`, which is what the
    /// gateway advertises as an SCP. Capped by dicom-ul at 4 MiB.
    #[serde(default = "default_max_pdu")]
    pub max_pdu_length: u32,
    /// Explicitly enable TLS for the outbound DIMSE backend connection.
    ///
    /// If omitted, TLS is inferred from TLS-related fields.
    pub use_tls: Option<bool>,
    /// Server name (SNI) for DICOM-TLS. Presence enables TLS on this connection.
    /// Usually the same as `host` unless a DNS name differs from the IP/hostname used to connect.
    pub tls_server_name: Option<String>,
    /// Custom CA certificate (PEM) used to verify the PACS certificate.
    /// When absent, the OS trust store is used.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS. Requires `tls_client_key`.
    pub tls_client_cert: Option<PathBuf>,
    /// Private key (PEM) for the client certificate.
    pub tls_client_key: Option<PathBuf>,
    /// Fallback JWT for clients that cannot supply one themselves, sent as a
    /// User Identity sub-item. Used only when the client presented no
    /// credential; a client-presented credential is always relayed instead.
    pub auth_token: Option<String>,
    /// Whether to use C-GET (default) or C-MOVE for retrieval.
    #[serde(default)]
    pub retrieve_method: RetrieveMethod,
    /// AE title under which the local C-MOVE listener identifies itself.
    /// Required when `retrieve_method = "c_move"`.
    /// May use the `RET<port>` convention (e.g. `RET11113`) to encode the listen
    /// port directly in the AET — in that case `move_port` may be omitted.
    pub move_aet: Option<String>,
    /// TCP port on which the local C-MOVE listener binds (`0.0.0.0:<port>`).
    /// Optional when `move_aet` encodes the port via the `RET<port>` convention.
    pub move_port: Option<u16>,
    /// Private (vendor) storage SOP Class UIDs to propose on outbound
    /// associations to the PACS, on top of the built-in set.
    #[serde(default)]
    pub extra_sop_classes: Vec<String>,
    /// Services the gateway does not use toward the PACS. An operation that
    /// needs one fails instead, except a retrieve: with `retrieve_method`
    /// disabled it uses the other of C-GET and C-MOVE.
    #[serde(default)]
    pub disabled_services: Vec<DimseService>,
    /// `retrieve_cache*`: see [`RetrieveCacheConfig`].
    #[serde(flatten)]
    pub cache: RetrieveCacheConfig,
}

/// The WADO-RS retrieve cache of a backend that has no `/metadata` of its own
/// (`retrieve_cache*`, flattened into `[dimse_client]` and `[dicomweb]`).
#[derive(Debug, Clone, Deserialize)]
pub struct RetrieveCacheConfig {
    /// Keep what WADO-RS `/metadata` retrieved, so the bulk data and frame
    /// requests a viewer sends next are served without a second retrieve. The
    /// cache lives in `{instance_dir}/retrieve-cache/`, is wiped at every
    /// start and stop, and serves an entry only to the token that filled it.
    /// Without it `/metadata`, bulk data and frames are not offered through a
    /// DIMSE backend, nor through a DICOMweb backend with `encoding =
    /// "binary"`. Default: true.
    #[serde(default = "default_true")]
    pub retrieve_cache: bool,
    /// Largest total size of the cached files; the least recently used are
    /// evicted beyond it. Default: 4 GiB.
    #[serde(default = "default_retrieve_cache_max_bytes")]
    pub retrieve_cache_max_bytes: u64,
    /// Seconds after its last use a cached instance expires. Default: 600.
    #[serde(default = "default_retrieve_cache_idle_secs")]
    pub retrieve_cache_idle_secs: u64,
    /// Seconds after its retrieve a cached instance expires whatever its use,
    /// bounding how stale it can be relative to the server. Default: 3600.
    #[serde(default = "default_retrieve_cache_max_age_secs")]
    pub retrieve_cache_max_age_secs: u64,
}

impl Default for RetrieveCacheConfig {
    fn default() -> Self {
        Self {
            retrieve_cache: true,
            retrieve_cache_max_bytes: default_retrieve_cache_max_bytes(),
            retrieve_cache_idle_secs: default_retrieve_cache_idle_secs(),
            retrieve_cache_max_age_secs: default_retrieve_cache_max_age_secs(),
        }
    }
}

impl RetrieveCacheConfig {
    /// No cache, for tests that build a backend config by hand.
    pub fn off() -> Self {
        Self { retrieve_cache: false, ..Self::default() }
    }
}

impl DimseClientConfig {
    pub fn service_enabled(&self, service: DimseService) -> bool {
        !self.disabled_services.contains(&service)
    }

    /// How a retrieve reaches the PACS: `retrieve_method` while it is enabled,
    /// otherwise the other one, or `None` with both disabled.
    pub fn effective_retrieve_method(&self) -> Option<RetrieveMethod> {
        let service = |m: &RetrieveMethod| match m {
            RetrieveMethod::CGet => DimseService::CGet,
            RetrieveMethod::CMove => DimseService::CMove,
        };
        let other = match self.retrieve_method {
            RetrieveMethod::CGet => RetrieveMethod::CMove,
            RetrieveMethod::CMove => RetrieveMethod::CGet,
        };
        [self.retrieve_method.clone(), other]
            .into_iter()
            .find(|m| self.service_enabled(service(m)))
    }

    /// How a retrieve of `instances` instances is split: the number of C-GET
    /// associations to use, 1 when it is not worth splitting.
    pub fn retrieve_associations_for(&self, instances: usize) -> usize {
        if self.parallel_retrieve_threshold == 0 || instances < self.parallel_retrieve_threshold {
            1
        } else {
            self.retrieve_associations.max(1)
        }
    }

    /// Whether a retrieve takes an inventory C-FIND up front to look for a
    /// split worth making.
    pub fn splits_retrieves(&self) -> bool {
        self.parallel_retrieve_threshold > 0 && self.service_enabled(DimseService::CFind)
    }
    /// Port the local C-MOVE listener binds: `move_port`, or the one a
    /// `RET<port>` AE title encodes. `None` when neither says, which is what
    /// stops the backend being built.
    pub fn move_listener_port(&self) -> Option<u16> {
        self.move_port
            .or_else(|| self.move_aet.as_deref().and_then(aet_implied_port))
    }

    /// Ceiling on the wait for a pool slot, or `None` to wait indefinitely.
    pub fn acquire_timeout(&self) -> Option<std::time::Duration> {
        (self.acquire_timeout_secs > 0)
            .then(|| std::time::Duration::from_secs(self.acquire_timeout_secs))
    }

    pub fn use_tls_enabled(&self) -> bool {
        self.use_tls.unwrap_or_else(|| {
            self.tls_server_name.is_some()
                || self.tls_ca_cert.is_some()
                || self.tls_client_cert.is_some()
                || self.tls_client_key.is_some()
        })
    }
}

/// If an AE title follows the `RET<number>` convention (e.g. `RET1234`),
/// return the embedded number as the implied C-MOVE listener port.
pub fn aet_implied_port(aet: &str) -> Option<u16> {
    aet.trim().strip_prefix("RET")?.parse().ok()
}

/// Rendering pixel data to JPEG/PNG for viewing: the archive browser's
/// `/rendered` today, the DICOMweb frontend's later.
///
/// Its own section rather than part of a listener's: the switch and the limit
/// belong to the renderer, wherever it is served.
#[derive(Debug, Clone, Deserialize)]
pub struct RenderConfig {
    /// Off: nothing is decoded, and the rendered resources answer 404.
    /// Decoding is the most CPU- and memory-hungry request the gateway
    /// answers, which an exposed instance may not want to offer.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Largest decoded frame rendered, in bytes; a bigger one is refused
    /// before anything is read or decoded.
    #[serde(default = "default_render_max_decoded_bytes")]
    pub max_decoded_bytes: u64,
}

impl Default for RenderConfig {
    fn default() -> Self {
        Self { enabled: true, max_decoded_bytes: default_render_max_decoded_bytes() }
    }
}

fn default_render_max_decoded_bytes() -> u64 { 256 << 20 }
fn default_retrieve_cache_max_bytes() -> u64 { 4 << 30 }
fn default_retrieve_cache_idle_secs() -> u64 { 600 }
fn default_retrieve_cache_max_age_secs() -> u64 { 3600 }
fn default_parallel_retrieve_threshold() -> usize { 50 }
fn default_retrieve_associations() -> usize { 4 }
fn default_idle_association_secs() -> u64 { 20 }
