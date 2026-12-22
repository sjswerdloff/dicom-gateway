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
//! Traces: one for each sampled operation and background task (plan 50 part C).
//!
//! Spans hang on the [`OpMeter`] that already follows an operation through
//! tasks and threads, not on `tracing` spans, which would not. Attributes
//! follow the same rule as the metrics' labels: no UIDs, addresses, paths or
//! error texts.
//!
//! [`OpMeter`]: crate::perf::OpMeter

use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

use axum::http::HeaderMap;
use opentelemetry::{
    propagation::{Extractor, TextMapPropagator},
    trace::{Span as _, SpanKind, Status, TraceContextExt, Tracer, TracerProvider},
    Context, KeyValue,
};
use opentelemetry_sdk::{
    propagation::TraceContextPropagator,
    trace::{SdkTracer, SdkTracerProvider, Span},
};

use super::{seconds, Operation, Task};

/// Where spans are started.
#[derive(Clone)]
pub struct Traces {
    tracer: SdkTracer,
    /// Take part in the traces of HTTP clients and of the DICOMweb backend.
    propagate: bool,
}

impl Traces {
    pub(super) fn new(provider: &SdkTracerProvider, propagate: bool) -> Self {
        Self { tracer: provider.tracer("dicom-gateway"), propagate }
    }

    /// Start the root span of an operation that began at `started`. `headers`
    /// are those of the HTTP request, whose trace it joins with `propagate`.
    pub fn operation(&self, name: &'static str, started: SystemTime, headers: Option<&HeaderMap>) -> OpTrace {
        // Never the thread's current context: nothing here enters one.
        let mut parent = Context::new();
        if let Some(headers) = headers.filter(|_| self.propagate) {
            parent = TraceContextPropagator::new().extract_with_context(&parent, &Headers(headers));
        }
        let span = self.span(name, SpanKind::Server, started, &parent);
        OpTrace { traces: self.clone(), root: parent.with_span(span) }
    }

