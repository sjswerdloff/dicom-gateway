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
//! DICOM SCP TCP listener.

use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::{JoinError, JoinSet};
use tracing::{error, info, warn};

use crate::{
    backend::Backend,
    limits::PeerLimiter,
    config::Config,
    frontend_tls::{self, FrontendListener, ServerTls},
    pipeline::PipelineRegistry,
    tui::GatewayState,
};
use super::handler::{handle_connection, reject_connection, Admission};

/// Turn a connection away at the association limit and record it, so refusals
/// show up in the Performance tab and not only in the log.
fn refuse(
    stream: std::net::TcpStream,
    peer_addr: std::net::SocketAddr,
    gateway: &Arc<GatewayState>,
    backend: &Backend,
) {
    let meter = crate::perf::AssocMeter::start(
        Arc::clone(&gateway.perf),
        gateway.refused_scp_assoc_id(),
        peer_addr.to_string(),
        backend.label(),
    );
    tokio::task::spawn_blocking(move || reject_connection(stream, meter));
}

/// How often a shutdown that is waiting on open associations says so.
const DRAIN_PROGRESS_EVERY: Duration = Duration::from_secs(10);

pub async fn run(
    config: Config,
    backend: Arc<Backend>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    gateway: Arc<GatewayState>,
) -> Result<()> {
    let bind_addr = format!("{}:{}", config.frontend.scp.host, config.frontend.scp.port);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Cannot bind DICOM SCP to {}", bind_addr))?;
    serve(listener, config, backend, shutdown, gateway).await
}

