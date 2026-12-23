use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::TcpListener,
    time::Instant,
};

use opentelemetry_sdk::metrics::{
    data::{AggregatedMetrics, MetricData, ResourceMetrics},
    InMemoryMetricExporter,
};
use opentelemetry::trace::{SpanId, Status};
use opentelemetry_sdk::trace::InMemorySpanExporter;

use super::*;
use crate::perf::{AssocMeter, AssocOutcome, AssocPurpose, BackendRequest, OpDone, OpKind, OpMeter, Outcome, RequestKind};

fn config(otel: &str) -> Config {
    toml::from_str(&format!("[otel]\n{otel}")).unwrap()
}

/// Each metric's series as sorted `key=value` labels with the number of
/// measurements (histogram) or the total (counter, gauge).
fn series(exported: &[ResourceMetrics]) -> BTreeMap<String, BTreeMap<String, f64>> {
    fn labels<'a>(attributes: impl Iterator<Item = &'a KeyValue>) -> String {
        let mut all: Vec<_> = attributes.map(|kv| format!("{}={}", kv.key, kv.value)).collect();
        all.sort();
        all.join(",")
    }
    let mut out: BTreeMap<String, BTreeMap<String, f64>> = BTreeMap::new();
    for metric in exported.iter().flat_map(|r| r.scope_metrics()).flat_map(|s| s.metrics()) {
        let found = out.entry(metric.name().to_string()).or_default();
        macro_rules! points {
            ($data:expr) => {
                match $data {
                    MetricData::Histogram(h) => {
                        found.extend(h.data_points().map(|p| (labels(p.attributes()), p.count() as f64)))
                    }
                    MetricData::Sum(s) => {
                        found.extend(s.data_points().map(|p| (labels(p.attributes()), p.value() as f64)))
                    }
                    MetricData::Gauge(g) => {
                        found.extend(g.data_points().map(|p| (labels(p.attributes()), p.value() as f64)))
                    }
                    _ => {}
                }
            };
        }
        match metric.data() {
            AggregatedMetrics::F64(d) => points!(d),
            AggregatedMetrics::U64(d) => points!(d),
            AggregatedMetrics::I64(d) => points!(d),
        }
    }
    out
}

/// What the gateway exports after `work`.
fn exported(peer_label: bool, work: impl FnOnce(&Arc<GatewayState>)) -> BTreeMap<String, BTreeMap<String, f64>> {
    let memory = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder().with_periodic_exporter(memory.clone()).build();
    let meter = provider.meter("test");
    let gateway = crate::pipeline::test_support::gateway();
    observe(&meter, &config(""), &gateway);
    gateway.perf.export_to(Instruments::new(&meter, peer_label, None));
    work(&gateway);
    provider.force_flush().unwrap();
    series(&memory.get_finished_metrics().unwrap())
}

fn some_work(gateway: &Arc<GatewayState>) {
    let mut assoc = AssocMeter::start(Arc::clone(&gateway.perf), 7, "10.1.2.3:4242".into(), "dicomweb");
    assoc.established("SCANNER");
    let find = OpMeter::start();
    find.scope(Some("1.2.840.99"), None, None);
    assoc.record(&find, OpKind::CFind, 0x0000);
    assoc.set_outcome(AssocOutcome::Released);
    drop(assoc);

    let wado = OpMeter::start();
    wado.instance("1.2.840.10008.5.1.4.1.1.2", "1.2.840.99.1");
    wado.bytes(1000);
    gateway.perf.record_op(&wado, OpDone {
        kind: OpKind::WadoSeries,
        outcome: Outcome::Failure,
        status: Some(502),
        via: "dimse",
        peer: "10.1.2.3".into(),
        assoc_id: None,
    });
    drop(AssocMeter::outbound(Arc::clone(&gateway.perf), 8, "pacs:104".into(), "PACS", AssocPurpose::Destination));
    gateway.http_active.store(3, Ordering::Relaxed);

    let telemetry = gateway.perf.telemetry().unwrap();
    telemetry.background(Task::FhirPush, Duration::from_millis(20), false, &[]);
    telemetry.background_dropped(Task::FhirPush, 5);
}

