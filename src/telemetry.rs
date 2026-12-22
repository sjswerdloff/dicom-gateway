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
//! Metrics, trace and log export to an OpenTelemetry collector (plan 50).
//!
//! The measurements are the ones the Performance tab shows: [`PerfRecorder`]
//! hands each finished operation and association to [`Instruments`] as well.
//! Recording adds to counters in memory; a thread of the SDK sends them every
//! `interval_secs`, so a slow or missing collector holds up nothing.
//!
//! Labels come from closed sets only. UIDs, addresses, paths and error texts
//! never become one, and the calling AE title only with `peer_label`.
//!
//! [`PerfRecorder`]: crate::perf::PerfRecorder

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};
use axum::http::{HeaderName, HeaderValue};
use opentelemetry::{
    metrics::{Counter, Histogram, Meter, MeterProvider},
    KeyValue,
};
use opentelemetry_otlp::{MetricExporter, Protocol, RetryPolicy, SpanExporter, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{
    error::{OTelSdkError, OTelSdkResult},
    metrics::{data::ResourceMetrics, exporter::PushMetricExporter, PeriodicReader, SdkMeterProvider, Temporality},
    trace::{BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracerProvider, SpanData},
    Resource,
};
use tracing::{error, info, warn};

use crate::{
    config::{instance_name, Config, OtelConfig},
    tui::GatewayState,
};

mod logs;
mod traces;

pub(crate) use logs::{log_export, LogExport};
pub use traces::{ChildSpan, FinishedAssociation, FinishedRequest, OpTrace, Traces};

/// How long shutdown waits for the last export. A collector that is away must
/// not hold up every restart after a configuration change.
pub(crate) const STOP_LIMIT: Duration = Duration::from_secs(3);
/// How long one export may take.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(10);
/// Seconds; the SDK's own boundaries are meant for milliseconds.
const DURATIONS: [f64; 14] =
    [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0];

/// Finished spans held for the next export. A large C-MOVE through a DICOMweb
/// backend ends thousands within seconds; the SDK's 2048 would lose some.
const MAX_QUEUED_SPANS: usize = 8192;

/// The running export.
pub(crate) struct Telemetry {
    metrics: SdkMeterProvider,
    traces: Option<SdkTracerProvider>,
    logs: Option<LogExport>,
}

/// Start exporting, or `None` when `[otel]` is off or cannot be used; the
/// latter is logged, and the gateway runs on without export.
///
/// `logs` is what [`log_export`] returned before logging was set up.
///
/// Call it outside any Tokio runtime: the exporter's HTTP client is a
/// blocking one.
pub(crate) fn start(
    config: &Config,
    config_path: &Path,
    gateway: &Arc<GatewayState>,
    logs: Result<Option<LogExport>>,
) -> Option<Telemetry> {
    let otel = config.telemetry()?;
    match logs.and_then(|logs| build(config, otel, config_path, logs)) {
        Ok(telemetry) => {
            let meter = telemetry.metrics.meter("dicom-gateway");
            observe(&meter, config, gateway);
            let traces = telemetry.traces.as_ref().map(|t| Traces::new(t, otel.propagate));
            gateway.perf.export_to(Instruments::new(&meter, otel.peer_label, traces));
            info!(endpoint = %otel.endpoint, interval_secs = otel.interval_secs, traces = otel.traces,
                  logs = otel.logs,
                  "Exporting over OTLP");
            Some(telemetry)
        }
        Err(e) => {
            error!(error = %format!("{e:#}"), "[otel] is not usable; running without it");
            None
        }
    }
}

impl Telemetry {
    /// Send what is left and stop, waiting at most `limit`.
    pub(crate) fn stop(self, limit: Duration) {
        let stopped = within(limit, move || {
            let metrics = self.metrics.shutdown();
            let traces = self.traces.map_or(Ok(()), |t| t.shutdown());
            let logs = self.logs.map_or(Ok(()), |l| l.shutdown());
            metrics.and(traces).and(logs)
        });
        if let Err(e) = stopped {
            warn!(error = %e, "The last measurements could not be exported");
        }
    }
}

/// Run a shutdown on a thread of its own and wait at most `limit` for it: the
/// SDK's metrics provider ignores the timeout it is given.
fn within(limit: Duration, shutdown: impl FnOnce() -> OTelSdkResult + Send + 'static) -> OTelSdkResult {
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(shutdown());
    });
    finished.recv_timeout(limit).unwrap_or(Err(OTelSdkError::Timeout(limit)))
}

