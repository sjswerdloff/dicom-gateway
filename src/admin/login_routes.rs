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

//! The login page, signing in and out, and the audit record of each.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Form,
};
use serde::Deserialize;
use tracing::{info, warn};


use super::auth::{self, SessionInfo};

use super::server::{attr_escape, AdminOptions, AdminState, SessionToken};

#[derive(Debug, Deserialize)]
pub(super) struct LoginForm {
    username: String,
    password: String,
}

/// Render the login page with an optional message in its banner.
fn login_html(opts: &AdminOptions, message: &str) -> Html<String> {
    let page = include_str!("assets/login.html")
        .replace("{{name}}", &attr_escape(opts.title_name()))
        .replace("{{identity}}", &attr_escape(&opts.identity_label()));
    let banner = if message.is_empty() {
        String::new()
    } else {
        // Only this module's own static strings reach here.
        format!(r#"<p class="banner">{message}</p>"#)
    };
    Html(page.replace("<!--banner-->", &banner))
}

pub(super) async fn login_page(State(state): State<AdminState>, headers: HeaderMap) -> Response {
    if !state.opts.login_required() {
        return Redirect::to("./").into_response();
    }

    let signed_in = headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|h| auth::cookie_value(h, auth::SESSION_COOKIE))
        .and_then(|t| state.sessions.lookup(t))
        .is_some();

    if signed_in {
        return Redirect::to("./").into_response();
    }

    login_html(&state.opts, "").into_response()
}

pub(super) async fn login_submit(
    State(state): State<AdminState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Form(form): Form<LoginForm>,
) -> Response {
    if !state.opts.login_required() {
        return Redirect::to("./").into_response();
    }

    let ip = peer.ip();

    if let Some(wait) = state.throttle.locked_for(ip) {
        warn!(peer = %ip, "Admin login refused: too many failed attempts");
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, wait.as_secs().max(1).to_string())],
            login_html(&state.opts, "Too many failed attempts. Try again later."),
        )
            .into_response();
    }

    if !auth::verify(&state.opts.accounts, form.username.trim(), &form.password) {
        state.throttle.record_failure(ip);
        warn!(peer = %ip, user = %form.username.trim(), "Admin login failed");
        audit_login(&state, form.username.trim(), ip, false, crate::audit::Outcome::MinorFailure);
        return (
            StatusCode::UNAUTHORIZED,
            login_html(&state.opts, "Wrong user name or password."),
        )
            .into_response();
    }

    state.throttle.record_success(ip);
    let user = form.username.trim().to_string();
    let (token, _csrf) = state.sessions.create(&user);
    info!(peer = %ip, user = %user, "Admin login");
    audit_login(&state, &user, ip, false, crate::audit::Outcome::Success);

    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, "./".to_string()),
            (
                header::SET_COOKIE,
                auth::session_cookie(
                    &token,
                    state.sessions.ttl(),
                    state.opts.secure_cookies(),
                ),
            ),
        ],
    )
        .into_response()
}

/// Record an admin UI login or logout (plan 43). A refused attempt names the
/// user it claimed to be.
fn audit_login(state: &AdminState, user: &str, ip: std::net::IpAddr, logout: bool, outcome: crate::audit::Outcome) {
    if let Some(audit) = state.gateway.audit() {
        audit.user_authentication(crate::audit::Actor::person(user, Some(ip.to_string())), logout, outcome);
    }
}

pub(super) async fn logout(State(state): State<AdminState>, req: Request) -> Response {
    if let Some(SessionToken(token)) = req.extensions().get::<SessionToken>() {
        state.sessions.remove(token);
    }
    if let Some(session) = req.extensions().get::<SessionInfo>() {
        info!(user = %session.user, "Admin logout");
        if let Some(ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
            audit_login(&state, &session.user, peer.ip(), true, crate::audit::Outcome::Success);
        }
    }

    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, "login".to_string()),
            (
                header::SET_COOKIE,
                auth::clearing_cookie(state.opts.secure_cookies()),
            ),
        ],
    )
        .into_response()
}


#[cfg(test)]
mod audit_tests {
    use std::sync::Arc;

    use super::super::auth::{hash_password, Account};
    use super::super::sop_class_routes::tests::{gateway, serve};
    use crate::audit::{context::AuditContext, Actor, AuditSink, EventKind, Outcome};

    /// A wrong password and a right one: two User Authentication records,
    /// each naming the user claimed and the address it came from.
    #[tokio::test(flavor = "multi_thread")]
    async fn logins_are_audited_with_their_outcome() {
        let gateway = gateway();
        let (sink, mut rx) = AuditSink::channel(16);
        gateway.set_audit(Arc::new(AuditContext::new(sink, Actor::dicom_node("GATEWAY", None, None))));
        let accounts = vec![Account { name: "op".to_string(), hash: hash_password("right").unwrap() }];
        let addr = serve(gateway, accounts).await;

        let client = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap();
        for password in ["wrong", "right"] {
            client
                .post(format!("http://{addr}/login"))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(format!("username=op&password={password}"))
                .send()
                .await
                .unwrap();
        }

        let outcomes: Vec<(Outcome, bool, String, Option<String>)> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| match e.kind {
                EventKind::UserAuthentication { outcome, logout, user, .. } => (outcome, logout, user.user_id, user.address),
                other => panic!("{other:?}"),
            })
            .collect();
        let local = Some("127.0.0.1".to_string());
        assert_eq!(
            outcomes,
            [
                (Outcome::MinorFailure, false, "op".to_string(), local.clone()),
                (Outcome::Success, false, "op".to_string(), local),
            ]
        );
    }
}
