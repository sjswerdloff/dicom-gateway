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
//! `[fhir]`: the local FHIR server, or the remote one resources are pushed to.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum FhirMode {
    /// Serve FHIR R4 Patient / ImagingStudy resources locally (the gateway acts
    /// as a FHIR server).  Requires a DICOMweb HTTP frontend.
    #[default]
    Local,
    /// Push Patient / ImagingStudy to an external (remote) FHIR R4 server on
    /// every ingest event.
    Remote,
}

/// OAuth 2.0 client-credentials config for the remote FHIR destination.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct FhirOAuthConfig {
    pub token_endpoint: String,
    pub client_id: String,
    pub client_secret: String,
    /// Path to a PEM CA certificate to trust for the OAuth token endpoint.
    /// Only needed when the OAuth server uses a custom/self-signed CA.
    pub tls_ca_cert: Option<PathBuf>,
}

/// Unified FHIR configuration.  Only active when `backend.mode = "archive"`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FhirConfig {
    #[serde(default)]
    pub mode: FhirMode,
    /// Mount path for the local FHIR server (mode = "local").
    #[serde(default = "default_fhir_path")]
    pub path: String,
    /// DICOMweb base URL embedded in ImagingStudy.endpoint (mode = "local").
    pub dicomweb_endpoint_url: Option<String>,
    /// Base URL of the external FHIR server (mode = "remote").
    pub endpoint: Option<String>,
    /// Path to a PEM CA certificate to trust for the remote FHIR endpoint.
    pub tls_ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mutual TLS towards the remote FHIR endpoint.
    pub tls_client_cert: Option<PathBuf>,
    /// Private key (PEM) for the client certificate.
    pub tls_client_key: Option<PathBuf>,
    /// OAuth 2.0 client-credentials for the remote destination (mode = "remote").
    pub oauth: Option<FhirOAuthConfig>,
}

fn default_fhir_path() -> String { "/fhir".to_string() }
