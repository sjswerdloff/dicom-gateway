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
//! `[otel]`: metrics, trace and log export to an OpenTelemetry collector.

use super::default_true;
use serde::Deserialize;
use std::path::PathBuf;

/// Metrics, trace and log export over OTLP/HTTP. Not checked by [`validate()`](super::validate()): a mistake here
/// costs the export, never the gateway's service.
#[derive(Clone, Deserialize)]
pub struct OtelConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Base address of the collector, e.g. `http://collector:4318`;
    /// `/v1/metrics`, `/v1/traces` and `/v1/logs` are appended.
    #[serde(default)]
    pub endpoint: String,
    /// Sent with every export, typically a token.
    #[serde(default)]
    pub headers: std::collections::BTreeMap<String, String>,
    /// CA (or the collector's own certificate) to trust; without it the OS
    /// store.
    pub tls_ca_cert: Option<PathBuf>,
    #[serde(default = "default_otel_interval_secs")]
    pub interval_secs: u64,
    /// Label DIMSE operations with the calling AE title. Every peer adds time
    /// series of its own.
    #[serde(default)]
    pub peer_label: bool,
    /// Also send a trace of each sampled operation and background task.
    #[serde(default)]
    pub traces: bool,
    /// Share of the operations traced, 0 to 1. Decided when one starts.
    #[serde(default = "default_otel_sample_ratio")]
    pub sample_ratio: f64,
    /// Continue the trace an HTTP client names in `traceparent`, and name ours
    /// to the DICOMweb backend. A client can then have its requests traced
    /// whatever `sample_ratio` says.
    #[serde(default)]
    pub propagate: bool,
    /// Also send the log. Its lines name peers, AE titles, UIDs and files.
    #[serde(default)]
    pub logs: bool,
    /// What of the log is sent, in the syntax of `[log] level` and
    /// independent of it.
    #[serde(default = "default_otel_log_level")]
    pub log_level: String,
}

/// Without the headers' values, which are secrets.
impl std::fmt::Debug for OtelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtelConfig")
            .field("enabled", &self.enabled)
            .field("endpoint", &self.endpoint)
            .field("headers", &self.headers.keys())
            .field("tls_ca_cert", &self.tls_ca_cert)
            .field("interval_secs", &self.interval_secs)
            .field("peer_label", &self.peer_label)
            .field("traces", &self.traces)
            .field("sample_ratio", &self.sample_ratio)
            .field("propagate", &self.propagate)
            .field("logs", &self.logs)
            .field("log_level", &self.log_level)
            .finish()
    }
}

fn default_otel_interval_secs() -> u64 { 60 }
fn default_otel_sample_ratio() -> f64 { 0.1 }
fn default_otel_log_level() -> String { "warn".into() }
