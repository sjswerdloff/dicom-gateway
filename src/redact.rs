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
//! Keeps patient data out of the log and out of error messages.
//!
//! A DICOMweb search carries patient names, IDs and birth dates as query
//! parameters, and a FHIR path carries the patient's ID. Every place that logs
//! a request, inbound or outbound, goes through here: parameter names stay
//! visible, values only where they cannot describe a patient. The admin UI's
//! Associations and Performance tabs follow the same list.

use std::fmt::Write as _;

use axum::http::{Request, Uri};
use dicom_core::Tag;

/// Query parameters whose values are shown. Anything else can be a patient's
/// name, ID or birth date; its name is listed, its value not.
const QUERY_VALUES: &[&str] = &[
    // QIDO-RS and WADO-RS
    "limit", "offset", "includefield", "fuzzymatching", "accept", "charset",
    "Modality", "00080060", "ModalitiesInStudy", "00080061",
    "StudyInstanceUID", "0020000D", "SeriesInstanceUID", "0020000E",
    "SOPInstanceUID", "00080018", "SOPClassUID", "00080016",
    // changes feed
    "since", "level",
    // FHIR
    "_include", "_count", "_format", "_summary", "modality", "study",
];

/// Whether a query parameter's value may be shown.
pub(crate) fn query_value_shown(name: &str) -> bool {
    QUERY_VALUES.iter().any(|allowed| allowed.eq_ignore_ascii_case(name))
}

/// Decoded query parameters as one line.
pub(crate) fn query_pairs(query: &[(String, String)]) -> String {
    query
        .iter()
        .map(|(name, value)| {
            if query_value_shown(name) { format!("{name}={value}") } else { name.clone() }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// A query string as it came over the wire. What is shown keeps its percent
/// encoding, so nothing in it can break a log line.
pub(crate) fn raw_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            let name = pair.split('=').next().unwrap_or_default();
            if query_value_shown(name) { pair } else { name }
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// C-FIND / QIDO-RS matching keys as one line.
pub(crate) fn filters(filters: &[(Tag, String)]) -> String {
    let pairs: Vec<_> = filters
        .iter()
        .map(|(tag, value)| (format!("{:04X}{:04X}", tag.group(), tag.element()), value.clone()))
        .collect();
    query_pairs(&pairs)
}

/// A request path without the patient ID a FHIR `Patient/{id}` holds: the
/// gateway derives that ID from the DICOM Patient ID.
pub(crate) fn path(path: &str) -> String {
    let mut after_patient = false;
    path.split('/')
        .map(|segment| {
            let hide = after_patient && !segment.is_empty();
            after_patient = segment == "Patient";
            if hide { "…" } else { segment }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The path and query of an inbound request.
pub(crate) fn uri(uri: &Uri) -> String {
    let mut shown = path(uri.path());
    if let Some(query) = uri.query() {
        let _ = write!(shown, "?{}", raw_query(query));
    }
    shown
}

/// The address of an outbound request.
pub(crate) fn url(url: &reqwest::Url) -> String {
    let query = url.query().map(raw_query);
    let mut shown = url.clone();
    shown.set_query(query.as_deref());
    // A `user:password@` in a configured base URL.
    let _ = shown.set_password(None);
    shown.into()
}

/// The span `TraceLayer` opens for a request. Its default one carries the
/// whole URI, which the log prints in front of every line inside the span.
pub(crate) fn request_span<B>(request: &Request<B>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        uri = %uri(request.uri()),
        version = ?request.version(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_are_redacted() {
        let query = [
            ("00100010".to_string(), "Doe^John".to_string()),
            ("limit".to_string(), "10".to_string()),
            ("includefield".to_string(), "00081030".to_string()),
        ];
        assert_eq!(query_pairs(&query), "00100010&limit=10&includefield=00081030");
        assert_eq!(raw_query("PatientName=Doe%5EJohn&limit=10&x"), "PatientName&limit=10&x");
    }

    #[test]
    fn an_encoded_parameter_name_does_not_show_its_value() {
        assert_eq!(raw_query("Patient%4Eame=Doe"), "Patient%4Eame");
    }

    #[test]
    fn filters_show_uids_but_no_patient() {
        let keys = [
            (Tag(0x0010, 0x0020), "P001".to_string()),
            (Tag(0x0020, 0x000D), "1.2.3".to_string()),
        ];
        assert_eq!(filters(&keys), "00100020&0020000D=1.2.3");
    }

    #[test]
    fn uris_and_urls_lose_patient_values_only() {
        let inbound: Uri = "/dicomweb/studies?PatientID=P001&limit=5".parse().unwrap();
        assert_eq!(uri(&inbound), "/dicomweb/studies?PatientID&limit=5");
        let fhir: Uri = "/fhir/Patient/P001".parse().unwrap();
        assert_eq!(uri(&fhir), "/fhir/Patient/…");
        assert_eq!(path("/fhir/Patient"), "/fhir/Patient");

        let outbound = reqwest::Url::parse("https://u:secret@pacs/dw/studies?00100020=P001&limit=5").unwrap();
        assert_eq!(url(&outbound), "https://u@pacs/dw/studies?00100020&limit=5");
    }
}