/// Accept associations on `listener` until `shutdown` is set, then stop
/// accepting and wait for every association already admitted to end.
///
/// The wait is what lets a config-change restart (and the service's SCM
/// restart) happen without cutting a transfer short: each open association
/// ends the way it would have without a shutdown, by the peer's release or
/// abort, or by the idle timeout if the peer goes silent.
async fn serve(
    listener: TcpListener,
    config: Config,
    backend: Arc<Backend>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    gateway: Arc<GatewayState>,
) -> Result<()> {
    let bind_addr = listener
        .local_addr()
        .map_or_else(|_| format!("{}:{}", config.frontend.scp.host, config.frontend.scp.port), |a| a.to_string());

    // Build TLS config once, shared across all accepted connections.
    let tls_config = match frontend_tls::for_listener(&config.frontend, FrontendListener::Dimse)? {
        ServerTls::Enabled { config: tls, client_auth } => {
            info!(
                address = %bind_addr,
                ae_title = %config.frontend.scp.ae_title,
                client_auth = client_auth.as_str(),
                "DICOM SCP listening (TLS)"
            );
            Some(tls)
        }
        ServerTls::MaterialMissing => {
            warn!(
                address = %bind_addr,
                "DIMSE frontend TLS enabled but frontend.tls_cert/frontend.tls_key are missing; falling back to plain TCP"
            );
            info!(address = %bind_addr, ae_title = %config.frontend.scp.ae_title, "DICOM SCP listening");
            None
        }
        ServerTls::Disabled => {
            info!(address = %bind_addr, ae_title = %config.frontend.scp.ae_title, "DICOM SCP listening");
            None
        }
    };
    // Compiled before the first association, so a script that does not
    // compile stops the SCP rather than surfacing at the first instance.
    let pipelines = Arc::new(PipelineRegistry::build(
        &config.frontend.scp,
        Arc::clone(&backend),
        Arc::clone(&gateway),
    )?);
    let config = Arc::new(config);
    let semaphore = Arc::new(Semaphore::new(config.frontend.scp.max_associations));
    // Second, per-source-IP cap: the global semaphore bounds the process but
    // lets one caller take every slot, so a noisy AE could lock out all others.
    let peers = PeerLimiter::new(config.frontend.scp.peer_cap());
    let idle_timeout = config.frontend.scp.idle_timeout();
    info!(
        max_associations = config.frontend.scp.max_associations,
        per_peer = ?config.frontend.scp.peer_cap(),
        idle_timeout_secs = config.frontend.scp.idle_timeout_secs,
        "SCP admission limits"
    );

    // Every admitted association, so shutdown can wait for them. Finished
    // ones are reaped in the loop below, so the set holds only open ones.
    let mut associations = JoinSet::new();

    loop {
        tokio::select! {
            accept = listener.accept() => {
                match accept {
                    Ok((stream, peer_addr)) => {
                        info!(peer = %peer_addr, "New connection");

                        let std_stream = match stream.into_std() {
                            Ok(s) => s,
                            Err(e) => {
                                error!(peer = %peer_addr, error = %e, "Failed to convert stream");
                                continue;
                            }
                        };
                        if let Err(e) = std_stream.set_nonblocking(false) {
                            error!(peer = %peer_addr, error = %e, "Failed to set blocking mode");
                            continue;
                        }
                        // Before TLS, if any: the TLS stream writes through this socket.
                        crate::dimse::disable_nagle(&std_stream);
                        // Inactivity guard. A read timeout only fires while the
                        // gateway is actually waiting for peer data, so it never
                        // interrupts an active transfer — but it does reclaim the
                        // association slot from a peer that connects and goes
                        // silent, or that never sends A-ASSOCIATE-RQ at all.
                        if let Some(idle) = idle_timeout
                            && let Err(e) = std_stream.set_read_timeout(Some(idle)) {
                                warn!(peer = %peer_addr, error = %e,
                                      "Failed to set association idle timeout");
                            }

                        // Per-peer cap first: rejecting the over-eager caller here
                        // is what keeps slots available for everyone else.
                        let peer_slot = match peers.try_admit(peer_addr.ip()) {
                            Some(slot) => slot,
                            None => {
                                warn!(
                                    peer = %peer_addr,
                                    cap_now = peers.current_cap_for(peer_addr.ip()),
                                    "Per-peer association limit reached, sending A-ASSOCIATE-RJ"
                                );
                                refuse(std_stream, peer_addr, &gateway, &backend);
                                continue;
                            }
                        };

                        let permit = match Arc::clone(&semaphore).try_acquire_owned() {
                            Ok(p) => p,
                            Err(_) => {
                                warn!(
                                    peer = %peer_addr,
                                    max = config.frontend.scp.max_associations,
                                    "Max associations reached, sending A-ASSOCIATE-RJ"
                                );
                                refuse(std_stream, peer_addr, &gateway, &backend);
                                continue;
                            }
                        };

                        let config = Arc::clone(&config);
                        let backend = Arc::clone(&backend);
                        let pipelines = Arc::clone(&pipelines);
                        let tls = tls_config.clone();
                        let guard = gateway.register_scp_assoc(peer_addr.to_string());
                        let admission = Admission::new(permit, peer_slot);

                        associations.spawn(async move {
                            if let Err(e) = handle_connection(std_stream, &config, &backend, tls, &pipelines, guard, admission).await {
                                error!(peer = %peer_addr, error = %e, "Connection handler error");
                            }
                        });
                    }
                    Err(e) => {
                        error!(error = %e, "Accept error");
                    }
                }
            }
            Some(ended) = associations.join_next(), if !associations.is_empty() => {
                log_handler_end(ended);
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    info!("SCP received shutdown signal");
                    break;
                }
            }
        }
    }

    // Closed first, so nothing new is admitted while the open ones finish.
    drop(listener);
    drain(&mut associations, DRAIN_PROGRESS_EVERY).await;
    // Then what the associations started that outlives them: close hooks and
    // the instances pipelines emitted. Their senders were told it succeeded.
    wait_for_pipelines(&pipelines, DRAIN_PROGRESS_EVERY).await;

    info!("DICOM SCP stopped");
    Ok(())
}

/// Wait until every association in `associations` has ended, saying how many
/// remain every `progress_every`. There is no deadline: an active transfer is
/// allowed to finish, and a silent peer is ended by the idle timeout.
async fn drain(associations: &mut JoinSet<()>, progress_every: Duration) {
    if associations.is_empty() {
        return;
    }
    info!(
        open = associations.len(),
        "SCP no longer accepting; waiting for open associations to finish"
    );
    let mut progress = tokio::time::interval_at(tokio::time::Instant::now() + progress_every, progress_every);
    while !associations.is_empty() {
        tokio::select! {
            Some(ended) = associations.join_next() => log_handler_end(ended),
            _ = progress.tick() => {
                info!(open = associations.len(), "Still waiting for open associations to finish");
            }
        }
    }
    info!("All open associations have finished");
}

