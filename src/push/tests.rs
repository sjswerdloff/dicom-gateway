use std::net::TcpListener;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dicom_core::{DataElement, PrimitiveValue, VR};
use dicom_ul::association::server::{ServerAssociation, ServerAssociationOptions};
use dicom_ul::pdu::writer::write_pdu;
use dicom_ul::pdu::{
    AssociationRJ, AssociationRJResult, AssociationRJServiceUserReason, AssociationRJSource,
    PDataValue, PDataValueType, Pdu,
};

use crate::backend::{Payload, ScopeInventory};
use crate::config::{DimseClientConfig, RetrieveMethod};
use crate::dimse::scp::pdu::encode_dataset;
use crate::dimse::scu::encode::{build_c_store_rsp, parse_c_store_rq_command};
use crate::dimse::{EXPLICIT_VR_LE, IMPLICIT_VR_LE, STORAGE_SOP_CLASSES};
use crate::tui::state::{GatewayConfig, GatewayState};

use super::*;
use super::dimse::negotiate_sop_pairs;

const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

fn test_gateway() -> Arc<GatewayState> {
    GatewayState::new(GatewayConfig {
        config_name: "test".to_string(),
        dimse_scp: None,
        dicomweb_frontend: None,
        dicomweb_frontend_path: None,
        dimse_tls: false,
        dicomweb_tls: false,
        frontend_tls_cert: None,
        dimse_scu: None,
        dicomweb_backend: None,
        archive: None,
        auth_enabled: false,
        fhir_frontend_path: None,
        fhir_remote_endpoint: None,
        sop_classes_learned: false,
        sop_classes_negotiation: false,
    })
}

fn dest_cfg(port: u16) -> DimseClientConfig {
    DimseClientConfig {
        host: "127.0.0.1".to_string(),
        port,
        calling_ae_title: "GATEWAY".to_string(),
        called_ae_title: "DEST-SCP".to_string(),
        max_connections: 1,
        acquire_timeout_secs: 300,
        max_pdu_length: 262_144,
        parallel_retrieve_threshold: 0,
        retrieve_associations: 4,
        idle_association_secs: 0,
        use_tls: Some(false),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        retrieve_method: RetrieveMethod::CGet,
        move_aet: None,
        move_port: None,
        extra_sop_classes: Vec::new(),
        disabled_services: Vec::new(),
        cache: crate::config::RetrieveCacheConfig::off(),
    }
}

fn ct_instance(sop_uid: &str) -> InstanceData {
    InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: sop_uid.to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        payload: Default::default(),
    }
}

fn study_identifier(study_uid: &str) -> InMemDicomObject {
    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(
        STUDY_UID_TAG,
        VR::UI,
        PrimitiveValue::Str(study_uid.to_string()),
    ));
    obj
}

const PRIVATE_STORAGE: &str = "1.2.826.0.1.3680043.2.1234.5.1";

fn stream_backend(rx: Option<mpsc::Receiver<anyhow::Result<InstanceData>>>) -> Backend {
    Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(rx)),
        retrieve_options: Default::default(),
        inventory: None,
    }
}

/// Minimal C-STORE SCP destination: accepts `associations` associations,
/// each served on its own thread (a supplementary association opens while
/// the main one is still up), responds to every C-STORE-RQ with success,
/// counts received instances.
fn start_cstore_dest(associations: usize) -> (u16, Arc<Mutex<usize>>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(Mutex::new(0usize));
    let count_clone = Arc::clone(&count);

    let handle = std::thread::spawn(move || {
        let sessions: Vec<_> = (0..associations)
            .map(|_| {
                let (stream, _) = listener.accept().unwrap();
                let count = Arc::clone(&count_clone);
                std::thread::spawn(move || serve_cstore_association(stream, &count))
            })
            .collect();
        for session in sessions {
            session.join().unwrap();
        }
    });

    (port, count, handle)
}

fn serve_cstore_association(stream: std::net::TcpStream, count: &Mutex<usize>) {
    let mut assoc = establish_dest(stream);
    answer_cstores(&mut assoc, count, Duration::ZERO);
}

fn establish_dest(stream: std::net::TcpStream) -> ServerAssociation<std::net::TcpStream> {
    let mut opts = ServerAssociationOptions::new()
        .ae_title("DEST-SCP")
        .accept_any()
        .promiscuous(true);
    for &sc in STORAGE_SOP_CLASSES {
        opts = opts.with_abstract_syntax(sc);
    }
    opts.establish(stream).unwrap()
}

/// Answer every C-STORE-RQ with success, `delay` after it arrived, until
/// the association is released or lost.
fn answer_cstores(assoc: &mut ServerAssociation<std::net::TcpStream>, count: &Mutex<usize>, delay: Duration) {
    answer_cstores_up_to(assoc, count, delay, usize::MAX);
}

