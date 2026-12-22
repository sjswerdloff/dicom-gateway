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
//! The Backend sub-tabs of the configuration form: where this gateway sends what it accepts.

use super::*;

pub(super) fn backend_mode(d: &ConfigDraft) -> Section {
    Section {
        key: "backend.mode",
        group: Group::Backend,
        title: "Mode",
        reason: "",
        when: &[],
        note: "Where this gateway sends what it accepts.",
        fields: vec![
            select("backend.mode", "Mode", BACKEND_MODES, d.backend.mode, ""),
        ],
        subsection: None,
    }
}

pub(super) fn apply_backend_mode(d: &mut ConfigDraft, f: &Submitted) {
    f.index("backend.mode", BACKEND_MODES, &mut d.backend.mode);
}

pub(super) fn backend_dimse(d: &ConfigDraft) -> Section {
    Section {
        key: "backend.dimse",
        group: Group::Backend,
        title: "DIMSE Backend",
        reason: "Only when the Backend Mode is “dimse”",
        when: DIMSE_BACKEND,
        note: "Used when the Backend Mode is \"dimse\".",
        fields: vec![
            text("dimse_client.host", "Host", &d.dimse_client.host, ""),
            number("dimse_client.port", "Port", &d.dimse_client.port, ""),
            text("dimse_client.calling_aet", "Calling AE title", &d.dimse_client.calling_aet, ""),
            text("dimse_client.called_aet", "Called AE title", &d.dimse_client.called_aet, ""),
            number("dimse_client.max_connections", "Max connections", &d.dimse_client.max_connections, ""),
            number("dimse_client.acquire_timeout_secs", "Acquire timeout",
                &d.dimse_client.acquire_timeout_secs, "seconds"),
            number("dimse_client.max_pdu", "Max PDU length", &d.dimse_client.max_pdu, "bytes"),
            number("dimse_client.parallel_retrieve_threshold", "Parallel retrieve from",
                &d.dimse_client.parallel_retrieve_threshold, "instances (0 = never)"),
            number("dimse_client.retrieve_associations", "Retrieve associations",
                &d.dimse_client.retrieve_associations, ""),
            number("dimse_client.idle_association_secs", "Keep idle associations",
                &d.dimse_client.idle_association_secs, "seconds, C-FIND/C-ECHO (0 = never)"),
            select("dimse_client.retrieve_method", "Retrieve method", RETRIEVE_METHODS,
                d.dimse_client.retrieve_method, ""),
            text("dimse_client.move_aet", "C-MOVE destination AE", &d.dimse_client.move_aet, "")
                .when(&[Clause::SelectIn("backend.mode", &[2]), Clause::SelectIn("dimse_client.retrieve_method", &[1])]),
            number("dimse_client.move_port", "C-MOVE listen port", &d.dimse_client.move_port, "")
                .when(&[Clause::SelectIn("backend.mode", &[2]), Clause::SelectIn("dimse_client.retrieve_method", &[1])]),
            list("dimse_client.extra_sop_classes", "Extra SOP classes", &d.dimse_client.extra_sop_classes,
                "one UID per line — private storage classes to propose besides the built-in set"),
        ].into_iter().chain(retrieve_cache_fields(
            ["dimse_client.retrieve_cache", "dimse_client.retrieve_cache_max_bytes",
             "dimse_client.retrieve_cache_idle_secs", "dimse_client.retrieve_cache_max_age_secs"],
            &d.dimse_client.cache, DIMSE_BACKEND, DIMSE_BACKEND_CACHE,
        )).chain([
            secret("dimse_client.auth_token", "Bearer token", &d.dimse_client.auth_token,
                "presented when a client cannot authenticate itself; can be replaced at runtime via the admin API \
                 ([admin] allow_token_api) — a runtime token is not shown here and is lost on restart"),
            boolean("dimse_client.use_tls", "Use TLS", d.dimse_client.use_tls, ""),
            text("dimse_client.tls_server_name", "Server name", &d.dimse_client.tls_server_name, "").when(DIMSE_BACKEND_TLS),
            path("dimse_client.tls_ca_cert", "CA certificate", &d.dimse_client.tls_ca_cert, "").when(DIMSE_BACKEND_TLS),
            path("dimse_client.tls_client_cert", "Client certificate", &d.dimse_client.tls_client_cert, "").when(DIMSE_BACKEND_TLS),
            path("dimse_client.tls_client_key", "Client key", &d.dimse_client.tls_client_key, "").when(DIMSE_BACKEND_TLS),
        ]).collect(),
        subsection: Some(Subsection {
            title: "Services",
            note: "The gateway never asks the PACS for an unticked service; an operation \
                   that needs one fails.",
            fields: service_fields(&DIMSE_BACKEND_SERVICE_FIELDS, &DimseService::ALL,
                DimseService::id, DimseService::label, &d.dimse_client.services),
        }),
    }
}

