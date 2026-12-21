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
//! The Logging sub-tabs of the configuration form: log, performance recording and audit trail.

use super::*;

pub(super) fn logging(d: &ConfigDraft) -> Section {
    Section {
        key: "logging",
        group: Group::Logging,
        title: "Logging",
        reason: "",
        when: &[],
        note: "",
        fields: vec![
            select("log.level", "Level", LOG_LEVELS, d.log.level, ""),
            boolean("log.file", "Write log files", d.log.file, ""),
        ],
        subsection: None,
    }
}

pub(super) fn apply_logging(d: &mut ConfigDraft, f: &Submitted) {
    f.index("log.level", LOG_LEVELS, &mut d.log.level);
    d.log.file = f.checked("log.file");
}

pub(super) fn performance(d: &ConfigDraft) -> Section {
    Section {
        key: "logging.performance",
        group: Group::Logging,
        title: "Performance",
        reason: "",
        when: &[],
        note: "Operations the Performance tab records. The change feed is off by default: \
               clients poll it continuously. The tab itself can switch a kind on or off \
               until the next restart.",
        fields: PERF_FIELDS
            .iter()
            .zip(PERF_OPERATIONS)
            .map(|(name, op)| boolean(name, op.label, d.performance.is_recorded(op.id), ""))
            .collect(),
        subsection: None,
    }
}

pub(super) fn apply_performance(d: &mut ConfigDraft, f: &Submitted) {
    for (name, op) in PERF_FIELDS.iter().zip(PERF_OPERATIONS) {
        d.performance.set_recorded(op.id, f.checked(name));
    }
}

pub(super) fn audit(d: &ConfigDraft) -> Section {
    Section {
        key: "logging.audit",
        group: Group::Logging,
        title: "Audit trail",
        reason: "",
        when: &[],
        note: "IHE ATNA audit records of every operation on patient data and every security \
               event. Saving this page is itself recorded, including switching the audit \
               trail off. Records are read on the Audit page; with mutual TLS required, \
               only by accounts with audit_reader = true in the configuration file.",
        fields: vec![
            boolean("atna.enforce", "Require mutual TLS (ITI-19)", d.atna.enforce,
                "refuse to save or start unless every connection carrying patient data is TLS \
                 with client certificates; the save names each one that is not. Also limits \
                 the Audit page to audit_reader accounts"),
            text("atna.audit_source_id", "Audit source ID", &d.atna.audit_source_id,
                "names this gateway in every record; blank uses the Name, else the host name"),
            text("atna.enterprise_site_id", "Site", &d.atna.enterprise_site_id, "e.g. the hospital's name"),
            boolean("atna.repository", "Keep an audit repository", d.atna.repository,
                "store the records in this gateway, searchable on the Audit page"),
            path("atna.repository_db", "Database", &d.atna.repository_db,
                "blank: audit/<instance>.db next to the configuration").when(AUDIT_REPOSITORY),
            number("atna.retain_days", "Keep records for", &d.atna.retain_days,
                "days; 0 keeps them all").when(AUDIT_REPOSITORY),
            text("atna.listen_tls", "Receive over TLS", &d.atna.listen_tls,
                "address:port, e.g. 0.0.0.0:6514; other systems send their records here (ITI-20). \
                 Uses the frontend certificate and requires a client certificate from the \
                 frontend's client CA. Blank: do not receive").when(AUDIT_REPOSITORY),
            text("atna.listen_udp", "Receive over UDP", &d.atna.listen_udp,
                "address:port, e.g. 0.0.0.0:514; neither encrypted nor authenticated, refused \
                 with mutual TLS required. Blank: do not receive").when(AUDIT_REPOSITORY),
            text("atna.allowed_networks", "Accept senders from", &d.atna.allowed_networks,
                "networks, comma separated, e.g. 10.20.0.0/16, 192.0.2.7; blank accepts every \
                 sender").when(AUDIT_REPOSITORY),
        ],
        subsection: Some(Subsection {
            title: "Send to an Audit Record Repository",
            note: "Every record is also sent as syslog (ITI-20). Records wait in a spool \
                   on disk while the repository cannot be reached and are sent once it can.",
            fields: vec![
                boolean("atna.sender", "Send records", d.atna.sender, ""),
                text("atna.host", "Host", &d.atna.host, "").when(AUDIT_SENDER),
                number("atna.port", "Port", &d.atna.port, "blank: 6514 for TLS, 514 for UDP").when(AUDIT_SENDER),
                select("atna.transport", "Transport", AUDIT_TRANSPORTS, d.atna.transport,
                    "tls is RFC 5425; udp (RFC 5426) is neither encrypted nor authenticated").when(AUDIT_SENDER),
                path("atna.tls_ca_cert", "CA certificate", &d.atna.tls_ca_cert,
                    "the repository's CA or certificate; blank trusts the system store").when(AUDIT_SENDER_TLS),
                path("atna.tls_client_cert", "Client certificate", &d.atna.tls_client_cert,
                    "blank presents the frontend's TLS certificate").when(AUDIT_SENDER_TLS),
                path("atna.tls_client_key", "Client key", &d.atna.tls_client_key, "").when(AUDIT_SENDER_TLS),
                number("atna.spool_max_bytes", "Spool size", &d.atna.spool_max_bytes,
                    "bytes; beyond it new records are not sent, and that is itself recorded").when(AUDIT_SENDER),
            ],
        }),
    }
}

pub(super) fn apply_audit(d: &mut ConfigDraft, f: &Submitted) {
    d.atna.enforce = f.checked("atna.enforce");
    f.text("atna.audit_source_id", &mut d.atna.audit_source_id);
    f.text("atna.enterprise_site_id", &mut d.atna.enterprise_site_id);
    d.atna.repository = f.checked("atna.repository");
    f.text("atna.repository_db", &mut d.atna.repository_db);
    f.text("atna.retain_days", &mut d.atna.retain_days);
    f.text("atna.listen_tls", &mut d.atna.listen_tls);
    f.text("atna.listen_udp", &mut d.atna.listen_udp);
    f.text("atna.allowed_networks", &mut d.atna.allowed_networks);
    d.atna.sender = f.checked("atna.sender");
    f.text("atna.host", &mut d.atna.host);
    f.text("atna.port", &mut d.atna.port);
    f.index("atna.transport", AUDIT_TRANSPORTS, &mut d.atna.transport);
    f.text("atna.tls_ca_cert", &mut d.atna.tls_ca_cert);
    f.text("atna.tls_client_cert", &mut d.atna.tls_client_cert);
    f.text("atna.tls_client_key", &mut d.atna.tls_client_key);
    f.text("atna.spool_max_bytes", &mut d.atna.spool_max_bytes);
}
