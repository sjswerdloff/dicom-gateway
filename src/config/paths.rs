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
//! Where an instance's files are: names derived from the config path, and relative paths
//! anchored at its folder.

use super::Config;
use std::path::{Path, PathBuf};

/// Directory that an instance's relative paths resolve against: the directory
/// holding its config file.
///
/// Everything an instance owns — its log directory, its archive — lives next to
/// its config, so a service can be installed to run in place without inheriting
/// the process working directory (`/` under systemd, `C:\Windows\System32`
/// under the Windows SCM).
pub fn base_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn resolve_against(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// The file stem of a config path — the instance name used for log file names,
/// service names and socket names.
pub fn instance_name(config_path: &Path) -> String {
    config_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "dicom-gateway".to_string())
}

/// The file name of a config path, as the web pages show it next to `name`.
pub fn config_file_name(config_path: &Path) -> String {
    config_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string())
}

/// Rewrite every instance-owned relative path so it is anchored at the config
/// file's directory instead of the process working directory.
///
/// For the usual interactive invocation (`dicom-gateway --config x.toml run`
/// from the folder holding `x.toml`) the results are identical to treating them
/// as CWD-relative; the behaviour only differs where it was previously broken.
pub fn resolve_paths(config: &mut Config, config_path: &Path) {
    let base = base_dir(config_path);

    let log_dir = config.log.dir.clone().unwrap_or_else(|| PathBuf::from("logs"));
    config.log.dir = Some(resolve_against(&base, &log_dir));

    if let Some(archive) = config.archive.as_mut() {
        archive.dir = resolve_against(&base, &archive.dir.clone());
    }

    // The admin certificate is instance-owned like the log directory, so it is
    // anchored at the config rather than at the working directory.
    if let Some(cert) = config.admin.tls_cert.clone() {
        config.admin.tls_cert = Some(resolve_against(&base, &cert));
    }
    if let Some(key) = config.admin.tls_key.clone() {
        config.admin.tls_key = Some(resolve_against(&base, &key));
    }
    if let Some(ca) = config.admin.tls_client_ca.clone() {
        config.admin.tls_client_ca = Some(resolve_against(&base, &ca));
    }

    // And every other certificate and key, for the same reason and to the same
    // rule: a path in the file is relative to the file. Left to the working
    // directory they would resolve differently for the service (whose unit sets
    // it to the config directory) than for the same instance started by hand,
    // which is a difference nobody can see in the file.
    let anchor = |path: &mut Option<PathBuf>| {
        if let Some(p) = path.clone() {
            *path = Some(resolve_against(&base, &p));
        }
    };
    for pipeline in config.frontend.scp.pipelines.iter_mut() {
        pipeline.script = resolve_against(&base, &pipeline.script.clone());
        anchor(&mut pipeline.files);
    }
    anchor(&mut config.frontend.tls_cert);
    anchor(&mut config.frontend.tls_key);
    anchor(&mut config.frontend.tls_client_ca);
    anchor(&mut config.frontend.tls_crl);
    anchor(&mut config.pki.ca_cert);
    anchor(&mut config.pki.ca_key);
    anchor(&mut config.pki.crl);
    if let Some(dicomweb) = config.dicomweb.as_mut() {
        anchor(&mut dicomweb.tls_ca_cert);
        anchor(&mut dicomweb.tls_client_cert);
        anchor(&mut dicomweb.tls_client_key);
    }
    if let Some(dimse) = config.dimse_client.as_mut() {
        anchor(&mut dimse.tls_ca_cert);
        anchor(&mut dimse.tls_client_cert);
        anchor(&mut dimse.tls_client_key);
    }
    for dest in config.move_destinations.iter_mut() {
        anchor(&mut dest.tls_ca_cert);
        anchor(&mut dest.tls_client_cert);
        anchor(&mut dest.tls_client_key);
    }
    if let Some(fhir) = config.fhir.as_mut() {
        anchor(&mut fhir.tls_ca_cert);
        anchor(&mut fhir.tls_client_cert);
        anchor(&mut fhir.tls_client_key);
        if let Some(oauth) = fhir.oauth.as_mut() {
            anchor(&mut oauth.tls_ca_cert);
        }
    }
    if let Some(otel) = config.otel.as_mut() {
        anchor(&mut otel.tls_ca_cert);
    }
    if let Some(repo) = config.atna.repository.as_mut() {
        let db = repo
            .db
            .clone()
            .unwrap_or_else(|| PathBuf::from("audit").join(format!("{}.db", instance_name(config_path))));
        repo.db = Some(resolve_against(&base, &db));
    }
    if let Some(sender) = config.atna.audit.as_mut() {
        anchor(&mut sender.tls_ca_cert);
        anchor(&mut sender.tls_client_cert);
        anchor(&mut sender.tls_client_key);
        let spool = sender
            .spool_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("audit").join(format!("{}-spool", instance_name(config_path))));
        sender.spool_dir = Some(resolve_against(&base, &spool));
    }
}
