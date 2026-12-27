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
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::{self, JoinError, JoinSet};
use tokio::time::Instant;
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
    let mut associations = Associations::default();
    let wait_limit = config.frontend.scp.shutdown_wait_limit();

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
                        // The same bound on writes, for a peer that stops reading
                        // (an A-ASSOCIATE-RJ to a refused caller included, #24).
                        if let Some(idle) = idle_timeout
                            && let Err(e) = std_stream.set_read_timeout(Some(idle))
                                .and_then(|()| std_stream.set_write_timeout(Some(idle))) {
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
                        // A second handle on the socket, so shutdown can close an
                        // association still open when the wait limit is reached.
                        let closer = std_stream.try_clone()
                            .inspect_err(|e| warn!(peer = %peer_addr, error = %e,
                                "Cannot keep a handle to close this association at the shutdown wait limit"))
                            .ok();

                        associations.spawn(closer, async move {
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
            Some(ended) = associations.set.join_next_with_id(), if !associations.set.is_empty() => {
                associations.reap(ended);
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
    // One limit for the whole wait, associations and pipeline work together.
    let deadline = wait_limit.map(|limit| Instant::now() + limit);
    drain(&mut associations, DRAIN_PROGRESS_EVERY, deadline).await;
    // Then what the associations started that outlives them: close hooks and
    // the instances pipelines emitted. Their senders were told it succeeded.
    wait_for_pipelines(&pipelines, DRAIN_PROGRESS_EVERY, deadline).await;

    info!("DICOM SCP stopped");
    Ok(())
}

/// How long closed associations get to end once their sockets are shut down
/// at the wait limit. A handler blocked on something other than its socket
/// (a backend call, say) is then left to the process exit.
const AFTER_CLOSE_GRACE: Duration = Duration::from_secs(5);

/// The open associations: their handler tasks, and a second handle on each
/// one's socket so shutdown can close it.
#[derive(Default)]
struct Associations {
    set: JoinSet<()>,
    sockets: HashMap<task::Id, std::net::TcpStream>,
}

impl Associations {
    fn spawn(&mut self, socket: Option<std::net::TcpStream>, handler: impl Future<Output = ()> + Send + 'static) {
        let id = self.set.spawn(handler).id();
        if let Some(socket) = socket {
            self.sockets.insert(id, socket);
        }
    }

    fn len(&self) -> usize {
        self.set.len()
    }

    fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    /// Forget an ended association. A handler that returned has already
    /// logged its own error; only a panic or a cancellation is left to report.
    fn reap(&mut self, ended: Result<(task::Id, ()), JoinError>) {
        let id = match ended {
            Ok((id, ())) => id,
            Err(e) => {
                error!(error = %e, "Association handler did not finish normally");
                e.id()
            }
        };
        self.sockets.remove(&id);
    }

    /// Shut down the socket of every association still open. The read or write
    /// its handler is blocked in, or its next one, fails, and it aborts the
    /// association and returns.
    fn close_all(&mut self) {
        for socket in self.sockets.values() {
            let _ = socket.shutdown(std::net::Shutdown::Both);
            #[cfg(windows)]
            cancel_blocked_io(socket);
        }
    }
}

/// End the read or write another thread is blocked in on `socket`. On Windows
/// `shutdown` affects only calls made after it; one already waiting stays
/// blocked until the peer acts. Call it after `shutdown`, so the thread cannot
/// block again.
#[cfg(windows)]
fn cancel_blocked_io(socket: &std::net::TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::{Foundation::ERROR_NOT_FOUND, System::IO::CancelIoEx};
    // SAFETY: the handle is open for as long as `socket` is borrowed, and a
    // null OVERLAPPED asks for all of its pending I/O.
    let cancelled = unsafe { CancelIoEx(socket.as_raw_socket() as _, std::ptr::null()) };
    if cancelled == 0 {
        let e = std::io::Error::last_os_error();
        // Nothing was pending: the handler is not blocked on its socket.
        if e.raw_os_error() != Some(ERROR_NOT_FOUND as i32) {
            warn!(error = %e, "Cannot cancel the pending I/O of an association at the shutdown wait limit");
        }
    }
}

/// Wait until every association has ended, saying how many remain every
/// `progress_every`. An active transfer is allowed to finish and a silent
/// peer is ended by the idle timeout. At `deadline`, if there is one, the
/// associations still open are closed.
async fn drain(associations: &mut Associations, progress_every: Duration, deadline: Option<Instant>) {
    if associations.is_empty() {
        return;
    }
    info!(
        open = associations.len(),
        wait_limit_secs = ?deadline.map(|d| d.saturating_duration_since(Instant::now()).as_secs()),
        "SCP no longer accepting; waiting for open associations to finish"
    );
    let mut progress = tokio::time::interval_at(Instant::now() + progress_every, progress_every);
    let mut limit = deadline;
    while !associations.is_empty() {
        tokio::select! {
            Some(ended) = associations.set.join_next_with_id() => associations.reap(ended),
            _ = progress.tick() => {
                info!(open = associations.len(), "Still waiting for open associations to finish");
            }
            () = sleep_until_or_never(limit) => {
                if deadline == limit {
                    warn!(open = associations.len(),
                          "Shutdown wait limit reached (shutdown_wait_limit_secs); closing the associations still open");
                    associations.close_all();
                    limit = Some(Instant::now() + AFTER_CLOSE_GRACE);
                } else {
                    warn!(open = associations.len(),
                          "Associations still running after their sockets were closed; not waiting for them");
                    return;
                }
            }
        }
    }
    info!("All open associations have finished");
}

/// Wait until no pipeline has a close hook running or an emitted instance not
/// yet stored, saying how much remains every `progress_every`, or until
/// `deadline`.
async fn wait_for_pipelines(pipelines: &PipelineRegistry, progress_every: Duration, deadline: Option<Instant>) {
    if pipelines.pending() == 0 {
        return;
    }
    info!(pending = pipelines.pending(), "Waiting for pipeline close hooks and emitted instances");
    let idle = pipelines.wait_idle();
    tokio::pin!(idle);
    let mut progress = tokio::time::interval_at(Instant::now() + progress_every, progress_every);
    loop {
        tokio::select! {
            () = &mut idle => break,
            _ = progress.tick() => {
                info!(pending = pipelines.pending(), "Still waiting for pipeline work to finish");
            }
            () = sleep_until_or_never(deadline) => {
                warn!(pending = pipelines.pending(),
                      "Shutdown wait limit reached (shutdown_wait_limit_secs); not waiting for the rest of the pipeline work");
                return;
            }
        }
    }
    info!("Pipeline work has finished");
}

async fn sleep_until_or_never(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    //! Shutdown while associations are open (#21). The states an association
    //! can be in when shutdown arrives: none open; mid-association with more
    //! to send; connected but silent. Each must end with `serve` returning,
    //! and only the first may return before the association ends.
    use super::{drain, serve, Associations};
    use crate::config::Config;
    use crate::dimse::scp::handler::tests::{scu_cfg, test_backend, test_gateway};
    use crate::dimse::scu::client::{establish_association_cstore, IMPLICIT_VR_LE};
    use crate::dimse::scu::cstore::{execute_cstore, find_pc_for_abstract_syntax};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};
    use tokio::net::TcpListener;

    const CT_STORAGE: &str = "1.2.840.10008.5.1.4.1.1.2";

    fn config(toml_text: &str) -> Config {
        toml::from_str(toml_text).expect("test config parses")
    }

    #[tokio::test]
    async fn drain_of_nothing_returns_at_once() {
        let mut none = Associations::default();
        tokio::time::timeout(Duration::from_millis(100), drain(&mut none, Duration::from_secs(10), None))
            .await
            .expect("an empty drain does not wait");
    }

    /// Start `serve` with `toml_text`, open an association and hold it
    /// silent, then shut down. How long `serve` took to return, or `None`
    /// if it was still waiting after `give_up`.
    async fn shutdown_with_a_held_association(toml_text: &str, give_up: Duration) -> Option<Duration> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (backend, _) = test_backend(true, vec![], false, vec![]);
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(serve(listener, config(toml_text), Arc::new(backend), stop_rx, test_gateway()));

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
            let _ = wait_finished.recv();
            drop(assoc);
        });
        tokio::task::spawn_blocking(move || wait_established.recv().unwrap()).await.unwrap();

        let started = Instant::now();
        stop.send(true).unwrap();
        let ended = match tokio::time::timeout(give_up, server).await {
            Ok(joined) => {
                joined.unwrap().unwrap();
                Some(started.elapsed())
            }
            Err(_) => None,
        };
        finished.send(()).unwrap();
        scu.join().unwrap();
        ended
    }

    /// The wait limit closes an association that would otherwise hold a
    /// shutdown for good (the idle timeout is off here, so nothing else would).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_shutdown_wait_limit_closes_associations_still_open() {
        let took = shutdown_with_a_held_association(
            "[frontend.scp]\nidle_timeout_secs = 0\nshutdown_wait_limit = true\nshutdown_wait_limit_secs = 1\n",
            Duration::from_secs(10),
        )
        .await
        .expect("serve returned once the limit closed the association");
        assert!(took >= Duration::from_millis(900), "not before the limit: {took:?}");
        assert!(took < Duration::from_secs(4), "soon after the 1 s limit: {took:?}");
    }

    /// With the limit off, the same association holds the shutdown.
    #[tokio::test(flavor = "multi_thread")]
    async fn with_the_limit_off_shutdown_waits_for_the_association() {
        let took = shutdown_with_a_held_association(
            "[frontend.scp]\nidle_timeout_secs = 0\nshutdown_wait_limit = false\nshutdown_wait_limit_secs = 1\n",
            Duration::from_secs(3),
        )
        .await;
        assert_eq!(took, None, "still waiting 3 s after shutdown, past the 1 s that the switched-off limit names");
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