/// Wait until no pipeline has a close hook running or an emitted instance not
/// yet stored, saying how much remains every `progress_every`.
async fn wait_for_pipelines(pipelines: &PipelineRegistry, progress_every: Duration) {
    if pipelines.pending() == 0 {
        return;
    }
    info!(pending = pipelines.pending(), "Waiting for pipeline close hooks and emitted instances");
    let idle = pipelines.wait_idle();
    tokio::pin!(idle);
    let mut progress = tokio::time::interval_at(tokio::time::Instant::now() + progress_every, progress_every);
    loop {
        tokio::select! {
            () = &mut idle => break,
            _ = progress.tick() => {
                info!(pending = pipelines.pending(), "Still waiting for pipeline work to finish");
            }
        }
    }
    info!("Pipeline work has finished");
}

/// A handler that returned has already logged its own error; only a panic or
/// a cancellation is left to report here.
fn log_handler_end(ended: Result<(), JoinError>) {
    if let Err(e) = ended {
        error!(error = %e, "Association handler did not finish normally");
    }
}

#[cfg(test)]
mod tests {
    //! Shutdown while associations are open (#21). The states an association
    //! can be in when shutdown arrives: none open; mid-association with more
    //! to send; connected but silent. Each must end with `serve` returning,
    //! and only the first may return before the association ends.
    use super::{drain, serve};
    use crate::config::Config;
    use crate::dimse::scp::handler::tests::{scu_cfg, test_backend, test_gateway};
    use crate::dimse::scu::client::{establish_association_cstore, IMPLICIT_VR_LE};
    use crate::dimse::scu::cstore::{execute_cstore, find_pc_for_abstract_syntax};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;
    use tokio::task::JoinSet;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn config(toml_text: &str) -> Config {
        toml::from_str(toml_text).expect("test config parses")
    }