#[test]
fn finished_work_is_exported() {
    let got = exported(false, some_work);
    let ops = &got["dicom_gateway.operation.duration"];
    assert_eq!(ops["backend=dicomweb,operation=c_find,outcome=success"], 1.0);
    assert_eq!(ops["backend=dimse,operation=wado_series,outcome=failure"], 1.0);
    assert_eq!(got["dicom_gateway.operation.instances"]["backend=dimse,operation=wado_series"], 1.0);
    assert_eq!(got["dicom_gateway.operation.io"]["backend=dimse,operation=wado_series"], 1000.0);
    let assocs = &got["dicom_gateway.association.duration"];
    assert_eq!(assocs["direction=in,outcome=released"], 1.0);
    assert_eq!(assocs["direction=out,outcome=negotiation_failed,purpose=destination"], 1.0);
    assert_eq!(got["dicom_gateway.requests.active"]["kind=http"], 3.0);
    assert_eq!(got["dicom_gateway.background.duration"]["outcome=failure,task=fhir_push"], 1.0);
    assert_eq!(got["dicom_gateway.background.dropped"]["task=fhir_push"], 5.0);
}

#[test]
fn no_label_names_a_peer_or_an_object() {
    let all = format!("{:?}", exported(false, some_work));
    for private in ["SCANNER", "PACS", "10.1.2.3", "1.2.840", "pacs:104"] {
        assert!(!all.contains(private), "{private} exported: {all}");
    }
}

#[test]
fn the_calling_ae_title_is_a_label_on_request_only_for_dimse() {
    let got = exported(true, some_work);
    let ops = &got["dicom_gateway.operation.duration"];
    assert_eq!(ops["backend=dicomweb,operation=c_find,outcome=success,peer=SCANNER"], 1.0);
    assert_eq!(ops["backend=dimse,operation=wado_series,outcome=failure"], 1.0);
}

/// A collector answering one request with 200; what it received.
fn collector() -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let received = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut seen = Vec::new();
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = stream.read(&mut buf) {
            seen.extend_from_slice(&buf[..n]);
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").unwrap();
        String::from_utf8_lossy(&seen).into_owned()
    });
    (address, received)
}

#[test]
fn stopping_sends_what_the_first_interval_had_not() {
    let (address, received) = collector();
    let config = config(&format!(
        "endpoint = \"{address}/\"\ninterval_secs = 3600\nheaders = {{ X-Token = \"abc\" }}"
    ));
    let gateway = crate::pipeline::test_support::gateway();
    let telemetry = start(&config, Path::new("/srv/ward7.toml"), &gateway, Ok(None)).expect("started");
    some_work(&gateway);
    telemetry.stop(Duration::from_secs(10));
    let request = received.join().unwrap();
    assert!(request.starts_with("POST /v1/metrics HTTP/1.1"), "{request}");
    assert!(request.to_lowercase().contains("x-token: abc"));
    for expected in ["dicom_gateway.operation.duration", "ward7", "service.version", "c_find"] {
        assert!(request.contains(expected), "{expected} is missing");
    }
}

#[test]
fn a_silent_collector_does_not_hold_up_the_stop() {
    // Connections are accepted by the kernel and never answered.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let config = config(&format!("endpoint = \"http://{}\"", listener.local_addr().unwrap()));
    let gateway = crate::pipeline::test_support::gateway();
    let telemetry = start(&config, Path::new("gw.toml"), &gateway, Ok(None)).expect("started");
    some_work(&gateway);
    let stopping = Instant::now();
    telemetry.stop(Duration::from_millis(300));
    assert!(stopping.elapsed() < Duration::from_secs(2), "took {:?}", stopping.elapsed());
}