/// Like `answer_cstores`, but return without answering once `limit`
/// C-STOREs were answered and another arrives — the caller then drops the
/// connection.
fn answer_cstores_up_to(
    assoc: &mut ServerAssociation<std::net::TcpStream>,
    count: &Mutex<usize>,
    delay: Duration,
    limit: usize,
) {
    let mut pending_cmd: Vec<u8> = Vec::new();
    let mut answered = 0usize;
    loop {
        match assoc.receive() {
            Ok(Pdu::PData { data }) => {
                for pdv in &data {
                    if pdv.value_type == PDataValueType::Command {
                        pending_cmd.extend_from_slice(&pdv.data);
                        if pdv.is_last {
                            let pc_id = pdv.presentation_context_id;
                            if let Ok((sop_class, sop_instance, msg_id, _)) =
                                parse_c_store_rq_command(&pending_cmd)
                            {
                                if answered == limit {
                                    return;
                                }
                                answered += 1;
                                std::thread::sleep(delay);
                                *count.lock().unwrap() += 1;
                                let rsp = build_c_store_rsp(&sop_class, &sop_instance, msg_id, 0x0000);
                                let _ = assoc.send(&Pdu::PData {
                                    data: vec![PDataValue {
                                        presentation_context_id: pc_id,
                                        value_type: PDataValueType::Command,
                                        is_last: true,
                                        data: rsp,
                                    }],
                                });
                            }
                            pending_cmd.clear();
                        }
                    }
                }
            }
            Ok(Pdu::ReleaseRQ) => { let _ = assoc.send(&Pdu::ReleaseRP); break; }
            _ => break,
        }
    }
}

/// Without a class listing from the backend the association proposes the
/// standard list plus the first instance's class. A later instance of a
/// class outside that set is delivered over an association of its own
/// rather than counted as failed.
#[tokio::test(flavor = "multi_thread")]
async fn an_instance_outside_the_negotiated_set_goes_over_a_supplementary_association() {
    let (dest_port, dest_count, dest_handle) = start_cstore_dest(2);

    let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(2);
    tx.send(Ok(ct_instance("1.2.3.4.100"))).await.unwrap();
    tx.send(Ok(InstanceData { sop_class_uid: PRIVATE_STORAGE.to_string(), ..ct_instance("1.2.3.4.101") }))
        .await.unwrap();
    drop(tx);

    let delivery = PushDelivery::DimseCStore {
        cfg: dest_cfg(dest_port),
        gateway: test_gateway(),
        move_originator: None,
        dest_aet: "DEST-SCP".to_string(),
        dest_addr: format!("127.0.0.1:{dest_port}"),
        associations: 1,
    };
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        execute_push(&stream_backend(Some(rx)), &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {}),
    )
    .await
    .expect("delivery hung");

    assert_eq!((result.completed, result.failed), (2, 0));
    dest_handle.join().unwrap();
    assert_eq!(*dest_count.lock().unwrap(), 2);
}

#[tokio::test]
async fn the_fallback_proposal_includes_the_configured_extra_classes() {
    let (pairs, _) = negotiate_sop_pairs(
        &stream_backend(None), None, &ct_instance("1.2.3.4.100"), &[format!(" {PRIVATE_STORAGE} ")],
    );
    assert!(pairs.contains(&(PRIVATE_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())), "{pairs:?}");
    assert!(pairs.contains(&(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())));
}

/// Pins the streaming behaviour: the destination must receive the first
/// instance while the retrieve stream is still open. The feeder releases
/// the second instance only after the destination has counted the first —
/// a drain-first implementation deadlocks here and trips the timeout.
#[tokio::test(flavor = "multi_thread")]
async fn dimse_delivery_streams_instances_as_they_arrive() {
    let (dest_port, dest_count, dest_handle) = start_cstore_dest(1);

    let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(1);
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(Some(rx))),
        retrieve_options: Default::default(),
        inventory: None,
    };

    let count_for_feeder = Arc::clone(&dest_count);
    tokio::spawn(async move {
        tx.send(Ok(ct_instance("1.2.3.4.100"))).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while *count_for_feeder.lock().unwrap() < 1 {
            assert!(Instant::now() < deadline, "destination never received the first instance");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tx.send(Ok(ct_instance("1.2.3.4.101"))).await.unwrap();
        // tx drops here — stream ends only after the gated second send.
    });

    let delivery = PushDelivery::DimseCStore {
        cfg: dest_cfg(dest_port),
        gateway: test_gateway(),
        move_originator: None,
        dest_aet: "DEST-SCP".to_string(),
        dest_addr: format!("127.0.0.1:{dest_port}"),
        associations: 1,
    };

    let result = tokio::time::timeout(
        Duration::from_secs(15),
        execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {}),
    )
    .await
    .expect("delivery deadlocked — instances were drained before connecting");

    assert_eq!(result.completed, 2);
    assert_eq!(result.failed, 0);
    dest_handle.join().unwrap();
    assert_eq!(*dest_count.lock().unwrap(), 2);
}