/// Refuse values the SDK would accept or replace without a word.
fn check(otel: &OtelConfig) -> Result<()> {
    if otel.interval_secs == 0 {
        bail!("interval_secs must be at least 1");
    }
    if !(0.0..=1.0).contains(&otel.sample_ratio) {
        bail!("sample_ratio must be between 0 and 1");
    }
    logs::level_filter(&otel.log_level)?;
    Ok(())
}

fn http_client(otel: &OtelConfig) -> Result<reqwest::blocking::Client> {
    crate::backend::tls::blocking_reqwest_builder(otel.tls_ca_cert.as_deref())
        .context("tls_ca_cert")?
        .timeout(EXPORT_TIMEOUT)
        // A redirect would take the configured headers along to another host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("HTTP client")
}

fn build(config: &Config, otel: &OtelConfig, config_path: &Path, logs: Option<LogExport>) -> Result<Telemetry> {
    check(otel)?;
    let client = http_client(otel)?;
    let exporter = MetricExporter::builder()
        .with_http()
        .with_endpoint(signal_url(&otel.endpoint, "metrics")?)
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(EXPORT_TIMEOUT)
        .with_headers(checked_headers(otel)?)
        .with_http_client(client.clone())
        // The values are running totals: the next interval makes up for one
        // that failed.
        .with_retry_policy(RetryPolicy::disabled())
        .build()?;
    let reader = PeriodicReader::builder(Quiet::new(exporter, "metrics"))
        .with_interval(Duration::from_secs(otel.interval_secs))
        .build();
    let resource = resource(config, config_path);
    let traces = otel.traces.then(|| span_exporter(otel, client)).transpose()?.map(|exporter| {
        let batches = BatchSpanProcessor::builder(exporter)
            .with_batch_config(BatchConfigBuilder::default().with_max_queue_size(MAX_QUEUED_SPANS).build())
            .build();
        SdkTracerProvider::builder()
            .with_resource(resource.clone())
            // A part follows its operation, and an operation the client's
            // trace it continues.
            .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(otel.sample_ratio))))
            .with_span_processor(batches)
            .build()
    });
    let metrics = SdkMeterProvider::builder().with_resource(resource).with_reader(reader).build();
    Ok(Telemetry { metrics, traces, logs })
}

fn span_exporter(otel: &OtelConfig, client: reqwest::blocking::Client) -> Result<Quiet<SpanExporter>> {
    let exporter = SpanExporter::builder()
        .with_http()
        .with_endpoint(signal_url(&otel.endpoint, "traces")?)
        .with_protocol(Protocol::HttpBinary)
        .with_timeout(EXPORT_TIMEOUT)
        .with_headers(checked_headers(otel)?)
        .with_http_client(client)
        // Retrying would hold up the thread that empties the queue.
        .with_retry_policy(RetryPolicy::disabled())
        .build()?;
    Ok(Quiet::new(exporter, "traces"))
}

/// Logs when the collector stops taking exports and when it takes them again,
/// rather than every interval: a collector away overnight would otherwise push
/// everything else out of the live log.
#[derive(Debug)]
struct Quiet<E> {
    inner: E,
    /// What is exported, for the log.
    signal: &'static str,
    failing: AtomicBool,
}

impl<E> Quiet<E> {
    fn new(inner: E, signal: &'static str) -> Self {
        Self { inner, signal, failing: AtomicBool::new(false) }
    }

    /// Say how an export went. Never an error, which the SDK would log as well.
    fn note(&self, result: OTelSdkResult) -> OTelSdkResult {
        let signal = self.signal;
        match result {
            Ok(()) => {
                if self.failing.swap(false, Ordering::Relaxed) {
                    info!("The collector takes {signal} again");
                }
            }
            Err(e) => {
                if !self.failing.swap(true, Ordering::Relaxed) {
                    warn!(error = %e, "The collector did not take the {signal}; not logged again until it does");
                }
            }
        }
        Ok(())
    }
}

impl<E: PushMetricExporter> PushMetricExporter for Quiet<E> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        self.note(self.inner.export(metrics).await)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}