#[test]
fn an_unreachable_collector_does_not_keep_the_gateway_from_starting() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let config = config(&format!("endpoint = \"http://127.0.0.1:{port}\""));
    let gateway = crate::pipeline::test_support::gateway();
    let telemetry = start(&config, Path::new("gw.toml"), &gateway, Ok(None)).expect("started");
    telemetry.stop(STOP_LIMIT);
}

#[test]
fn an_outage_is_logged_once_with_its_end() {
    struct Away(Arc<AtomicBool>);
    impl PushMetricExporter for Away {
        async fn export(&self, _: &ResourceMetrics) -> OTelSdkResult {
            if self.0.load(Ordering::Relaxed) {
                return Err(opentelemetry_sdk::error::OTelSdkError::InternalFailure("away".into()));
            }
            Ok(())
        }
        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }
        fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
            Ok(())
        }
        fn temporality(&self) -> Temporality {
            Temporality::Cumulative
        }
    }
    let log = tempfile::NamedTempFile::new().unwrap();
    let file = log.reopen().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || file.try_clone().unwrap())
        .finish();
    let away = Arc::new(AtomicBool::new(true));
    let quiet = Quiet::new(Away(Arc::clone(&away)), "metrics");
    let metrics = ResourceMetrics::default();
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    tracing::subscriber::with_default(subscriber, || {
        rt.block_on(async {
            for collector_away in [true, true, true, false, false] {
                away.store(collector_away, Ordering::Relaxed);
                quiet.export(&metrics).await.unwrap();
            }
        });
    });
    let log = std::fs::read_to_string(log.path()).unwrap();
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(log.contains("did not take the metrics") && log.contains("takes metrics again"), "{log}");
}

#[test]
fn an_unusable_section_runs_without_metrics() {
    for otel in [
        "",
        "endpoint = \"collector:4318\"",
        "endpoint = \"http://c:4318\"\ninterval_secs = 0",
        "endpoint = \"http://c:4318\"\nheaders = { \"bad name\" = \"x\" }",
        "endpoint = \"https://c:4318\"\ntls_ca_cert = \"/nowhere/ca.pem\"",
        "endpoint = \"http://c:4318\"\ntraces = true\nsample_ratio = 10",
        "endpoint = \"http://c:4318\"\ntraces = true\nsample_ratio = nan",
    ] {
        let gateway = crate::pipeline::test_support::gateway();
        assert!(start(&config(otel), Path::new("gw.toml"), &gateway, Ok(None)).is_none(), "{otel}");
        assert!(gateway.perf.telemetry().is_none());
    }
}

#[test]
fn off_or_absent_exports_nothing() {
    let gateway = crate::pipeline::test_support::gateway();
    let off = config("enabled = false\nendpoint = \"http://c:4318\"");
    assert!(start(&off, Path::new("gw.toml"), &gateway, Ok(None)).is_none());
    assert!(start(&toml::from_str("").unwrap(), Path::new("gw.toml"), &gateway, Ok(None)).is_none());
}

#[test]
fn header_values_stay_out_of_messages() {
    let cfg = config("endpoint = \"http://c\"\nheaders = { Authorization = \"geheim\\u0001\" }");
    let otel = cfg.telemetry().unwrap();
    assert!(!format!("{otel:?}").contains("geheim"));
    assert!(!format!("{:#}", checked_headers(otel).unwrap_err()).contains("geheim"));
}

// ── Traces ────────────────────────────────────────────────────────────────────

/// Trace what `gateway` does from now on, into memory.
pub(crate) fn trace_into_memory(gateway: &GatewayState, ratio: f64, propagate: bool) -> InMemorySpanExporter {
    let memory = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(memory.clone())
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio))))
        .build();
    let meter = SdkMeterProvider::builder().build().meter("test");
    gateway.perf.export_to(Instruments::new(&meter, false, Some(Traces::new(&provider, propagate))));
    memory
}

/// The value of one of the span's attributes, as text; empty without it.
pub(crate) fn attribute(span: &SpanData, name: &str) -> String {
    span.attributes.iter().find(|kv| kv.key.as_str() == name).map(|kv| kv.value.to_string()).unwrap_or_default()
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
}