/// The SOP-class listing a C-MOVE runs beside its first download is timed
/// for the operation, although it is polled outside the metered wait.
#[tokio::test(flavor = "multi_thread")]
async fn the_sop_class_listing_is_timed_for_the_move() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::config::DicomWebConfig;
    use crate::dicomweb::client::{qido::QidoClient, stow::StowClient, wado::WadoClient};
    use crate::perf::{OpDone, OpKind, Outcome, PerfRecorder};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/instances"))
        // Still running when the first instance has arrived.
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(150)).set_body_json(
            serde_json::json!([{"00080016": {"vr": "UI", "Value": [CT_STORAGE]},
                                "00080018": {"vr": "UI", "Value": ["1.2.3.4.1"]}}]),
        ))
        .mount(&server)
        .await;
    let part = {
        let meta = dicom_object::FileMetaTableBuilder::new()
            .media_storage_sop_class_uid(CT_STORAGE)
            .media_storage_sop_instance_uid("1.2.3.4.1")
            .transfer_syntax(EXPLICIT_VR_LE)
            .build()
            .unwrap();
        let mut bytes = Vec::new();
        dicom_object::FileDicomObject::new_empty_with_meta(meta).write_all(&mut bytes).unwrap();
        bytes
    };
    let mut body = b"--b\r\nContent-Type: application/dicom\r\n\r\n".to_vec();
    body.extend_from_slice(&part);
    body.extend_from_slice(b"\r\n--b--\r\n");
    Mock::given(method("GET"))
        .and(path("/studies/1.2.3"))
        .respond_with(ResponseTemplate::new(200)
            .set_body_raw(body, "multipart/related; type=\"application/dicom\"; boundary=b"))
        .mount(&server)
        .await;

    let cfg = DicomWebConfig {
        base_url: server.uri(),
        use_tls: Some(false),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 4,
        acquire_timeout_secs: 300,
        disabled_services: Vec::new(),
        encoding: Default::default(),
        cache: crate::config::RetrieveCacheConfig::off(),
    };
    let http = crate::dicomweb::client::build_http_client(&cfg).unwrap();
    let backend = Backend::DicomWeb {
        config: Arc::new(cfg.clone()),
        qido: Arc::new(QidoClient::with_client(&cfg, http.clone())),
        wado: Arc::new(WadoClient::with_client(&cfg, http.clone())),
        stow: Arc::new(StowClient::with_client(&cfg, http.clone())),
        http,
        retrieve_pool: crate::limits::FairPool::new(4, cfg.acquire_timeout()),
        listings: Default::default(),
        cache: None,
        token: Arc::new(crate::backend::FallbackToken::new("dicomweb", None)),
    };

    let (dest_port, _, dest_handle) = start_cstore_dest(1);
    let delivery = PushDelivery::DimseCStore {
        cfg: dest_cfg(dest_port),
        gateway: test_gateway(),
        move_originator: None,
        dest_aet: "DEST-SCP".to_string(),
        dest_addr: format!("127.0.0.1:{dest_port}"),
        associations: 1,
    };
    let meter = OpMeter::start();
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &meter, None, |_| {}),
    )
    .await
    .expect("delivery hung");
    assert_eq!(result.completed, 1);
    dest_handle.join().unwrap();

    let perf = PerfRecorder::new();
    perf.record_op(&meter, OpDone {
        kind: OpKind::CMove, outcome: Outcome::Success, status: None, via: "dicomweb", peer: "SCU".into(), assoc_id: None,
    });
    let op = perf.report(0, 0, 0).ops.remove(0);
    let rows = perf.op_requests(op.seq, 0).unwrap().rows;
    let kinds: Vec<&str> = rows.iter().map(|r| r.kind.as_str()).collect();
    assert!(kinds.contains(&"qido"), "the listing is timed: {kinds:?}");
    assert!(kinds.contains(&"wado"), "{kinds:?}");
    assert!(op.dicomweb.unwrap().server_us >= 140_000, "the listing's wait is server time");
}

/// An empty retrieve must not open a connection (nothing listens on the
/// port, so any connection attempt would fail the association and show up
/// as a Failure status with failed > 0).
#[tokio::test(flavor = "multi_thread")]
async fn dimse_delivery_empty_retrieve_never_connects() {
    let backend = Backend::Test {
        echo_ok: true,
        find_result: Arc::new(Mutex::new(vec![])),
        find_fail: false,
        retrieve_result: Arc::new(Mutex::new(vec![])),
        store_calls: Arc::new(Mutex::new(vec![])),
        retrieve_stream: Arc::new(Mutex::new(None)),
        retrieve_options: Default::default(),
        inventory: None,
    };
    let delivery = PushDelivery::DimseCStore {
        cfg: dest_cfg(1), // port 1 — a connection attempt would fail loudly
        gateway: test_gateway(),
        move_originator: None,
        dest_aet: "DEST-SCP".to_string(),
        dest_addr: "127.0.0.1:1".to_string(),
        associations: 1,
    };
    let result = execute_push(
        &backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {},
    ).await;
    assert_eq!(result.completed, 0);
    assert_eq!(result.failed, 0, "no connection may be attempted for an empty retrieve");
}

