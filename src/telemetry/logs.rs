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
//! Log export (plan 50, part D): the gateway's log lines as OTLP log records.
//!
//! Unlike the labels of metrics and traces, a log line is not chosen field by
//! field: it names peers, AE titles, UIDs and files as the log file does.

use std::{path::Path, time::Duration};

use anyhow::{Context, Result};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, Protocol, RetryPolicy, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    error::OTelSdkResult,
    logs::{LogBatch, SdkLoggerProvider},
    Resource,
};
use tracing::warn;
use tracing_subscriber::{
    filter::{filter_fn, FilterExt},
    registry::LookupSpan,
    EnvFilter, Layer,
};

use super::{checked_headers, http_client, resource, signal_url, within, Quiet, EXPORT_TIMEOUT};
use crate::config::{Config, OtelConfig};

/// Crates that log while an export is sent. Exporting their lines would
/// produce the next ones, without end.
const SENDING: [&str; 9] = [
    "opentelemetry", "reqwest", "hyper", "h2", "rustls", "tower", "tokio", "mio", "want",
];

/// The log export. Created before logging is, which it becomes a part of.
pub(crate) struct LogExport {
    pub(super) provider: SdkLoggerProvider,
    pub(super) level: String,
}

/// The log export, or `None` when it is off. Nothing can be logged yet: pass
/// the result to [`start`](super::start), which reports a failure.
///
/// Call it outside any Tokio runtime, as `start`.
pub(crate) fn log_export(config: &Config, config_path: &Path) -> Result<Option<LogExport>> {
    let Some(otel) = config.telemetry().filter(|otel| otel.logs) else { return Ok(None) };
    // So that one mistake does not leave half of the section in use.
    super::check(otel)?;
    let provider = SdkLoggerProvider::builder()
        .with_resource(resource(config, config_path))
        .with_batch_exporter(exporter(otel)?)
        .build();
    Ok(Some(LogExport { provider, level: otel.log_level.clone() }))
}

fn exporter(otel: &OtelConfig) -> Result<Quiet<LogExporter>> {
    let exporter = LogExporter::builder()
        .with_http()
        .with_endpoint(signal_url(&otel.endpoint, "logs")?)
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(EXPORT_TIMEOUT)
        .with_headers(checked_headers(otel)?)
        .with_http_client(http_client(otel)?)
        // Retrying would hold up the thread that empties the queue.
        .with_retry_policy(RetryPolicy::disabled())
        .build()?;
    Ok(Quiet::new(exporter, "log lines"))
}

pub(super) fn level_filter(level: &str) -> Result<EnvFilter> {
    EnvFilter::try_new(level).with_context(|| format!("log_level {level:?}"))
}

/// Is `target` in one of the crates in [`SENDING`], or one named after it
/// (`hyper_util`)?
fn is_sending(target: &str) -> bool {
    let name = target.split("::").next().unwrap_or(target);
    SENDING.iter().any(|sending| {
        name.strip_prefix(sending).is_some_and(|rest| rest.is_empty() || rest.starts_with(['_', '-']))
    })
}

impl LogExport {
    /// The part of the logging set-up that hands lines to the export.
    pub(crate) fn layer<S>(&self) -> Result<Box<dyn Layer<S> + Send + Sync>>
    where
        S: tracing::Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
    {
        let filter = level_filter(&self.level)?.and(filter_fn(|line| !is_sending(line.target())));
        Ok(OpenTelemetryTracingBridge::new(&self.provider).with_filter(filter).boxed())
    }

    pub(super) fn shutdown(&self) -> OTelSdkResult {
        self.provider.shutdown()
    }

    /// Send what is left and stop, for a gateway that refuses to start.
    pub(crate) fn stop(self, limit: Duration) {
        if let Err(e) = within(limit, move || self.shutdown()) {
            warn!(error = %e, "The last log lines could not be exported");
        }
    }
}

impl<E: opentelemetry_sdk::logs::LogExporter> opentelemetry_sdk::logs::LogExporter for Quiet<E> {
    async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
        self.note(self.inner.export(batch).await)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}