/// A C-FIND from SCANNER answered with a failed and a retried backend request.
fn traced_find(gateway: &Arc<GatewayState>) {
    let mut assoc = AssocMeter::start(Arc::clone(&gateway.perf), 7, "10.1.2.3:4242".into(), "dicomweb");
    assoc.established("SCANNER");
    let find = OpMeter::start();
    gateway.perf.trace(&find, OpKind::CFind, None);
    find.scope(Some("1.2.840.99"), None, None);
    let query = [("PatientName".to_string(), "DOE".to_string())];
    block_on(find.backend(async {
        let mut failed = BackendRequest::current(RequestKind::Qido);
        failed.target("GET", "http://pacs", "http://pacs/studies/1.2.840.99", &query);
        failed.attempt(async {}).await;
        failed.responded(503);
        failed.failed("http://pacs said no to DOE");
        drop(failed);
        let mut retried = BackendRequest::current(RequestKind::Wado);
        retried.retry_pause(async {}).await;
        retried.attempt(async {}).await;
        retried.responded(200);
        retried.received(70);
        retried.complete();
    }));
    assoc.record(&find, OpKind::CFind, 0xC001);
}

#[test]
fn an_operation_is_a_trace_with_its_backend_requests() {
    let gateway = crate::pipeline::test_support::gateway();
    let memory = trace_into_memory(&gateway, 1.0, false);
    traced_find(&gateway);
    let spans = memory.get_finished_spans().unwrap();
    let names: Vec<&str> = spans.iter().map(|s| s.name.as_ref()).collect();
    assert_eq!(names, ["qido", "wado", "c_find"]);
    let (qido, wado, find) = (&spans[0], &spans[1], &spans[2]);

    assert_eq!(find.parent_span_id, SpanId::INVALID);
    for request in [qido, wado] {
        assert_eq!(request.parent_span_id, find.span_context.span_id());
        assert_eq!(request.span_context.trace_id(), find.span_context.trace_id());
        assert!(find.start_time <= request.start_time && request.end_time <= find.end_time);
    }
    assert_eq!(attribute(find, "dicom_gateway.outcome"), "failure");
    assert_eq!(attribute(find, "dicom_gateway.dimse.status"), 0xC001.to_string());
    assert_eq!(attribute(find, "dicom_gateway.association.id"), "7");
    assert!(!attribute(find, "dicom_gateway.phase.backend").is_empty());
    assert!(matches!(find.status, Status::Error { .. }));
    assert_eq!(attribute(qido, "http.response.status_code"), "503");
    assert!(matches!(qido.status, Status::Error { .. }));
    assert_eq!(attribute(wado, "dicom_gateway.retries"), "1");
    assert_eq!(attribute(wado, "dicom_gateway.bytes_in"), "70");
    assert_eq!(wado.status, Status::Unset);

    let all = format!("{spans:?}");
    for private in ["SCANNER", "DOE", "PatientName", "pacs", "10.1.2.3", "1.2.840"] {
        assert!(!all.contains(private), "{private} exported: {all}");
    }
}

#[test]
fn without_a_sample_or_for_an_excluded_kind_nothing_is_traced() {
    let gateway = crate::pipeline::test_support::gateway();
    let memory = trace_into_memory(&gateway, 0.0, false);
    traced_find(&gateway);
    gateway.perf.telemetry().unwrap().background(Task::FhirPush, Duration::ZERO, true, &[]);
    assert!(memory.get_finished_spans().unwrap().is_empty());

    let gateway = crate::pipeline::test_support::gateway();
    let memory = trace_into_memory(&gateway, 1.0, false);
    gateway.perf.configure(&["c_find".to_string()]);
    traced_find(&gateway);
    assert!(memory.get_finished_spans().unwrap().is_empty());
}