// ── Parallel associations ────────────────────────────────────────────────

/// A C-STORE SCP destination for the parallel-delivery tests. Serves every
/// association on a thread of its own, answering each C-STORE-RQ after
/// `delay`, and records how many associations were open at once. Rejects
/// every association after the first `accept` of them.
struct Dest {
    port: u16,
    received: Arc<Mutex<usize>>,
    opened: Arc<AtomicUsize>,
    max_open: Arc<AtomicUsize>,
    rejected: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

/// Associations a `Dest` accepts and then drops: `count` of them after the
/// first `keep`, each once it answered `stores` C-STOREs.
#[derive(Clone, Copy)]
struct Drops {
    keep: usize,
    count: usize,
    stores: usize,
}

impl Dest {
    fn start(delay: Duration, accept: usize) -> Self {
        Self::start_with(delay, accept, Drops { keep: usize::MAX, count: 0, stores: 0 })
    }

    fn start_with(delay: Duration, accept: usize, drops: Drops) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(0usize));
        let opened = Arc::new(AtomicUsize::new(0));
        let max_open = Arc::new(AtomicUsize::new(0));
        let rejected = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let (r, o, m, rj, s) = (received.clone(), opened.clone(), max_open.clone(), rejected.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            let open = Arc::new(AtomicUsize::new(0));
            let mut sessions = Vec::new();
            while !s.load(Ordering::Relaxed) {
                let Ok((stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                if o.load(Ordering::SeqCst) >= accept {
                    rj.fetch_add(1, Ordering::SeqCst);
                    reject_association(stream);
                    continue;
                }
                let index = o.fetch_add(1, Ordering::SeqCst);
                let dropped = index >= drops.keep && index - drops.keep < drops.count;
                let limit = if dropped { drops.stores } else { usize::MAX };
                let (r, m, open) = (r.clone(), m.clone(), open.clone());
                sessions.push(std::thread::spawn(move || {
                    let mut assoc = establish_dest(stream);
                    m.fetch_max(open.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    answer_cstores_up_to(&mut assoc, &r, delay, limit);
                    open.fetch_sub(1, Ordering::SeqCst);
                }));
            }
            for session in sessions {
                session.join().unwrap();
            }
        });
        Self { port, received, opened, max_open, rejected, stop, handle }
    }

    fn delivery(&self, associations: usize) -> PushDelivery {
        self.delivery_via(associations, test_gateway())
    }

    fn delivery_via(&self, associations: usize, gateway: Arc<GatewayState>) -> PushDelivery {
        PushDelivery::DimseCStore {
            cfg: dest_cfg(self.port),
            gateway,
            move_originator: None,
            dest_aet: "DEST-SCP".to_string(),
            dest_addr: format!("127.0.0.1:{}", self.port),
            associations,
        }
    }

    /// Stop accepting and wait for every session to end.
    fn finish(self) -> (usize, usize, usize, usize) {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.join().unwrap();
        (
            *self.received.lock().unwrap(),
            self.opened.load(Ordering::SeqCst),
            self.max_open.load(Ordering::SeqCst),
            self.rejected.load(Ordering::SeqCst),
        )
    }
}

/// Answer the A-ASSOCIATE-RQ with a permanent A-ASSOCIATE-RJ.
fn reject_association(mut stream: std::net::TcpStream) {
    let mut rq = [0u8; 16384];
    let _ = stream.read(&mut rq);
    let rj = AssociationRJ {
        result: AssociationRJResult::Permanent,
        source: AssociationRJSource::ServiceUser(AssociationRJServiceUserReason::NoReasonGiven),
    };
    write_pdu(&mut stream, &Pdu::AssociationRJ(rj)).unwrap();
}

/// A backend whose retrieve yields `n` CT instances at once.
fn backend_with(n: usize, inventory: Option<ScopeInventory>) -> Backend {
    let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(n.max(1));
    for i in 0..n {
        tx.try_send(Ok(ct_instance(&format!("1.2.3.4.{i}")))).unwrap();
    }
    let backend = stream_backend(Some(rx));
    match backend {
        Backend::Test { echo_ok, find_result, find_fail, retrieve_result, store_calls, retrieve_stream, retrieve_options, .. } =>
            Backend::Test { echo_ok, find_result, find_fail, retrieve_result, store_calls, retrieve_stream, retrieve_options, inventory },
        _ => unreachable!(),
    }
}

async fn push(backend: &Backend, delivery: PushDelivery, on_progress: impl FnMut(SendResult) + Send) -> SendResult {
    tokio::time::timeout(
        Duration::from_secs(20),
        execute_push(backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, on_progress),
    )
    .await
    .expect("delivery hung")
}

/// Instances queuing up open more associations, never more than allowed.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_move_delivers_over_parallel_associations() {
    let dest = Dest::start(Duration::from_millis(50), usize::MAX);
    let result = push(&backend_with(12, None), dest.delivery(3), |_| {}).await;

