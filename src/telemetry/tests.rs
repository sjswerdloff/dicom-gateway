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

use super::*;
use crate::perf::{AssocMeter, AssocOutcome, AssocPurpose, OpDone, OpKind, OpMeter, Outcome};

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
    gateway.perf.export_to(Instruments::new(&meter, peer_label));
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
    telemetry.background(Task::FhirPush, Duration::from_millis(20), false);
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
    let telemetry = start(&config, Path::new("/srv/ward7.toml"), &gateway).expect("started");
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
    let telemetry = start(&config, Path::new("gw.toml"), &gateway).expect("started");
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
    let telemetry = start(&config, Path::new("gw.toml"), &gateway).expect("started");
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
    let quiet = Quiet { inner: Away(Arc::clone(&away)), failing: AtomicBool::new(false) };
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
    ] {
        let gateway = crate::pipeline::test_support::gateway();
        assert!(start(&config(otel), Path::new("gw.toml"), &gateway).is_none(), "{otel}");
        assert!(gateway.perf.telemetry().is_none());
    }
}

#[test]
fn off_or_absent_exports_nothing() {
    let gateway = crate::pipeline::test_support::gateway();
    let off = config("enabled = false\nendpoint = \"http://c:4318\"");
    assert!(start(&off, Path::new("gw.toml"), &gateway).is_none());
    assert!(start(&toml::from_str("").unwrap(), Path::new("gw.toml"), &gateway).is_none());
}

#[test]
fn header_values_stay_out_of_messages() {
    let cfg = config("endpoint = \"http://c\"\nheaders = { Authorization = \"geheim\\u0001\" }");
    let otel = cfg.telemetry().unwrap();
    assert!(!format!("{otel:?}").contains("geheim"));
    assert!(!format!("{:#}", checked_headers(otel).unwrap_err()).contains("geheim"));
}