#[test]
fn a_background_task_is_a_trace_of_its_own() {
    let gateway = crate::pipeline::test_support::gateway();
    let memory = trace_into_memory(&gateway, 1.0, false);
    let took = Duration::from_millis(1500);
    let about = [("dicom_gateway.association.id", 7)];
    gateway.perf.telemetry().unwrap().background(Task::PipelineStore, took, false, &about);
    let spans = memory.get_finished_spans().unwrap();
    assert_eq!(spans[0].name, "pipeline_store");
    assert_eq!(spans[0].end_time.duration_since(spans[0].start_time).unwrap(), took);
    assert_eq!(attribute(&spans[0], "dicom_gateway.association.id"), "7");
    assert!(matches!(spans[0].status, Status::Error { .. }));
}

const CLIENT_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The headers a DICOMweb backend gets on behalf of a client that sent
/// `traceparent` with `flags`, and what was traced.
fn relayed(ratio: f64, propagate: bool, flags: &str) -> (axum::http::HeaderMap, Vec<SpanData>) {
    let gateway = crate::pipeline::test_support::gateway();
    let memory = trace_into_memory(&gateway, ratio, propagate);
    let mut from_client = axum::http::HeaderMap::new();
    let traceparent = format!("00-{CLIENT_TRACE}-00f067aa0ba902b7-{flags}");
    from_client.insert("traceparent", traceparent.parse().unwrap());
    let at_backend = block_on(async {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(wiremock::ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let config: Config =
            toml::from_str(&format!("[dicomweb]\nbase_url = \"{}\"", server.uri())).unwrap();
        let cfg = config.dicomweb.unwrap();
        let client = crate::dicomweb::client::build_http_client(&cfg).unwrap();
        let op = OpMeter::start();
        gateway.perf.trace(&op, OpKind::QidoStudies, Some(&from_client));
        op.backend(crate::dicomweb::client::echo::echo_dicomweb(&cfg, &client, None)).await.unwrap();
        gateway.perf.record_op(&op, OpDone {
            kind: OpKind::QidoStudies,
            outcome: Outcome::Success,
            status: Some(200),
            via: "dicomweb",
            peer: "10.1.2.3".into(),
            assoc_id: None,
        });
        server.received_requests().await.unwrap().remove(0).headers
    });
    (at_backend, memory.get_finished_spans().unwrap())
}

#[test]
fn a_trace_runs_on_from_client_to_backend() {
    // The client's decision counts, not our ratio.
    let (headers, spans) = relayed(0.0, true, "01");
    let (echo, qido) = (&spans[0], &spans[1]);
    assert_eq!(qido.span_context.trace_id().to_string(), CLIENT_TRACE);
    assert_eq!(qido.parent_span_id.to_string(), "00f067aa0ba902b7");
    let expected = format!("00-{CLIENT_TRACE}-{}-01", echo.span_context.span_id());
    assert_eq!(headers["traceparent"], expected.as_str(), "the backend continues the request's span");
    assert!(!headers.contains_key("tracestate"));
}

#[test]
fn a_client_that_does_not_sample_is_followed_too() {
    let (headers, spans) = relayed(1.0, true, "00");
    assert!(spans.is_empty());
    let sent = headers["traceparent"].to_str().unwrap();
    assert!(sent.contains(CLIENT_TRACE) && sent.ends_with("-00"), "{sent}");
}

#[test]
fn without_propagate_no_trace_id_gets_in_or_out() {
    let (headers, spans) = relayed(1.0, false, "01");
    assert!(!headers.contains_key("traceparent"));
    assert_eq!(spans.len(), 2);
    assert!(spans.iter().all(|s| s.span_context.trace_id().to_string() != CLIENT_TRACE));
}

#[test]
fn traces_are_sent_next_to_the_metrics_only_when_on() {
    for traces in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let config = config(&format!("endpoint = \"http://{address}\"\ntraces = {traces}\nsample_ratio = 1"));
        let gateway = crate::pipeline::test_support::gateway();
        let telemetry = start(&config, Path::new("gw.toml"), &gateway, Ok(None)).expect("started");
        traced_find(&gateway);
        let stopped = Arc::new(AtomicBool::new(false));
        let collecting = std::thread::spawn({
            let stopped = Arc::clone(&stopped);
            move || {
                let mut seen = String::new();
                while !stopped.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
                    let mut buf = [0; 4096];
                    while let Ok(n @ 1..) = stream.read(&mut buf) {
                        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                    let answer = b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 0\r\n\r\n";
                    stream.write_all(answer).unwrap();
                }
                seen
            }
        });
        telemetry.stop(Duration::from_secs(10));
        stopped.store(true, Ordering::Relaxed);
        let seen = collecting.join().unwrap();
        assert!(seen.contains("POST /v1/metrics "), "{seen}");
        assert_eq!(seen.contains("POST /v1/traces "), traces, "{seen}");
    }
}

