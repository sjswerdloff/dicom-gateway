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
//! Typed configuration of one gateway instance: `config.toml`, one file per section, and
//! [`validate()`].
//!
//! Compiled into both the library and the gateway binary, so this module and its submodules
//! may only use modules that exist in both.

use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::path::Path;

mod admin;
mod audit;
mod auth;
mod backend;
mod fhir;
mod frontend;
mod listeners;
mod log;
mod otel;
mod paths;
mod services;
mod validate;
#[cfg(test)]
mod tests;

pub use admin::*;
pub use audit::*;
pub use auth::*;
pub use backend::*;
pub use fhir::*;
pub use frontend::*;
pub use listeners::*;
pub use log::*;
pub use otel::*;
pub use paths::*;
pub use services::*;
pub use validate::*;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    /// A human name for this instance, shown on its web pages next to the
    /// configuration file name. Top-level, so it has to precede every table.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub frontend: FrontendConfig,
    #[serde(default)]
    pub backend: BackendConfig,
    /// DICOMWeb client backend (QIDO/WADO/STOW).
    pub dicomweb: Option<DicomWebConfig>,
    /// Local archive backend.
    pub archive: Option<ArchiveConfig>,
    /// DIMSE SCU backend / DICOMWeb-frontend outbound DIMSE config.
    pub dimse_client: Option<DimseClientConfig>,
    /// Named C-MOVE destinations.  Each entry maps an AE title to the
    /// host/port the gateway connects to when forwarding C-MOVE sub-operations.
    #[serde(default)]
    pub move_destinations: Vec<MoveDestinationConfig>,
    #[serde(default)]
    pub log: LogConfig,
    #[serde(default)]
    pub observe: ObserveConfig,
    /// Browser administration and observation UI.
    #[serde(default)]
    pub admin: AdminConfig,
    /// What the admin UI's Performance tab records.
    #[serde(default)]
    pub performance: PerformanceConfig,
    /// Decoding pixel data into viewable images (plan 36).
    #[serde(default)]
    pub render: RenderConfig,
    pub auth: Option<AuthConfig>,
    /// The gateway's own certificate authority, which issues client
    /// certificates on the admin UI's Clients page.
    #[serde(default)]
    pub pki: PkiConfig,
    /// FHIR R4 integration — local server or push to external server.
    /// Only active when `backend.mode = "archive"`.
    pub fhir: Option<FhirConfig>,
    /// IHE ATNA audit trail.
    #[serde(default)]
    pub atna: AtnaConfig,
    /// Metrics export to an OpenTelemetry collector (plan 50).
    pub otel: Option<OtelConfig>,
}

impl Config {
    /// The `[atna.repository]` section when it is switched on.
    pub fn audit_repository(&self) -> Option<&AuditRepositoryConfig> {
        self.atna.repository.as_ref().filter(|r| r.enabled)
    }

    /// The `[atna.audit]` section when it is switched on.
    pub fn audit_sender(&self) -> Option<&AuditSenderConfig> {
        self.atna.audit.as_ref().filter(|a| a.enabled)
    }

    /// The `[otel]` section when it is switched on.
    pub fn telemetry(&self) -> Option<&OtelConfig> {
        self.otel.as_ref().filter(|o| o.enabled)
    }

    /// The `[archive]` section when the archive browser is to be served: it is
    /// switched on and there is a local archive for it to browse.
    pub fn archive_browser(&self) -> Option<&ArchiveConfig> {
        if self.backend.mode != BackendMode::Archive {
            return None;
        }
        self.archive.as_ref().filter(|a| a.browser)
    }
}

impl Config {
    /// The configured `name`, trimmed; `None` when absent or blank.
    pub fn display_name(&self) -> Option<String> {
        self.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(str::to_string)
    }
}

pub fn load(path: &Path) -> Result<Config> {
    let config = parse_file(path)?;
    validate(&config)?;
    Ok(config)
}

/// Read and parse `path` without asking whether the result is startable.
///
/// Split out of [`load`] for the two callers that must not be stopped by a
/// refusal: the gateway, which brings logging up first so [`validate()`]'s
/// complaint reaches the log file rather than a stderr nobody reads, and the
/// editors, which have to open exactly the unstartable file an operator came
/// to repair.
pub fn parse_file(path: &Path) -> Result<Config> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow!("Cannot read config file {}: {}", path.display(), e))?;
    let mut config: Config = toml::from_str(&text)
        .map_err(|e| anyhow!("Cannot parse config file {}: {}", path.display(), e))?;
    resolve_paths(&mut config, path);
    Ok(config)
}

// Defaults used by more than one section.

fn default_max_pdu() -> u32 { 262_144 }
fn default_max_associations() -> usize { 10 }
fn default_acquire_timeout_secs() -> u64 { 300 }
fn default_true() -> bool { true }
