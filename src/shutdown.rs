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
//! How a stop or restart ends the process: whether to restart, and how long the
//! runtime gets.

use std::sync::atomic::{AtomicBool, Ordering};

/// How long a stop gives tasks still on the runtime, once the frontends have
/// returned, before the process exits without them (#27).
pub(crate) const RUNTIME_SHUTDOWN_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

/// End the runtime without waiting forever. `Runtime`'s `Drop` waits for every
/// task, including an association handler that the shutdown wait limit gave
/// up on (one stuck in dicom-ul's `accept_tls`, #11), and a stop would then
/// never exit.
pub(crate) fn shut_down_runtime(rt: tokio::runtime::Runtime) {
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_LIMIT);
}

/// Whether a shutdown should end in a restart: a watcher asked for one and no
/// stop was asked for. A stop that arrives while a restart is draining, or in
/// the watcher's pause before it signals, ends the process instead.
pub(crate) fn restart_wanted(restart_requested: &AtomicBool, stop_requested: &AtomicBool) -> bool {
    restart_requested.load(Ordering::SeqCst) && !stop_requested.load(Ordering::SeqCst)
}

#[cfg(test)]
mod restart_tests {
    use super::restart_wanted;
    use std::sync::atomic::AtomicBool;

    /// A stop wins over a restart, whichever came first (#23 review).
    #[test]
    fn a_restart_happens_only_when_asked_for_and_no_stop_was() {
        for (restart, stop, expected) in [(false, false, false), (true, false, true), (false, true, false), (true, true, false)] {
            assert_eq!(
                restart_wanted(&AtomicBool::new(restart), &AtomicBool::new(stop)),
                expected,
                "restart={restart} stop={stop}"
            );
        }
    }
}

#[cfg(test)]
mod runtime_shutdown_tests {
    use super::{shut_down_runtime, RUNTIME_SHUTDOWN_LIMIT};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    /// A task that never returns (here, blocked in `block_in_place`, as a
    /// handler stuck in dicom-ul's accept_tls is) does not hold the runtime's
    /// shutdown past the limit (#27).
    #[test]
    fn a_stuck_task_does_not_hold_the_runtime_shutdown() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let (started, wait_started) = mpsc::channel();
        let held = Arc::clone(&release);
        rt.spawn(async move {
            tokio::task::block_in_place(|| {
                started.send(()).unwrap();
                while !held.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
        });
        wait_started.recv().unwrap();

        let (done, wait_done) = mpsc::channel();
        let begun = Instant::now();
        std::thread::spawn(move || {
            shut_down_runtime(rt);
            let _ = done.send(());
        });
        let returned = wait_done.recv_timeout(RUNTIME_SHUTDOWN_LIMIT + Duration::from_secs(5));
        release.store(true, Ordering::SeqCst);
        returned.expect("shut_down_runtime returned with a task still stuck");
        assert!(begun.elapsed() >= RUNTIME_SHUTDOWN_LIMIT - Duration::from_millis(100), "it waited for the limit first");
    }
}
