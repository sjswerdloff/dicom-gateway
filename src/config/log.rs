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
//! `[log]` and `[observe]`: the log files and the local endpoint live state is read from.

use super::default_true;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
pub struct LogConfig {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default)]
    pub file: bool,
    /// Directory the log files are written to.
    ///
    /// A relative path resolves against the directory holding the config file,
    /// **not** the process working directory — a service started by systemd or
    /// the Windows SCM inherits a working directory that has nothing to do with
    /// the deployment folder.  Defaults to `logs` next to the config file.
    #[serde(default)]
    pub dir: Option<PathBuf>,
    /// Keep the in-memory log ring buffer that feeds the TUI and the `attach`
    /// observer.  Populated even when no TUI is rendering, so that a service
    /// can be observed after the fact.
    #[serde(default = "default_true")]
    pub ring_buffer: bool,
    /// Start a new log file once the current one reaches this many bytes.
    ///
    /// Accepts `"10MB"`, `"512KB"` or a plain byte count in TOML; `0` disables
    /// size rolling, which is the old behaviour of one file per process start.
    #[serde(default = "default_max_file_size", deserialize_with = "de_size")]
    pub max_file_size: u64,
    /// Delete this instance's log files once they are older than this many
    /// days.  `0` keeps them forever.
    #[serde(default = "default_retain_days")]
    pub retain_days: u64,
    /// Hard cap on the number of files kept per instance, applied after
    /// `retain_days`.  `0` disables the cap.
    ///
    /// `retain_days` alone does not bound the disk footprint: a debug-level
    /// instance can roll many files a day, all of them inside the age window.
    #[serde(default = "default_max_files")]
    pub max_files: usize,
}

/// Accept either a byte count (`10485760`) or a human-written size (`"10MB"`).
///
/// The suffixes are 1024-based, which is how an operator sizing a log
/// directory reads them.
fn de_size<'de, D: serde::Deserializer<'de>>(de: D) -> std::result::Result<u64, D::Error> {
    use serde::de::Error as _;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Size {
        Bytes(u64),
        Text(String),
    }

    match Size::deserialize(de)? {
        Size::Bytes(n) => Ok(n),
        Size::Text(s) => parse_size(&s).map_err(D::Error::custom),
    }
}

pub(super) fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let t = s.trim();
    let digits = t.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c.is_whitespace());
    let unit = t[digits.len()..].trim().to_ascii_uppercase();

    let factor = match unit.as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        other => return Err(format!("unknown size unit `{other}` in `{s}`")),
    };

    digits
        .trim()
        .parse::<u64>()
        .map_err(|_| format!("`{s}` is not a size — expected e.g. `10MB` or a byte count"))?
        .checked_mul(factor)
        .ok_or_else(|| format!("`{s}` overflows a byte count"))
}

// Hand-written rather than derived: the derived `Default` would ignore the
// `#[serde(default = "…")]` attributes and yield `level = ""` /
// `ring_buffer = false` whenever the `[log]` section is omitted entirely.
impl Default for LogConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            file: false,
            dir: None,
            ring_buffer: true,
            max_file_size: default_max_file_size(),
            retain_days: default_retain_days(),
            max_files: default_max_files(),
        }
    }
}

/// Observability endpoint — the local socket / named pipe that `dicom-gateway
/// attach` and the tray application read live state from.
#[derive(Debug, Clone, Deserialize)]
pub struct ObserveConfig {
    /// Expose the endpoint at all.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Allow state-changing commands (currently: deleting FHIR subscriptions).
    /// Read-only by default — the endpoint carries transfer metadata and is not
    /// a debug port.
    #[serde(default)]
    pub allow_control: bool,
    /// Override the socket path / pipe name.  Defaults to
    /// `<config dir>/.dicom-gateway-<stem>.sock` on unix and
    /// `\\.\pipe\dicom-gateway-<stem>` on Windows.
    #[serde(default)]
    pub socket: Option<PathBuf>,
    /// Principal admitted to the endpoint besides the account the instance runs
    /// as — needed when a system-scope service runs under a different account
    /// than the operator observing it.
    ///
    /// Unix: a group name, granted read access to the socket (mode 0640 instead
    /// of 0600).
    ///
    /// Windows: an account or group (`DOMAIN\user`, `.\Operators`, `Remote
    /// Desktop Users`) or a literal SID, added to the named pipe's DACL with
    /// read/write access to the byte stream and nothing more.  Defaults to the
    /// owner of this configuration file, since the SCM runs every service as
    /// LocalSystem and the operator's tray never elevates.
    #[serde(default)]
    pub group: Option<String>,
}

impl Default for ObserveConfig {
    fn default() -> Self {
        Self { enabled: true, allow_control: false, socket: None, group: None }
    }
}

fn default_log_level() -> String { "info".to_string() }
fn default_max_file_size() -> u64 { 10 * 1024 * 1024 }
fn default_retain_days() -> u64 { 30 }
// 100 files of 10 MB bound an instance at ~1 GB, while leaving ample room for
// the restart-a-day deployment that fills the 30-day window with 30 files.
fn default_max_files() -> usize { 100 }
