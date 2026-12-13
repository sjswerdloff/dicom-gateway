//! Test helpers shared across the binary's test modules.

/// Release an association in a test, accepting exactly what production accepts.
///
/// On macOS the test SCP often closes its socket after sending A-RELEASE-RP but before
/// the client closes, and `release()` then fails in `Error::Close` with ENOTCONN. That
/// release completed, so it passes; production counts it the same way
/// (`push::release_completed`). A send or receive failing before the RP is a release
/// that did not complete, and fails the test (rust-dicom-broker #5).
pub(crate) fn release_ok(result: Result<(), dicom_ul::association::Error>) {
    if crate::push::release_completed(&result) {
        if result.is_err() {
            // Counted in CI logs: how often the macOS release race fires.
            eprintln!("[test_support] release: peer had already closed after A-RELEASE-RP (ENOTCONN), accepted");
        }
        return;
    }
    if let Err(err) = result {
        panic!("release: {err:?}");
    }
}