    #[tokio::test]
    async fn drain_of_nothing_returns_at_once() {
        let mut none = JoinSet::new();
        tokio::time::timeout(Duration::from_millis(100), drain(&mut none, Duration::from_secs(10)))
            .await
            .expect("an empty drain does not wait");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_with_nothing_open_stops_at_once() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve(listener, config(""), Arc::new(backend), stop_rx, test_gateway()));

        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("serve returned")
            .unwrap()
            .unwrap();
    }

    /// The case Stuart asked for: shutdown arrives between instances of a
    /// transfer. The rest of the transfer is stored, the release is answered,
    /// and only then does `serve` return. A new connection is refused meanwhile.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_mid_association_lets_the_transfer_finish() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve(listener, config(""), Arc::new(backend), stop_rx, test_gateway()));

        let (first_stored, wait_first) = mpsc::channel();
        let (go_on, wait_go) = mpsc::channel::<()>();
        let scu = std::thread::spawn(move || {
            let sop_class = CT_STORAGE.to_string();
            let mut assoc = establish_association_cstore(
                &scu_cfg(addr.port()),
                &[(sop_class.clone(), IMPLICIT_VR_LE.to_string())],
                None,
            )
            .unwrap();
            let pc_id = find_pc_for_abstract_syntax(&assoc, &sop_class).unwrap();
            execute_cstore(&mut assoc, pc_id, &sop_class, "1.2.3.1", vec![0u8; 4].into(), 1, None).unwrap();
            first_stored.send(()).unwrap();
            wait_go.recv().unwrap();
            for (i, sop) in ["1.2.3.2", "1.2.3.3"].into_iter().enumerate() {
                execute_cstore(&mut assoc, pc_id, &sop_class, sop, vec![0u8; 4].into(), i as u16 + 2, None)
                    .unwrap();
            }
            crate::test_support::release_ok(assoc.release());
        });

        tokio::task::spawn_blocking(move || wait_first.recv().unwrap()).await.unwrap();
        stop.send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!server.is_finished(), "serve must wait for the open association");
        assert!(
            std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).is_err(),
            "nothing new is accepted once shutdown has begun"
        );

        go_on.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("serve returned once the association was released")
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || scu.join()).await.unwrap().expect("SCU saw every response and the release");

        let stored: Vec<String> =
            store_calls.lock().unwrap().iter().map(|c| c.sop_instance_uid.clone()).collect();
        assert_eq!(stored, ["1.2.3.1", "1.2.3.2", "1.2.3.3"]);
    }

    /// A peer that connects and says nothing holds shutdown only until the
    /// idle timeout, so the drain needs no deadline of its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_with_a_silent_peer_ends_at_the_idle_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let cfg = config("[frontend.scp]\nidle_timeout_secs = 1\n");
        let server = tokio::spawn(serve(listener, cfg, Arc::new(backend), stop_rx, test_gateway()));

        let silent = std::net::TcpStream::connect(addr).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = Instant::now();
        stop.send(true).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!server.is_finished(), "serve waits for the silent peer too");

        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("the idle timeout ended the silent association")
            .unwrap()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "ended by the 1 s idle timeout, not something slower");
        drop(silent);
    }

    /// An instance a close hook emits is stored before `serve` returns, so
    /// a restart does not lose it after the sender saw a clean release.
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_waits_for_what_a_close_hook_emits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("hooks.rhai"),
            r#"
            fn on_association_closed(ctx) {
                let ds = new_dataset();
                ds.set("SOPClassUID", "1.2.840.10008.5.1.4.1.1.7");
                ds.set("SOPInstanceUID", "1.2.3.90");
                ds.set("StudyInstanceUID", "1.2.3");
                ctx.emit(ds);
            }
            "#,
        )
        .unwrap();
        let mut cfg = config("");
        cfg.frontend.scp.pipelines = vec![crate::config::PipelineConfig {
            ae_title: "SCRIPTED".to_string(),
            script: dir.path().join("hooks.rhai"),
            files: None,
            params: Default::default(),
        }];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (backend, store_calls) = test_backend(true, vec![], false, vec![]);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve(listener, cfg, Arc::new(backend), stop_rx, test_gateway()));

        let (established, wait_established) = mpsc::channel();
        let (go_on, wait_go) = mpsc::channel::<()>();
        let scu = std::thread::spawn(move || {
            let mut scu = scu_cfg(addr.port());
            scu.called_ae_title = "SCRIPTED".to_string();
            let assoc = establish_association_cstore(&scu, &[(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())], None)
                .unwrap();
            established.send(()).unwrap();
            wait_go.recv().unwrap();
            crate::test_support::release_ok(assoc.release());
        });

        tokio::task::spawn_blocking(move || wait_established.recv().unwrap()).await.unwrap();
        stop.send(true).unwrap();
        go_on.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("serve returned")
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || scu.join()).await.unwrap().unwrap();

        // No sleep: whatever was emitted must already be stored.
        let stored: Vec<String> = store_calls.lock().unwrap().iter().map(|c| c.sop_instance_uid.clone()).collect();
        assert_eq!(stored, ["1.2.3.90"]);
    }

    /// The same after the association is established: dicom-ul's establish()
    /// replaces the socket's read timeout, so the idle timeout must be passed
    /// to it as an association option (Cora's reproduction on #23).
    #[tokio::test(flavor = "multi_thread")]
    async fn shutdown_with_an_established_silent_association_ends_at_the_idle_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let cfg = config("[frontend.scp]\nidle_timeout_secs = 1\n");
        let server = tokio::spawn(serve(listener, cfg, Arc::new(backend), stop_rx, test_gateway()));

        let (established, wait_established) = mpsc::channel();
        let (finished, wait_finished) = mpsc::channel::<()>();
        let scu = std::thread::spawn(move || {
            let assoc = establish_association_cstore(
                &scu_cfg(addr.port()),
                &[(CT_STORAGE.to_string(), IMPLICIT_VR_LE.to_string())],
                None,
            )
            .unwrap();
            established.send(()).unwrap();
            // Hold the association open and say nothing until the test is done.
            let _ = wait_finished.recv();
            drop(assoc);
        });

        tokio::task::spawn_blocking(move || wait_established.recv().unwrap()).await.unwrap();
        let started = Instant::now();
        stop.send(true).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(10), server).await;
        finished.send(()).unwrap();
        scu.join().unwrap();
        ended.expect("the idle timeout ended the established association").unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(5), "ended by the 1 s idle timeout, not something slower");
    }
}
