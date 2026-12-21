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
//! The sockets a configuration opens, to find two that would fight over one port.

use super::{Config, FrontendMode, RetrieveMethod};

/// One socket a configuration opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listener {
    /// The key that sets it, for messages: `"[frontend.scp]"`.
    pub what: &'static str,
    pub host: String,
    pub port: u16,
}

impl Listener {
    /// Whether these two would fight over one socket.
    ///
    /// A wildcard host covers every address on its port, so it collides with
    /// anything there; two named hosts only collide when they are the same
    /// one. Hostnames are compared as text — resolving them would make saving
    /// a configuration depend on DNS, and a name that resolves here need not
    /// be the name that resolves on the gateway.
    pub fn collides_with(&self, other: &Listener) -> bool {
        // Port 0 is "give me any free one", which never collides. The C-MOVE
        // listener's tests rely on it.
        self.port != 0
            && self.port == other.port
            && (is_wildcard_host(&self.host)
                || is_wildcard_host(&other.host)
                || self.host.eq_ignore_ascii_case(&other.host))
    }
}

fn is_wildcard_host(host: &str) -> bool {
    matches!(host.trim(), "" | "0.0.0.0" | "::" | "[::]" | "*")
}

/// The sockets this configuration will open, in the order they are explained.
///
/// Only the ones whose failure to bind is fatal, plus the admin UI: it starts
/// before the frontends and so takes the port from under them, which turns a
/// mistyped admin port into an instance that does not come up at all.
///
/// Public because the tray compares these across every configuration in a
/// folder: [`validate()`](super::validate()) can only see one file, and two files claiming one port
/// is the same failure seen from outside.
pub fn claimed_listeners(config: &Config) -> Vec<Listener> {
    let mut listeners = Vec::new();

    if config.frontend.mode != FrontendMode::DicomWeb {
        listeners.push(Listener {
            what: "[frontend.scp]",
            host: config.frontend.scp.host.trim().to_string(),
            port: config.frontend.scp.port,
        });
    }

    if config.frontend.mode != FrontendMode::Dimse
        && let Some(addr) = config.frontend.dicomweb.as_ref().and_then(|d| d.socket_addr().ok())
    {
        listeners.push(Listener {
            what: "[frontend.dicomweb] bind_addr",
            host: addr.ip().to_string(),
            port: addr.port(),
        });
    }

    // A malformed or refused admin address is not the gateway's problem — the
    // UI simply does not start — so it only joins the list when it will bind.
    if config.admin.enabled
        && config.admin.listen_refusal().is_none()
        && let Ok(addr) = config.admin.socket_addr()
    {
        listeners.push(Listener {
            what: "[admin] bind_addr",
            host: addr.ip().to_string(),
            port: addr.port(),
        });
    }

    if let Some(addr) = config.archive_browser().and_then(|a| a.browser_socket_addr().ok()) {
        listeners.push(Listener {
            what: "[archive] browser_bind_addr",
            host: addr.ip().to_string(),
            port: addr.port(),
        });
    }

    if let Some(dimse) = config.dimse_client.as_ref()
        && dimse.effective_retrieve_method() == Some(RetrieveMethod::CMove)
        && let Some(port) = dimse.move_listener_port()
    {
        listeners.push(Listener {
            // Bound on every interface, whatever the PACS is reached through.
            what: "[dimse_client] move_port",
            host: "0.0.0.0".to_string(),
            port,
        });
    }

    listeners
}