pub(super) fn apply_backend_dimse(d: &mut ConfigDraft, f: &Submitted) {
    f.text("dimse_client.host", &mut d.dimse_client.host);
    f.text("dimse_client.port", &mut d.dimse_client.port);
    f.text("dimse_client.calling_aet", &mut d.dimse_client.calling_aet);
    f.text("dimse_client.called_aet", &mut d.dimse_client.called_aet);
    f.text("dimse_client.max_connections", &mut d.dimse_client.max_connections);
    f.text("dimse_client.acquire_timeout_secs", &mut d.dimse_client.acquire_timeout_secs);
    f.text("dimse_client.max_pdu", &mut d.dimse_client.max_pdu);
    f.text("dimse_client.parallel_retrieve_threshold", &mut d.dimse_client.parallel_retrieve_threshold);
    f.text("dimse_client.retrieve_associations", &mut d.dimse_client.retrieve_associations);
    f.text("dimse_client.idle_association_secs", &mut d.dimse_client.idle_association_secs);
    f.text("dimse_client.move_aet", &mut d.dimse_client.move_aet);
    f.text("dimse_client.move_port", &mut d.dimse_client.move_port);
    f.text("dimse_client.auth_token", &mut d.dimse_client.auth_token);
    f.text("dimse_client.extra_sop_classes", &mut d.dimse_client.extra_sop_classes);
    d.dimse_client.cache.retrieve_cache = f.checked("dimse_client.retrieve_cache");
    f.text("dimse_client.retrieve_cache_max_bytes", &mut d.dimse_client.cache.retrieve_cache_max_bytes);
    f.text("dimse_client.retrieve_cache_idle_secs", &mut d.dimse_client.cache.retrieve_cache_idle_secs);
    f.text("dimse_client.retrieve_cache_max_age_secs", &mut d.dimse_client.cache.retrieve_cache_max_age_secs);
    f.text("dimse_client.tls_server_name", &mut d.dimse_client.tls_server_name);
    f.text("dimse_client.tls_ca_cert", &mut d.dimse_client.tls_ca_cert);
    f.text("dimse_client.tls_client_cert", &mut d.dimse_client.tls_client_cert);
    f.text("dimse_client.tls_client_key", &mut d.dimse_client.tls_client_key);
    f.index("dimse_client.retrieve_method", RETRIEVE_METHODS, &mut d.dimse_client.retrieve_method);
    d.dimse_client.use_tls = f.checked("dimse_client.use_tls");
    apply_services(&mut d.dimse_client.services, &DIMSE_BACKEND_SERVICE_FIELDS,
        &DimseService::ALL, DimseService::id, f);
}

pub(super) fn backend_dicomweb(d: &ConfigDraft) -> Section {
    Section {
        key: "backend.dicomweb",
        group: Group::Backend,
        title: "DICOMWeb Backend",
        reason: "Only when the Backend Mode is “dicom_web”",
        when: DICOMWEB_BACKEND,
        note: "Used when the Backend Mode is \"dicom_web\".",
        fields: vec![
            text("dw_backend.endpoint", "Endpoint", &d.dw_backend.endpoint, ""),
            text("dw_backend.path", "Path", &d.dw_backend.path, ""),
            secret("dw_backend.auth_token", "Bearer token", &d.dw_backend.auth_token,
                "presented when a client cannot authenticate itself; can be replaced at runtime via the admin API \
                 ([admin] allow_token_api) — a runtime token is not shown here and is lost on restart"),
            boolean("dw_backend.use_tls", "Use TLS", d.dw_backend.use_tls, ""),
            text("dw_backend.tls_server_name", "Server name", &d.dw_backend.tls_server_name, "").when(DICOMWEB_BACKEND_TLS),
            path("dw_backend.tls_ca_cert", "CA certificate", &d.dw_backend.tls_ca_cert, "").when(DICOMWEB_BACKEND_TLS),
            path("dw_backend.tls_client_cert", "Client certificate", &d.dw_backend.tls_client_cert, "").when(DICOMWEB_BACKEND_TLS),
            path("dw_backend.tls_client_key", "Client key", &d.dw_backend.tls_client_key, "").when(DICOMWEB_BACKEND_TLS),
            number("dw_backend.parallel_retrieve_threshold", "Parallel retrieve threshold",
                &d.dw_backend.parallel_retrieve_threshold, "blank disables parallel retrieval"),
            number("dw_backend.max_parallel_connections", "Max parallel connections",
                &d.dw_backend.max_parallel_connections, ""),
            select("dw_backend.encoding", "Encoding", BACKEND_ENCODINGS, d.dw_backend.encoding,
                "binary exchanges Part-10 as it is; json retrieves via metadata and bulk data and \
                 stores via JSON STOW-RS, converting each instance — not byte-identical \
                 (DS formatting, character set)"),
            number("dw_backend.acquire_timeout_secs", "Acquire timeout",
                &d.dw_backend.acquire_timeout_secs, "seconds"),
        ].into_iter().chain(retrieve_cache_fields(
            ["dw_backend.retrieve_cache", "dw_backend.retrieve_cache_max_bytes",
             "dw_backend.retrieve_cache_idle_secs", "dw_backend.retrieve_cache_max_age_secs"],
            &d.dw_backend.cache, DICOMWEB_BACKEND_BINARY_JSON, DICOMWEB_BACKEND_CACHE,
        )).collect(),
        subsection: Some(Subsection {
            title: "Services",
            note: "The gateway never asks the server for an unticked service; an operation \
                   that needs one fails.",
            fields: service_fields(&DICOMWEB_BACKEND_SERVICE_FIELDS,
                &DicomWebService::BACKEND, DicomWebService::id, DicomWebService::label,
                &d.dw_backend.services),
        }),
    }
}

