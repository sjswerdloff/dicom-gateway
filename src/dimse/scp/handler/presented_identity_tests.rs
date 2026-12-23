use std::net::TcpListener;

use dicom_ul::association::server::ServerAssociationOptions;

use crate::dimse::auth::GatewayAccessControl;
use crate::dimse::scu::client::establish_association_echo;
use crate::dimse::VERIFICATION_SOP_CLASS;

// The established association's `user_variables()` are the gateway's own
// A-ASSOCIATE-AC items, so a token read from there was always `None`.
#[test]
fn a_presented_jwt_is_available_after_establishment() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        let assoc =
            establish_association_echo(&super::tests::scu_cfg(port), Some("aaa.bbb.ccc")).unwrap();
        let _ = assoc.release();
    });

    let (socket, _) = listener.accept().unwrap();
    let access = GatewayAccessControl::new(None);
    let presented = access.presented_identity();
    let assoc = ServerAssociationOptions::new()
        .ae_access_control(access)
        .with_abstract_syntax(VERIFICATION_SOP_CLASS)
        .establish(socket)
        .unwrap();

    assert_eq!(presented.jwt().as_deref(), Some("aaa.bbb.ccc"));
    let details = super::association_details(&assoc, false, &presented);
    assert_eq!(details.user_identity, Some("JWT"));
    drop(assoc);
    let _ = scu.join();
}

/// Try one association calling as `TEST-SCU` with a token issued to
/// `token_for`; whether the gateway accepted it.
fn associate(token_for: &str, bind_identity: bool) -> (bool, Option<String>) {
    let (accepted, subject, _) = associate_recording(token_for, bind_identity);
    (accepted, subject)
}

/// [`associate`], plus the refusal the access check recorded for the
/// audit trail.
fn associate_recording(token_for: &str, bind_identity: bool) -> (bool, Option<String>, Option<(String, String)>) {
    use crate::config::{AuthConfig, ClientAuthConfig};
    let key = crate::auth::generate_secret_key();
    let token = crate::auth::generate_token(&key, token_for, None).unwrap();
    let auth = AuthConfig {
        secret_key: key,
        clients: vec![ClientAuthConfig {
            ae_title: token_for.to_string(),
            token_hash: crate::auth::hash_token(&token),
            ..Default::default()
        }],
        bind_identity,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let scu = std::thread::spawn(move || {
        if let Ok(assoc) = establish_association_echo(&super::tests::scu_cfg(port), Some(&token)) {
            let _ = assoc.release();
        }
    });
    let (socket, _) = listener.accept().unwrap();
    let access = GatewayAccessControl::new(Some(std::sync::Arc::new(auth)));
    let presented = access.presented_identity();
    let accepted = ServerAssociationOptions::new()
        .ae_access_control(access)
        .with_abstract_syntax(VERIFICATION_SOP_CLASS)
        .establish(socket)
        .is_ok();
    let _ = scu.join();
    (accepted, presented.subject(), presented.refusal())
}

#[test]
fn a_refused_association_says_why_for_the_audit_trail() {
    let (accepted, _, refusal) = associate_recording("CT1", true);
    assert!(!accepted);
    let (calling, reason) = refusal.expect("refusal recorded");
    assert_eq!(calling, "TEST-SCU");
    assert!(reason.contains("not the one the token was issued for"), "{reason}");
    assert_eq!(associate_recording("TEST-SCU", true).2, None, "an accepted association records none");
}

#[test]
fn a_token_opens_associations_only_for_its_own_ae_title() {
    assert_eq!(associate("TEST-SCU", true), (true, Some("TEST-SCU".to_string())));
    assert_eq!(associate("CT1", true), (false, None), "TEST-SCU calling with CT1's token");
}

#[test]
fn without_binding_any_registered_token_is_accepted() {
    assert_eq!(associate("CT1", false), (true, Some("CT1".to_string())));
}