    assert_eq!((result.completed, result.failed), (12, 0));
    let (received, _, max_open, _) = dest.finish();
    assert_eq!(received, 12);
    assert!((2..=3).contains(&max_open), "{max_open} associations were open at once");
}

/// Extra associations open only while instances queue up.
#[tokio::test(flavor = "multi_thread")]
async fn a_one_instance_move_opens_one_association() {
    let dest = Dest::start(Duration::ZERO, usize::MAX);
    let result = push(&backend_with(1, None), dest.delivery(5), |_| {}).await;

    assert_eq!((result.completed, result.failed), (1, 0));
    let (received, opened, _, _) = dest.finish();
    assert_eq!((received, opened), (1, 1));
}

/// A destination that takes one association only still gets every
/// instance, over that one.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_extra_association_leaves_the_move_on_the_first() {
    let dest = Dest::start(Duration::from_millis(20), 1);
    let result = push(&backend_with(10, None), dest.delivery(3), |_| {}).await;

    assert_eq!((result.completed, result.failed), (10, 0));
    let (received, opened, _, rejected) = dest.finish();
    assert_eq!((received, opened), (10, 1));
    assert!(rejected >= 1, "an extra association was never attempted");
}

/// A destination that accepts extra associations but drops each on its
/// first C-STORE loses no instance, and gets no more extra associations
/// after the first one it dropped.
#[tokio::test(flavor = "multi_thread")]
async fn an_extra_association_dropped_on_its_first_cstore_loses_no_instance() {
    let dest = Dest::start_with(Duration::from_millis(20), usize::MAX, Drops { keep: 1, count: usize::MAX, stores: 0 });
    let result = push(&backend_with(10, None), dest.delivery(5), |_| {}).await;

    assert_eq!((result.completed, result.failed), (10, 0));
    let (received, opened, _, _) = dest.finish();
    assert_eq!(received, 10);
    // One extra may already be connecting when the first is dropped.
    assert!((2..=3).contains(&opened), "{opened} associations were opened");
}

/// An audited move counts every instance once on each leg, retries
/// included, and begins the study once on the destination leg.
#[tokio::test(flavor = "multi_thread")]
async fn an_audited_move_counts_each_instance_once_despite_retries() {
    use crate::audit::{context::{AuditContext, Parties}, Actor, AuditSink, EventKind, Outcome};

    let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(10);
    let mut header = InMemDicomObject::new_empty();
    header.put(DataElement::new(Tag(0x0010, 0x0020), VR::LO, PrimitiveValue::from("P1")));
    header.put(DataElement::new(STUDY_UID_TAG, VR::UI, PrimitiveValue::from("1.2.3")));
    let dataset = crate::dimse::scp::pdu::encode_dataset(&header, IMPLICIT_VR_LE).unwrap();
    for i in 0..10 {
        let data = InstanceData { payload: bytes::Bytes::from(dataset.clone()).into(), ..ct_instance(&format!("1.2.3.4.{i}")) };
        tx.try_send(Ok(data)).unwrap();
    }
    drop(tx);
    let backend = stream_backend(Some(rx));

    let (sink, mut events) = AuditSink::channel(64);
    let ctx = AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None));
    let caller = Actor::dicom_node("WS01", None, None);
    let pacs = Actor::dicom_node("PACS", None, None);
    let audit = Parties::new(&ctx, caller, Some(pacs), None).outbound(Some(Actor::dicom_node("DEST-SCP", None, None)));
    drop(ctx);

    let dest = Dest::start_with(Duration::from_millis(20), usize::MAX, Drops { keep: 1, count: usize::MAX, stores: 0 });
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", dest.delivery(5), None, &OpMeter::start(), Some(audit), |_| {}),
    )
    .await
    .expect("delivery hung");
    assert_eq!((result.completed, result.failed), (10, 0));
    dest.finish();

    let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let begins = events.iter().filter(|e| matches!(e.kind, EventKind::BeginTransferring { .. })).count();
    assert_eq!(begins, 1);
    let counts: Vec<(Outcome, u32)> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::InstancesTransferred { outcome, studies, .. } => Some((*outcome, studies[0].sop_classes[CT_STORAGE])),
            _ => None,
        })
        .collect();
    assert_eq!(counts, [(Outcome::Success, 10), (Outcome::Success, 10)], "destination leg, then backend leg");
}