pub(super) fn apply_backend_dicomweb(d: &mut ConfigDraft, f: &Submitted) {
    f.text("dw_backend.endpoint", &mut d.dw_backend.endpoint);
    f.text("dw_backend.path", &mut d.dw_backend.path);
    f.text("dw_backend.auth_token", &mut d.dw_backend.auth_token);
    f.text("dw_backend.tls_server_name", &mut d.dw_backend.tls_server_name);
    f.text("dw_backend.tls_ca_cert", &mut d.dw_backend.tls_ca_cert);
    f.text("dw_backend.tls_client_cert", &mut d.dw_backend.tls_client_cert);
    f.text("dw_backend.tls_client_key", &mut d.dw_backend.tls_client_key);
    f.text("dw_backend.parallel_retrieve_threshold", &mut d.dw_backend.parallel_retrieve_threshold);
    f.text("dw_backend.max_parallel_connections", &mut d.dw_backend.max_parallel_connections);
    f.text("dw_backend.acquire_timeout_secs", &mut d.dw_backend.acquire_timeout_secs);
    d.dw_backend.use_tls = f.checked("dw_backend.use_tls");
    f.index("dw_backend.encoding", BACKEND_ENCODINGS, &mut d.dw_backend.encoding);
    d.dw_backend.cache.retrieve_cache = f.checked("dw_backend.retrieve_cache");
    f.text("dw_backend.retrieve_cache_max_bytes", &mut d.dw_backend.cache.retrieve_cache_max_bytes);
    f.text("dw_backend.retrieve_cache_idle_secs", &mut d.dw_backend.cache.retrieve_cache_idle_secs);
    f.text("dw_backend.retrieve_cache_max_age_secs", &mut d.dw_backend.cache.retrieve_cache_max_age_secs);
    apply_services(&mut d.dw_backend.services, &DICOMWEB_BACKEND_SERVICE_FIELDS,
        &DicomWebService::BACKEND, DicomWebService::id, f);
}

pub(super) fn archive(d: &ConfigDraft) -> Section {
    Section {
        key: "backend.archive",
        group: Group::Backend,
        title: "Archive",
        reason: "Only when the Backend Mode is “archive”",
        when: ARCHIVE_BACKEND,
        note: "Used when the Backend Mode is \"archive\".",
        fields: vec![
            path("archive.dir", "Directory", &d.archive.dir, ""),
            boolean("archive.accept_any_aet", "Accept any AE title", d.archive.accept_any_aet,
                "off admits only the allowed callers below"),
            boolean("archive.allow_delete", "Allow delete", d.archive.allow_delete, ""),
            boolean("archive.allow_patient_edit", "Allow patient editing", d.archive.allow_patient_edit,
                "correct, merge and move patients on the Patients page"),
            boolean("archive.changes", "Change feed", d.archive.changes, ""),
            number("archive.changes_retain", "Change entries kept", &d.archive.changes_retain,
                "0 keeps them all"),
        ],
        subsection: Some(Subsection {
            title: "Archive browser",
            note: "A page on its own port that searches the archive by patient name or ID, \
                   shows patient → study → series → instance, and can send, delete and \
                   show the content of what it finds; deleting follows Allow delete \
                   above. There is no login: anyone who can reach its address can read \
                   and delete every study, so keep it on loopback.",
            fields: vec![
                boolean("archive.browser", "Serve the browser", d.archive.browser, ""),
                text("archive.browser_bind_addr", "Address", &d.archive.browser_bind_addr,
                    "address:port").when(ARCHIVE_BROWSER),
            ],
        }),
    }
}

pub(super) fn apply_archive(d: &mut ConfigDraft, f: &Submitted) {
    f.text("archive.dir", &mut d.archive.dir);
    f.text("archive.changes_retain", &mut d.archive.changes_retain);
    d.archive.accept_any_aet = f.checked("archive.accept_any_aet");
    d.archive.allow_delete = f.checked("archive.allow_delete");
    d.archive.allow_patient_edit = f.checked("archive.allow_patient_edit");
    d.archive.changes = f.checked("archive.changes");
    d.archive.browser = f.checked("archive.browser");
    f.text("archive.browser_bind_addr", &mut d.archive.browser_bind_addr);
    apply_allowed_callers(d, f.0);
}

/// Rebuild the archive's allowed callers from the submitted rows.
pub(super) fn apply_allowed_callers(d: &mut ConfigDraft, form: &HashMap<String, String>) {
    let Some(rows) = submitted_rows(form, CALLER_PREFIX, ["aet", "ip"]) else {
        return;
    };
    d.archive.allowed_callers = rows
        .into_iter()
        .map(|[aet, ip]| AllowedCallerEdit { ip, aet })
        .collect();
}
