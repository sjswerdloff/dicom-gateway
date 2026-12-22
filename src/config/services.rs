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
//! Service switches and encodings of the DIMSE and DICOMweb interfaces, shared by the
//! frontend and backend sections.

use serde::Deserialize;

// Each DIMSE and DICOMweb interface can have individual services switched off,
// so that a scenario — a PACS without C-GET, an archive that cannot take
// STOW-RS — can be reproduced without another server. Kept as lists of what is
// *disabled*: everything is on unless named, and a service added later is on
// for existing configurations.

/// A DIMSE service, as named in `disabled_services` of `[frontend.scp]` and
/// `[dimse_client]`.
// The C- is the service's name, not a prefix.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DimseService {
    CEcho,
    CFind,
    CGet,
    CMove,
    CStore,
}

impl DimseService {
    pub const ALL: [DimseService; 5] = [
        DimseService::CEcho,
        DimseService::CFind,
        DimseService::CGet,
        DimseService::CMove,
        DimseService::CStore,
    ];

    /// Identifier in the configuration file.
    pub fn id(self) -> &'static str {
        match self {
            DimseService::CEcho => "c_echo",
            DimseService::CFind => "c_find",
            DimseService::CGet => "c_get",
            DimseService::CMove => "c_move",
            DimseService::CStore => "c_store",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DimseService::CEcho => "C-ECHO",
            DimseService::CFind => "C-FIND",
            DimseService::CGet => "C-GET",
            DimseService::CMove => "C-MOVE",
            DimseService::CStore => "C-STORE",
        }
    }
}

/// Which instance encodings the DICOMweb frontend serves and accepts
/// (`[frontend.dicomweb] encoding`). QIDO-RS is JSON whatever this says.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FrontendEncoding {
    /// Part-10 and DICOM JSON alike.
    #[default]
    Both,
    /// Part-10 only: WADO-RS instance retrieve and binary STOW-RS. Metadata,
    /// bulk data and frames are not offered, and a JSON STOW-RS is refused.
    Binary,
    /// DICOM JSON only: metadata, bulk data, frames and JSON STOW-RS. A
    /// WADO-RS instance retrieve is answered 406, a binary STOW-RS 415.
    Json,
}

impl FrontendEncoding {
    pub const ALL: [FrontendEncoding; 3] = [Self::Both, Self::Binary, Self::Json];

    pub fn id(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::Binary => "binary",
            Self::Json => "json",
        }
    }

    pub fn binary(self) -> bool {
        self != Self::Json
    }

    pub fn json(self) -> bool {
        self != Self::Binary
    }
}

/// How the gateway exchanges instances with a DICOMweb backend
/// (`[dicomweb] encoding`).
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackendEncoding {
    /// WADO-RS and STOW-RS with Part-10 parts, byte for byte.
    #[default]
    Binary,
    /// WADO-RS metadata plus bulk data, and JSON STOW-RS. Each instance is
    /// converted between DICOM JSON and Part-10 on the way, which is not
    /// byte-identical: DS/IS formatting and the character set change.
    Json,
}

impl BackendEncoding {
    pub const ALL: [BackendEncoding; 2] = [Self::Binary, Self::Json];

    pub fn id(self) -> &'static str {
        match self {
            Self::Binary => "binary",
            Self::Json => "json",
        }
    }
}

/// A DICOMweb service, as named in `disabled_services` of `[frontend.dicomweb]`
/// and `[dicomweb]`. SEND-RS is a frontend service only.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DicomWebService {
    Qido,
    Wado,
    Stow,
    SendRs,
}

impl DicomWebService {
    /// Every service the DICOMweb frontend offers.
    pub const FRONTEND: [DicomWebService; 4] = [
        DicomWebService::Qido,
        DicomWebService::Wado,
        DicomWebService::Stow,
        DicomWebService::SendRs,
    ];
    /// Every service the DICOMweb backend uses.
    pub const BACKEND: [DicomWebService; 3] =
        [DicomWebService::Qido, DicomWebService::Wado, DicomWebService::Stow];

    /// Identifier in the configuration file.
    pub fn id(self) -> &'static str {
        match self {
            DicomWebService::Qido => "qido",
            DicomWebService::Wado => "wado",
            DicomWebService::Stow => "stow",
            DicomWebService::SendRs => "send_rs",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            DicomWebService::Qido => "QIDO-RS",
            DicomWebService::Wado => "WADO-RS",
            DicomWebService::Stow => "STOW-RS",
            DicomWebService::SendRs => "SEND-RS",
        }
    }
}

/// Labels of the disabled services, for the startup log; `None` when all are on.
pub fn disabled_labels<T: Copy>(disabled: &[T], label: fn(T) -> &'static str) -> Option<String> {
    (!disabled.is_empty())
        .then(|| disabled.iter().map(|s| label(*s)).collect::<Vec<_>>().join(", "))
}