/// SEND-RS delivery by STOW-RS: a refused instance fails the destination
/// leg only; both were retrieved.
#[tokio::test(flavor = "multi_thread")]
async fn an_audited_stow_delivery_records_what_the_destination_refused() {
    use crate::audit::{context::{url_node, AuditContext, Parties}, Actor, AuditSink, EventKind, Outcome};
    use wiremock::{matchers::method, Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)).up_to_n_times(1).mount(&server).await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(400)).mount(&server).await;

    let mut header = InMemDicomObject::new_empty();
    header.put(DataElement::new(STUDY_UID_TAG, VR::UI, PrimitiveValue::from("1.2.3")));
    let dataset = crate::dimse::scp::pdu::encode_dataset(&header, IMPLICIT_VR_LE).unwrap();
    let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(2);
    for sop in ["1.2.3.4.1", "1.2.3.4.2"] {
        tx.try_send(Ok(InstanceData { payload: bytes::Bytes::from(dataset.clone()).into(), ..ct_instance(sop) })).unwrap();
    }
    drop(tx);

    let (sink, mut events) = AuditSink::channel(16);
    let ctx = AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None));
    let audit = Parties::new(&ctx, Actor::http_client("10.0.0.7".into(), None), Some(Actor::dicom_node("PACS", None, None)), None)
        .outbound(Some(url_node(&server.uri())));
    drop(ctx);
    let delivery = PushDelivery::StowRs { client: StowClient::new_with_base_url(&server.uri()).unwrap() };
    let result = execute_push(
        &stream_backend(Some(rx)), &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), Some(audit), |_| {},
    )
    .await;
    assert_eq!((result.completed, result.failed), (1, 1));

    let outcomes: Vec<Outcome> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|e| match e.kind {
            EventKind::InstancesTransferred { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes, [Outcome::MinorFailure, Outcome::Success], "destination leg, then backend leg");
}

/// An instance lost to an extra association breaking later in the move is
/// delivered over another association.
#[tokio::test(flavor = "multi_thread")]
async fn an_instance_on_an_association_lost_mid_move_is_retried() {
    let dest = Dest::start_with(Duration::from_millis(20), usize::MAX, Drops { keep: 1, count: 1, stores: 2 });
    let result = push(&backend_with(12, None), dest.delivery(3), |_| {}).await;

    assert_eq!((result.completed, result.failed), (12, 0));
    let (received, opened, _, _) = dest.finish();
    assert_eq!(received, 12);
    assert!(opened >= 2, "no extra association was opened");
}

/// An instance is retried once only: with every association dropped on
/// its first C-STORE, the move ends with every instance failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_destination_dropping_every_association_fails_the_move() {
    let dest = Dest::start_with(Duration::ZERO, usize::MAX, Drops { keep: 0, count: usize::MAX, stores: 0 });
    let result = push(&backend_with(6, None), dest.delivery(3), |_| {}).await;

    assert_eq!((result.completed, result.failed), (0, 6));
    assert_eq!(result.failed_uids.len(), 6);
    let (received, _, _, _) = dest.finish();
    assert_eq!(received, 0);
}

/// Each of a traced C-MOVE's associations is a part of its trace.
#[tokio::test(flavor = "multi_thread")]
async fn delivery_associations_join_the_operations_trace() {
    use crate::{perf::{OpDone, OpKind, Outcome}, telemetry::tests::{attribute, trace_into_memory}};

    let dest = Dest::start(Duration::from_millis(50), usize::MAX);
    let gateway = test_gateway();
    let memory = trace_into_memory(&gateway, 1.0, false);
    let meter = OpMeter::start();
    gateway.perf.trace(&meter, OpKind::CMove, None);
    let delivery = dest.delivery_via(3, Arc::clone(&gateway));
    let (backend, scope) = (backend_with(12, None), [study_identifier("1.2.3")]);
    let result = execute_push(&backend, &scope, "STUDY", delivery, None, &meter, None, |_| {}).await;
    assert_eq!(result.completed, 12);
    let (_, opened, _, _) = dest.finish();
    gateway.perf.record_op(&meter, OpDone {
        kind: OpKind::CMove, outcome: Outcome::Success, status: Some(0), via: "test", peer: "SCU".into(), assoc_id: Some(1),
    });

    // An extra association may end a moment after the move.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut spans = loop {
        let spans = memory.get_finished_spans().unwrap();
        if spans.len() > opened {
            break spans;
        }
        assert!(std::time::Instant::now() < deadline, "{} spans for {opened} associations", spans.len());
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let op = spans.swap_remove(spans.iter().position(|s| s.name == "c_move").unwrap());
    assert!(opened > 1);
    assert_eq!(spans.len(), opened);
    let mut instances = 0;
    for assoc in &spans {
        assert_eq!(assoc.name, "destination_association");
        assert_eq!(assoc.parent_span_id, op.span_context.span_id());
        assert_eq!(attribute(assoc, "dicom_gateway.outcome"), "released");
        assert!(!attribute(assoc, "dicom_gateway.setup").is_empty());
        instances += attribute(assoc, "dicom_gateway.instances").parse::<u64>().unwrap();
    }
    assert_eq!(instances, 12);
    assert!(!format!("{spans:?} {op:?}").contains("DEST-SCP"));
}