/// What the log export sends of the lines written in `work`.
fn exported_lines(level: &str, work: impl FnOnce()) -> Vec<String> {
    use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};
    use tracing_subscriber::layer::SubscriberExt;
    let memory = InMemoryLogExporter::default();
    let provider = SdkLoggerProvider::builder().with_simple_exporter(memory.clone()).build();
    let export = LogExport { provider, level: level.into() };
    tracing::subscriber::with_default(tracing_subscriber::registry().with(export.layer().unwrap()), work);
    memory.get_emitted_logs().unwrap().iter().map(|line| format!("{:?}", line.record)).collect()
}

#[test]
fn the_log_is_sent_from_its_own_level_up() {
    let lines = exported_lines("warn", || {
        info!("a detail");
        warn!(destination = "PACS", "a problem");
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("a problem") && lines[0].contains("PACS"), "{lines:?}");
}

#[test]
fn lines_about_sending_are_never_sent() {
    // Also when asked for by name.
    let lines = exported_lines("trace,hyper_util::client=trace,reqwest=trace", || {
        tracing::debug!(target: "hyper_util::client::legacy", "connecting");
        tracing::debug!(target: "reqwest::connect", "connecting");
        tracing::debug!(target: "opentelemetry-otlp", "exporting");
        warn!(target: "rustls", "handshake");
        tracing::trace!(target: "hyperion", "another crate");
    });
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("another crate"));
}

#[test]
fn a_mistake_in_the_section_stops_the_log_export_too() {
    for otel in [
        "endpoint = \"\"",
        "endpoint = \"http://c:4318\"\ninterval_secs = 0",
        "endpoint = \"http://c:4318\"\nlog_level = \"dicom_gateway=loud\"",
    ] {
        let config = config(&format!("{otel}\nlogs = true"));
        let path = Path::new("gw.toml");
        let logs = log_export(&config, path);
        assert!(logs.is_err(), "{otel}");
        assert!(start(&config, path, &crate::pipeline::test_support::gateway(), logs).is_none());
    }
    let off = config("endpoint = \"http://c:4318\"");
    assert!(log_export(&off, Path::new("gw.toml")).unwrap().is_none());
}

/// As when the configuration is refused: stopped right after the line.
#[test]
fn the_last_line_before_a_stop_is_sent() {
    use tracing_subscriber::layer::SubscriberExt;
    let (address, received) = collector();
    let config = config(&format!("endpoint = \"{address}\"\nlogs = true\nheaders = {{ X-Token = \"abc\" }}"));
    let export = log_export(&config, Path::new("/srv/ward7.toml")).unwrap().expect("on");
    let subscriber = tracing_subscriber::registry().with(export.layer().unwrap());
    tracing::subscriber::with_default(subscriber, || error!("Refusing to start"));
    export.stop(Duration::from_secs(10));
    let request = received.join().unwrap();
    assert!(request.starts_with("POST /v1/logs HTTP/1.1"), "{request}");
    assert!(request.to_lowercase().contains("x-token: abc"));
    assert!(request.contains("Refusing to start") && request.contains("ward7"), "{request}");
}
