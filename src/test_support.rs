//! Test helpers shared across the binary's test modules.

/// Release an association in a test, accepting only the peer having closed first.
///
/// On macOS the test SCP often closes its socket before the client's A-RELEASE
/// completes, and `release()` then fails with ENOTCONN ("Socket is not connected").
/// Linux and Windows do not report it, so upstream CI never sees it. Any other
/// error still fails the test.
pub(crate) fn release_ok<E: std::error::Error + 'static>(result: Result<(), E>) {
    let Err(err) = result else { return };
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(e) = source {
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::NotConnected {
                // Counted in CI logs: how often the macOS release race fires.
                eprintln!("[test_support] release: peer had already closed (ENOTCONN), accepted");
                return;
            }
        }
        source = e.source();
    }
    panic!("release: {err:?}");
}