/// Every association to the destination is timed for the Performance tab
/// as an outbound one — the one that carried the move and each extra one
/// refused — and none as an association a peer opened.
#[tokio::test(flavor = "multi_thread")]
async fn delivery_associations_are_recorded_as_outbound() {
    let dest = Dest::start(Duration::from_millis(20), 1);
    let gateway = test_gateway();
    let result = push(&backend_with(10, None), dest.delivery_via(3, Arc::clone(&gateway)), |_| {}).await;
    assert_eq!((result.completed, result.failed), (10, 0));
    let (_, _, _, rejected) = dest.finish();

    let report = gateway.perf.report(0, 0, 0);
    assert!(report.assocs.iter().all(|a| a.direction == "out" && a.peer_aet == "DEST-SCP"));
    let (carried, refused): (Vec<_>, Vec<_>) = report.assocs.iter().partition(|a| a.outcome == "released");
    assert_eq!(carried.len(), 1);
    assert_eq!((carried[0].ops, carried[0].instances), (10, 10));
    assert!(carried[0].setup_us.is_some());
    assert_eq!(refused.len(), rejected);
    assert!(refused.iter().all(|a| a.outcome == "negotiation_failed" && a.setup_us.is_none()));

    let (inbound, outbound) = (&report.assoc_summary.total, &report.out_assoc_summary.total);
    assert_eq!((inbound.released, inbound.failed), (0, 0));
    assert_eq!((outbound.released, outbound.failed as usize), (1, rejected));
}

/// Without the first association nothing is delivered, and every instance
/// counts as failed — those queued as well as those still to come.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_first_association_fails_every_instance() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let delivery = PushDelivery::DimseCStore {
        cfg: dest_cfg(port),
        gateway: test_gateway(),
        move_originator: None,
        dest_aet: "DEST-SCP".to_string(),
        dest_addr: format!("127.0.0.1:{port}"),
        associations: 2,
    };
    let result = push(&backend_with(6, None), delivery, |_| {}).await;

    assert_eq!((result.completed, result.failed), (0, 6));
    assert_eq!(result.failed_uids.len(), 6);
}

/// Progress reaches the caller once per instance, and counts the
/// remaining sub-operations down from the total the backend listed.
#[tokio::test(flavor = "multi_thread")]
async fn progress_counts_down_from_the_listed_total() {
    let dest = Dest::start(Duration::from_millis(10), usize::MAX);
    let inventory = ScopeInventory { sop_classes: vec![CT_STORAGE.to_string()], instances: 4 };
    let mut seen = Vec::new();
    let result = push(&backend_with(4, Some(inventory)), dest.delivery(2), |r| {
        seen.push((r.remaining, r.completed, r.failed));
    }).await;
    dest.finish();

    assert_eq!((result.completed, result.failed, result.remaining), (4, 0, 0));
    assert_eq!(seen, vec![(3, 1, 0), (2, 2, 0), (1, 3, 0), (0, 4, 0)]);
}

// ── Transfer syntaxes ────────────────────────────────────────────────────

/// A destination accepting only Implicit VR LE — the one syntax every
/// storage SCP must support — still gets an instance the backend holds in
/// Explicit VR LE: Implicit VR LE is proposed as an alternative and the
/// instance transcoded to it.
#[tokio::test(flavor = "multi_thread")]
async fn an_implicit_only_destination_gets_the_instance_transcoded() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(0usize));
    let count = Arc::clone(&received);
    let dest = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut assoc = ServerAssociationOptions::new()
            .ae_title("DEST-SCP")
            .accept_any()
            .with_abstract_syntax(CT_STORAGE)
            .with_transfer_syntax(IMPLICIT_VR_LE)
            .establish(stream)
            .unwrap();
        answer_cstores(&mut assoc, &count, Duration::ZERO);
    });

    let mut obj = InMemDicomObject::new_empty();
    obj.put(DataElement::new(Tag(0x0008, 0x0016), VR::UI, PrimitiveValue::from(CT_STORAGE)));
    obj.put(DataElement::new(SOP_UID_TAG, VR::UI, PrimitiveValue::from("1.2.3.4.100")));
    let explicit = InstanceData {
        transfer_syntax: EXPLICIT_VR_LE.to_string(),
        payload: Payload::Memory(encode_dataset(&obj, EXPLICIT_VR_LE).unwrap().into()),
        ..ct_instance("1.2.3.4.100")
    };
    let (tx, rx) = mpsc::channel::<anyhow::Result<InstanceData>>(1);
    tx.send(Ok(explicit)).await.unwrap();
    drop(tx);

    let delivery = PushDelivery::DimseCStore {
        cfg: dest_cfg(port),
        gateway: test_gateway(),
        move_originator: None,
        dest_aet: "DEST-SCP".to_string(),
        dest_addr: format!("127.0.0.1:{port}"),
        associations: 1,
    };
    let result = push(&stream_backend(Some(rx)), delivery, |_| {}).await;

    assert_eq!((result.completed, result.failed), (1, 0));
    dest.join().unwrap();
    assert_eq!(*received.lock().unwrap(), 1);
}