    /// A background task that has just ended after `took`.
    pub(super) fn background(&self, task: Task, took: Duration, ok: bool, about: &[(&'static str, i64)]) {
        let ended = SystemTime::now();
        let started = ended.checked_sub(took).unwrap_or(ended);
        let mut span = self.span(task.id(), SpanKind::Internal, started, &Context::new());
        span.set_attribute(KeyValue::new("dicom_gateway.outcome", if ok { "success" } else { "failure" }));
        span.set_attributes(about.iter().map(|(name, value)| KeyValue::new(*name, *value)));
        if !ok {
            span.set_status(Status::error("failure"));
        }
        span.end_with_timestamp(ended);
    }

    fn span(&self, name: &'static str, kind: SpanKind, started: SystemTime, parent: &Context) -> Span {
        let builder = self.tracer.span_builder(name).with_kind(kind).with_start_time(started);
        self.tracer.build_with_context(builder, parent)
    }
}

/// The trace of one operation in flight.
pub struct OpTrace {
    traces: Traces,
    /// Holds the operation's own span.
    root: Context,
}

impl OpTrace {
    /// Start a span for work done for the operation at another system, or
    /// `None` when nobody would see it.
    pub fn child(&self, name: &'static str, started: SystemTime) -> Option<ChildSpan> {
        // Asked of the context, not of the span: that stops recording when the
        // operation ends, and a cancelled download may start a request later.
        if !self.root.span().span_context().is_sampled() && !self.traces.propagate {
            return None;
        }
        let span = self.traces.span(name, SpanKind::Client, started, &self.root);
        Some(ChildSpan { span, propagate: self.traces.propagate })
    }

    /// End the operation's span.
    pub fn finish(&self, op: &Operation<'_>, peer_label: bool, ended: SystemTime) {
        let span = self.root.span();
        if span.is_recording() {
            let mut all = vec![
                KeyValue::new("dicom_gateway.backend", op.backend),
                KeyValue::new("dicom_gateway.outcome", op.outcome),
                KeyValue::new("dicom_gateway.instances", op.instances as i64),
                KeyValue::new("dicom_gateway.bytes", op.bytes as i64),
            ];
            all.extend(op.status.map(|s| status(op.association.is_some(), s)));
            all.extend(op.association.map(|id| KeyValue::new("dicom_gateway.association.id", id as i64)));
            all.extend(op.first_us.map(|us| KeyValue::new("dicom_gateway.first_result", seconds(us))));
            if let Some(aet) = op.calling_aet.filter(|_| peer_label) {
                all.push(KeyValue::new("dicom_gateway.peer", aet.trim().to_string()));
            }
            for (phase, us) in op.phases_us {
                all.push(KeyValue::new(format!("dicom_gateway.phase.{phase}"), seconds(us)));
            }
            for (phase, us) in op.archive_us.into_iter().flatten() {
                all.push(KeyValue::new(format!("dicom_gateway.archive.{phase}"), seconds(us)));
            }
            span.set_attributes(all);
            if op.outcome == "failure" {
                span.set_status(Status::error(op.outcome));
            }
        }
        span.end_with_timestamp(ended);
    }
}

/// Work at another system, for one operation. Dropped unfinished it still
/// ends, without attributes.
pub struct ChildSpan {
    span: Span,
    propagate: bool,
}

impl ChildSpan {
    /// The headers that let the receiver continue this trace: none without
    /// `propagate`.
    pub fn headers(&self) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        if self.propagate {
            let cx = Context::new().with_remote_span_context(self.span.span_context().clone());
            TraceContextPropagator::new().inject_context(&cx, &mut headers);
            // The propagator names an empty `tracestate` too.
            headers.retain(|_, value| !value.is_empty());
        }
        headers
    }

    pub fn finish_request(mut self, request: &FinishedRequest, ended: SystemTime) {
        if self.span.is_recording() {
            let mut all = vec![
                KeyValue::new("dicom_gateway.outcome", request.outcome),
                KeyValue::new("dicom_gateway.retries", i64::from(request.retries)),
                KeyValue::new("dicom_gateway.bytes_in", request.bytes_in as i64),
                KeyValue::new("dicom_gateway.bytes_out", request.bytes_out as i64),
            ];
            all.extend(request.status.map(|s| status(request.dimse, s)));
            all.extend(request.sent_us.map(|us| KeyValue::new("dicom_gateway.sent", seconds(us))));
            all.extend(request.answered_us.map(|us| KeyValue::new("dicom_gateway.answered", seconds(us))));
            self.finish(all, (request.outcome == "failed").then_some(request.outcome), ended);
        }
    }

    pub fn finish_association(mut self, association: &FinishedAssociation, ended: SystemTime) {
        if self.span.is_recording() {
            let mut all = vec![
                KeyValue::new("dicom_gateway.outcome", association.outcome),
                KeyValue::new("dicom_gateway.association.id", association.id as i64),
                KeyValue::new("dicom_gateway.instances", association.instances as i64),
                KeyValue::new("dicom_gateway.bytes", association.bytes as i64),
            ];
            all.extend(association.setup_us.map(|us| KeyValue::new("dicom_gateway.setup", seconds(us))));
            self.finish(all, (association.outcome != "released").then_some(association.outcome), ended);
        }
    }

    fn finish(&mut self, attributes: Vec<KeyValue>, failure: Option<&'static str>, ended: SystemTime) {
        self.span.set_attributes(attributes);
        if let Some(outcome) = failure {
            self.span.set_status(Status::error(outcome));
        }
        self.span.end_with_timestamp(ended);
    }
}

/// One finished backend request, as its span shows it.
pub struct FinishedRequest {
    pub dimse: bool,
    pub outcome: &'static str,
    pub status: Option<u16>,
    pub retries: u32,
    pub bytes_in: u64,
    pub bytes_out: u64,
    /// From the request being queued until it was sent, and until the first
    /// of the answer was there.
    pub sent_us: Option<u64>,
    pub answered_us: Option<u64>,
}

/// One ended association to a C-MOVE or SEND-RS destination.
pub struct FinishedAssociation {
    pub id: u64,
    pub outcome: &'static str,
    pub setup_us: Option<u64>,
    pub instances: u64,
    pub bytes: u64,
}

fn status(dimse: bool, status: u16) -> KeyValue {
    let name = if dimse { "dicom_gateway.dimse.status" } else { "http.response.status_code" };
    KeyValue::new(name, i64::from(status))
}

struct Headers<'a>(&'a HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|key| key.as_str()).collect()
    }
}