impl<E: opentelemetry_sdk::trace::SpanExporter> opentelemetry_sdk::trace::SpanExporter for Quiet<E> {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        self.note(self.inner.export(batch).await)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

fn signal_url(endpoint: &str, signal: &str) -> Result<String> {
    let endpoint = endpoint.trim().trim_end_matches('/');
    if endpoint.is_empty() {
        bail!("endpoint is missing");
    }
    let url = reqwest::Url::parse(endpoint).map_err(|e| anyhow!("endpoint {endpoint:?}: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("endpoint {endpoint:?} must start with http:// or https://");
    }
    Ok(format!("{endpoint}/v1/{signal}"))
}

/// The configured headers. The SDK would leave out an unusable one without a
/// word. Never names a value, which is a secret.
fn checked_headers(otel: &OtelConfig) -> Result<HashMap<String, String>> {
    for (name, value) in &otel.headers {
        HeaderName::try_from(name).map_err(|_| anyhow!("headers: {name:?} is not a header name"))?;
        HeaderValue::try_from(value).map_err(|_| anyhow!("headers: the value of {name:?} is not a header value"))?;
    }
    Ok(otel.headers.clone().into_iter().collect())
}

/// What tells this instance apart. `OTEL_RESOURCE_ATTRIBUTES` is added too.
fn resource(config: &Config, config_path: &Path) -> Resource {
    let mut attributes = vec![
        KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
        KeyValue::new("service.instance.id", instance_name(config_path)),
        KeyValue::new("host.name", crate::audit::runtime::hostname()),
    ];
    if let Some(name) = config.display_name() {
        attributes.push(KeyValue::new("dicom_gateway.instance.name", name));
    }
    Resource::builder().with_service_name("dicom-gateway").with_attributes(attributes).build()
}

/// The values read at each export. Weak, so the export does not keep the
/// gateway's state alive.
fn observe(meter: &Meter, config: &Config, gateway: &Arc<GatewayState>) {
    let state = Arc::downgrade(gateway);
    meter
        .u64_observable_gauge("dicom_gateway.associations.active")
        .with_description("Inbound DIMSE associations open now")
        .with_unit("{association}")
        .with_callback(move |observer| {
            if let Some(gateway) = state.upgrade() {
                let open = gateway.scp_assocs.lock().unwrap_or_else(|e| e.into_inner()).len();
                observer.observe(open as u64, &[]);
            }
        })
        .build();

    let state = Arc::downgrade(gateway);
    meter
        .u64_observable_gauge("dicom_gateway.requests.active")
        .with_description("Inbound HTTP requests and backend calls under way now")
        .with_unit("{request}")
        .with_callback(move |observer| {
            let Some(gateway) = state.upgrade() else { return };
            for (kind, count) in [
                ("http", &gateway.http_active),
                ("scu", &gateway.scu_active),
                ("dicomweb_backend", &gateway.dw_backend_active),
                ("archive", &gateway.archive_active),
            ] {
                observer.observe(count.load(Ordering::Relaxed).into(), &[KeyValue::new("kind", kind)]);
            }
        })
        .build();

    // Read once: a replaced certificate restarts the gateway (plan 49).
    if let Some(not_after) = crate::cert_watch::frontend_expiry(config) {
        meter
            .i64_observable_gauge("dicom_gateway.certificate.expiry")
            .with_description("Time until the frontend certificate expires; negative once it has")
            .with_unit("s")
            .with_callback(move |observer| {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                observer.observe(not_after - now as i64, &[]);
            })
            .build();
    }

    if config.audit_repository().is_some() || config.audit_sender().is_some() {
        meter
            .u64_observable_counter("dicom_gateway.audit.dropped")
            .with_description("Audit events and messages lost because a queue was full")
            .with_unit("{event}")
            .with_callback(|observer| {
                observer.observe(crate::audit::runtime::LOST.load(Ordering::Relaxed), &[]);
            })
            .build();
    }
}

/// Work the gateway does on its own, which no client waits for.
#[derive(Clone, Copy, Debug)]
pub enum Task {
    FhirPush,
    FhirNotification,
    PipelineStore,
}

impl Task {
    fn id(self) -> &'static str {
        match self {
            Task::FhirPush => "fhir_push",
            Task::FhirNotification => "fhir_notification",
            Task::PipelineStore => "pipeline_store",
        }
    }
}

/// One finished operation, as it is exported.
pub struct Operation<'a> {
    pub operation: &'static str,
    pub backend: &'static str,
    pub outcome: &'static str,
    /// The calling AE title of a DIMSE operation.
    pub calling_aet: Option<&'a str>,
    pub total_us: u64,
    pub phases_us: [(&'static str, u64); 5],
    pub instances: u64,
    pub bytes: u64,
    pub retries: u64,
    // For the trace only.
    /// The inbound association of a DIMSE operation.
    pub association: Option<u64>,
    /// DIMSE status with an `association`, else HTTP.
    pub status: Option<u16>,
    pub first_us: Option<u64>,
    /// What the backend time went into, when the backend is the archive.
    pub archive_us: Option<[(&'static str, u64); 4]>,
}

/// The metrics fed by finished work, and the traces when they are on.
pub struct Instruments {
    pub traces: Option<Traces>,
    pub peer_label: bool,
    operation_duration: Histogram<f64>,
    phase_time: Counter<f64>,
    instances: Counter<u64>,
    io: Counter<u64>,
    association_duration: Histogram<f64>,
    request_duration: Histogram<f64>,
    retries: Counter<u64>,
    background_duration: Histogram<f64>,
    background_dropped: Counter<u64>,
}

impl Instruments {
    fn new(meter: &Meter, peer_label: bool, traces: Option<Traces>) -> Self {
        let duration = |name: &'static str, description: &'static str| {
            meter
                .f64_histogram(name)
                .with_description(description)
                .with_unit("s")
                .with_boundaries(DURATIONS.to_vec())
                .build()
        };
        let counter = |name: &'static str, description: &'static str, unit: &'static str| {
            meter.u64_counter(name).with_description(description).with_unit(unit).build()
        };
        Self {
            traces,
            peer_label,
            operation_duration: duration("dicom_gateway.operation.duration", "Operations served, first byte to last"),
            phase_time: meter
                .f64_counter("dicom_gateway.operation.phase.time")
                .with_description("Where the operations' time went")
                .with_unit("s")
                .build(),
            instances: counter("dicom_gateway.operation.instances", "Instances moved", "{instance}"),
            io: counter("dicom_gateway.operation.io", "Dataset bytes moved", "By"),
            association_duration: duration("dicom_gateway.association.duration", "DIMSE associations, request to end"),
            request_duration: duration("dicom_gateway.backend.request.duration", "Requests to the backend, sent to done"),
            retries: counter("dicom_gateway.backend.request.retries", "Backend requests sent again", "{retry}"),
            background_duration: duration("dicom_gateway.background.duration", "Work no client waits for"),
            background_dropped: counter(
                "dicom_gateway.background.dropped",
                "Events a background task fell too far behind to handle",
                "{event}",
            ),
        }
    }

    pub fn operation(&self, op: &Operation<'_>) {
        let kind = KeyValue::new("operation", op.operation);
        let served = [kind.clone(), KeyValue::new("backend", op.backend)];
        let mut finished = served.to_vec();
        finished.push(KeyValue::new("outcome", op.outcome));
        if let Some(aet) = op.calling_aet.filter(|_| self.peer_label) {
            finished.push(KeyValue::new("peer", aet.trim().to_string()));
        }
        self.operation_duration.record(seconds(op.total_us), &finished);
        for (phase, us) in op.phases_us {
            if us > 0 {
                let [operation, backend] = served.clone();
                self.phase_time.add(seconds(us), &[operation, backend, KeyValue::new("phase", phase)]);
            }
        }
        self.instances.add(op.instances, &served);
        self.io.add(op.bytes, &served);
        if op.retries > 0 {
            self.retries.add(op.retries, &[kind]);
        }
    }

    pub fn backend_request(&self, request: &'static str, outcome: &'static str, total_us: u64) {
        let labels = [KeyValue::new("request", request), KeyValue::new("outcome", outcome)];
        self.request_duration.record(seconds(total_us), &labels);
    }

    /// `purpose` is set for an association the gateway opened.
    pub fn association(&self, purpose: Option<&'static str>, outcome: &'static str, total_us: u64) {
        let direction = if purpose.is_some() { "out" } else { "in" };
        let mut labels = vec![KeyValue::new("direction", direction), KeyValue::new("outcome", outcome)];
        labels.extend(purpose.map(|p| KeyValue::new("purpose", p)));
        self.association_duration.record(seconds(total_us), &labels);
    }

    /// `about` names attributes for the trace; numbers only.
    pub fn background(&self, task: Task, took: Duration, ok: bool, about: &[(&'static str, i64)]) {
        let outcome = if ok { "success" } else { "failure" };
        let labels = [KeyValue::new("task", task.id()), KeyValue::new("outcome", outcome)];
        self.background_duration.record(took.as_secs_f64(), &labels);
        if let Some(traces) = &self.traces {
            traces.background(task, took, ok, about);
        }
    }

    pub fn background_dropped(&self, task: Task, events: u64) {
        self.background_dropped.add(events, &[KeyValue::new("task", task.id())]);
    }
}

fn seconds(us: u64) -> f64 {
    us as f64 / 1e6
}

#[cfg(test)]
pub(crate) mod tests;
