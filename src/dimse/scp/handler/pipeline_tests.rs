use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use dicom_core::{DataElement, PrimitiveValue, Tag, VR};
use dicom_object::InMemDicomObject;
use dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN;

use super::{handle_connection, Admission};
use crate::backend::{Backend, InstanceData};
use crate::config::{Config, PipelineConfig};
use crate::dimse::scu::client::establish_association_cstore;
use crate::dimse::scu::cstore::{execute_cstore, find_pc_for_abstract_syntax};
use crate::dimse::IMPLICIT_VR_LE;
use crate::pipeline::PipelineRegistry;

const CT: &str = "1.2.840.10008.5.1.4.1.1.2";
const SC: &str = "1.2.840.10008.5.1.4.1.1.7";

/// Suffix the series description, and per association and per patient
/// (after 1 s of quiet) emit a secondary capture.
const SCRIPT: &str = r#"
        fn on_receive(ctx, ds) {
            ds.set("SeriesDescription", ds.get("SeriesDescription") + " [GW]");
            ds
        }
        fn on_stored(ctx, ds) {
            ctx.assoc_push("seen", ds.sop_instance_uid);
            ctx.collect(ds.get("PatientID"), ds.sop_instance_uid, 1);
        }
        fn summary(uid, text) {
            let ds = new_dataset();
            ds.set("SOPClassUID", "1.2.840.10008.5.1.4.1.1.7");
            ds.set("SOPInstanceUID", uid);
            ds.set("StudyInstanceUID", "1.2.3");
            ds.set("SeriesDescription", text);
            ds
        }
        fn on_association_closed(ctx) {
            ctx.emit(summary("1.2.3.90", `association: ${ctx.assoc_items("seen").len()}`));
        }
        fn on_settled(ctx, key, items) {
            ctx.emit(summary("1.2.3.91", `settled ${key}: ${items.len()}`));
        }
    "#;

fn ct() -> Vec<u8> {
    let mut obj = InMemDicomObject::new_empty();
    for (tag, value) in [
        (Tag(0x0008, 0x0016), CT),
        (Tag(0x0008, 0x0018), "1.2.3.10"),
        (Tag(0x0010, 0x0020), "P1"),
        (Tag(0x0020, 0x000D), "1.2.3"),
        (Tag(0x0020, 0x000E), "1.2.3.4"),
        (Tag(0x0008, 0x103E), "CHEST"),
    ] {
        let vr = if tag.group() == 0x0010 || tag.element() == 0x103E { VR::LO } else { VR::UI };
        obj.put(DataElement::new(tag, vr, PrimitiveValue::from(value)));
    }
    let mut bytes = Vec::new();
    obj.write_dataset_with_ts(&mut bytes, &IMPLICIT_VR_LITTLE_ENDIAN.erased()).unwrap();
    bytes
}

fn series_description(instance: &InstanceData) -> String {
    let bytes = instance.payload.bytes().unwrap();
    let obj = InMemDicomObject::read_dataset_with_ts(&bytes[..], &IMPLICIT_VR_LITTLE_ENDIAN.erased())
        .or_else(|_| InMemDicomObject::read_dataset_with_ts(
            &bytes[..], &dicom_transfer_syntax_registry::entries::EXPLICIT_VR_LITTLE_ENDIAN.erased()))
        .unwrap();
    obj.element(Tag(0x0008, 0x103E)).unwrap().to_str().unwrap().trim().to_string()
}

/// Send one CT to `called_aet`; what reached the backend 2 s later.
async fn send_to(called_aet: &'static str) -> Vec<InstanceData> {
    send_audited_to(called_aet, None).await
}

/// [`send_to`], recording audit events into `audit` when given.
async fn send_audited_to(called_aet: &'static str, audit: Option<crate::audit::AuditSink>) -> Vec<InstanceData> {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hooks.rhai"), SCRIPT).unwrap();
    let mut cfg: Config = toml::from_str("").unwrap();
    cfg.frontend.scp.pipelines = vec![PipelineConfig {
        ae_title: "SCRIPTED".to_string(),
        script: dir.path().join("hooks.rhai"),
        files: None,
        params: Default::default(),
    }];

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let mut scu = super::tests::scu_cfg(port);
        scu.called_ae_title = called_aet.to_string();
        let pairs = [(CT.to_string(), IMPLICIT_VR_LE.to_string())];
        let mut assoc = establish_association_cstore(&scu, &pairs, None).unwrap();
        let pc = find_pc_for_abstract_syntax(&assoc, CT).unwrap();
        execute_cstore(&mut assoc, pc, CT, "1.2.3.10", ct().into(), 1, None).unwrap();
        crate::test_support::release_ok(assoc.release());
    });

    let store_calls = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(Backend::Test {
        echo_ok: true,
        find_result: Default::default(),
        find_fail: false,
        retrieve_result: Default::default(),
        store_calls: Arc::clone(&store_calls),
        retrieve_stream: Default::default(),
        retrieve_options: Default::default(),
        inventory: None,
    });
    let gateway = crate::pipeline::test_support::gateway();
    if let Some(sink) = audit {
        let gateway_actor = crate::audit::Actor::dicom_node("GATEWAY", None, None);
        gateway.set_audit(Arc::new(crate::audit::context::AuditContext::new(sink, gateway_actor)));
    }
    let pipelines = PipelineRegistry::build(&cfg.frontend.scp, Arc::clone(&backend), Arc::clone(&gateway)).unwrap();
    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0).await.unwrap();
    let guard = gateway.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &cfg, &backend, None, &pipelines, guard, Admission::default()).await.unwrap();
    scu.join().unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
    store_calls.lock().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pipeline_ae_title_runs_the_script_and_the_main_one_does_not() {
    let stored = send_to("SCRIPTED").await;
    let summary: Vec<_> = stored.iter().map(|i| (i.sop_class_uid.as_str(), series_description(i))).collect();
    assert_eq!(summary, [
        (CT, "CHEST [GW]".to_string()),
        (SC, "association: 1".to_string()),
        (SC, "settled P1: 1".to_string()),
    ]);

    let plain = send_to("GATEWAY").await;
    assert_eq!(plain.len(), 1, "forwarded only");
    assert_eq!(series_description(&plain[0]), "CHEST", "unchanged");
}

/// What the script rewrote is an update by the pipeline; what it emitted
/// is created by the pipeline.
#[tokio::test(flavor = "multi_thread")]
async fn a_pipelines_rewrites_and_new_instances_are_audited() {
    use crate::audit::{AuditEvent, DataAction, EventKind};
    let (sink, mut rx) = crate::audit::AuditSink::channel(64);
    send_audited_to("SCRIPTED", Some(sink)).await;
    let events: Vec<AuditEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let accessed: Vec<(DataAction, String, u32)> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::InstancesAccessed { action, actor, studies, .. } => {
                Some((*action, actor.user_id.clone(), studies[0].sop_classes.values().sum()))
            }
            _ => None,
        })
        .collect();
    assert!(accessed.contains(&(DataAction::Update, "pipeline SCRIPTED".to_string(), 1)), "{accessed:?}");
    assert!(
        accessed.iter().any(|(action, who, _)| *action == DataAction::Create && who == "pipeline SCRIPTED"),
        "{accessed:?}"
    );
}