// ── SOP-class listing ────────────────────────────────────────────────────

/// The SOP-class listing runs while the first instance downloads, not
/// after it: this DICOMweb server holds back its WADO-RS response until
/// the QIDO-RS listing request has arrived, so a listing that waited for
/// the first instance would never be sent and the move would hang.
#[tokio::test(flavor = "multi_thread")]
async fn the_sop_class_listing_runs_while_the_first_instance_downloads() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const BOUNDARY: &str = "listing_gate";
    let meta = dicom_object::FileMetaTableBuilder::new()
        .media_storage_sop_class_uid(CT_STORAGE)
        .media_storage_sop_instance_uid("1.2.3.4.100")
        .transfer_syntax(EXPLICIT_VR_LE)
        .build()
        .unwrap();
    let mut part = Vec::new();
    dicom_object::FileDicomObject::new_empty_with_meta(meta).write_all(&mut part).unwrap();
    let mut wado_body = format!("--{BOUNDARY}\r\nContent-Type: application/dicom\r\n\r\n").into_bytes();
    wado_body.extend_from_slice(&part);
    wado_body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    let qido_body = format!(
        r#"[{{"00080016":{{"vr":"UI","Value":["{CT_STORAGE}"]}},"00080018":{{"vr":"UI","Value":["1.2.3.4.100"]}}}}]"#
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let listed = Arc::new(tokio::sync::Notify::new());
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (listed, qido_body, wado_body) = (Arc::clone(&listed), qido_body.clone(), wado_body.clone());
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    head.clear();
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let path = String::from_utf8_lossy(&head).split(' ').nth(1).unwrap_or("").to_string();
                    let (content_type, body) = if path.split('?').next().unwrap().ends_with("/instances") {
                        listed.notify_one();
                        ("application/dicom+json".to_string(), qido_body.clone().into_bytes())
                    } else {
                        listed.notified().await;
                        (format!("multipart/related; type=\"application/dicom\"; boundary={BOUNDARY}"), wado_body.clone())
                    };
                    let rsp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    sock.write_all(rsp.as_bytes()).await.unwrap();
                    sock.write_all(&body).await.unwrap();
                }
            });
        }
    });

    let cfg = crate::config::DicomWebConfig {
        base_url: format!("http://{addr}"),
        use_tls: Some(false),
        tls_server_name: None,
        tls_ca_cert: None,
        tls_client_cert: None,
        tls_client_key: None,
        auth_token: None,
        parallel_retrieve_threshold: None,
        max_parallel_connections: 4,
        acquire_timeout_secs: 300,
        disabled_services: Vec::new(),
        encoding: Default::default(),
        cache: crate::config::RetrieveCacheConfig::off(),
    };
    let http = crate::dicomweb::client::build_http_client(&cfg).unwrap();
    let backend = Backend::DicomWeb {
        qido: Arc::new(crate::dicomweb::client::qido::QidoClient::with_client(&cfg, http.clone())),
        wado: Arc::new(crate::dicomweb::client::wado::WadoClient::with_client(&cfg, http.clone())),
        stow: Arc::new(StowClient::with_client(&cfg, http.clone())),
        http,
        retrieve_pool: crate::limits::FairPool::new(cfg.max_parallel_connections, cfg.acquire_timeout()),
        listings: Default::default(),
        cache: None,
        token: Arc::new(crate::backend::FallbackToken::new("dicomweb", None)),
        config: Arc::new(cfg),
    };

    let (dest_port, dest_count, dest_handle) = start_cstore_dest(1);
    let delivery = PushDelivery::DimseCStore {
        cfg: dest_cfg(dest_port),
        gateway: test_gateway(),
        move_originator: None,
        dest_aet: "DEST-SCP".to_string(),
        dest_addr: format!("127.0.0.1:{dest_port}"),
        associations: 1,
    };
    let result = tokio::time::timeout(
        Duration::from_secs(15),
        execute_push(&backend, &[study_identifier("1.2.3")], "STUDY", delivery, None, &OpMeter::start(), None, |_| {}),
    )
    .await
    .expect("the listing waited for the first instance");

    assert_eq!((result.completed, result.failed), (1, 0));
    dest_handle.join().unwrap();
    assert_eq!(*dest_count.lock().unwrap(), 1);
}
