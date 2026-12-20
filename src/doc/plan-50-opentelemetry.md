# Plan 50 — Monitoring through OpenTelemetry

> *Status: written 2026-12-19. Part A implemented 2026-12-19, unit-tested, not
> tried on a live instance. Part B implemented 2026-12-19, unit-tested, and
> verified on a Linux scratch archive against a real collector; not run on
> Windows. Part C implemented 2026-12-20, unit-tested, and verified on Linux
> with two relays, an archive and a real collector; not run on Windows. Part D
> implemented 2026-12-20, unit-tested, and verified on Linux against a real
> collector; not run on Windows.*

## Problem

Everything the gateway knows about its own health stays inside it. The admin
UI, the TUI and the tray show one instance at a time, the Performance tab
forgets everything at a restart, and nothing raises an alarm when a backend
starts failing at night.

## Goal

An instance can send its measurements to an OpenTelemetry collector over OTLP,
so that a site can keep history, compare instances and set alerts in the
monitoring system it already has.

- **Off by default.** Without an `[otel]` section nothing changes.
- **Never in the way.** A slow, missing or misconfigured collector does not
  delay or fail DICOM work, and does not stop the gateway from starting.
- **No patient data leaves.** What is exported is chosen field by field.

## Starting point

| Already there | Where |
|---|---|
| Every measured operation, with outcome, phases, bytes and backend requests | `PerfRecorder::record_op_from` / `push_op` in `src/perf.rs` |
| Every association, in and out | `PerfRecorder::record_assoc` |
| Live counts | `GatewayState`: `scp_assocs`, `http_active`, `scu_active`, `dw_backend_active`, `archive_active` |
| Stackable log layers | `init_logging` in `src/main.rs`, also called by `src/service.rs` |

There are no spans of our own and no `traceparent` handling. Two things the
recorder does not cover either:

- **Background work** is not measured at all: FHIR push, FHIR notifications and
  storing what a pipeline emitted. A failure there shows only in the log.
- **Deliveries** of a C-MOVE or SEND-RS are timed as one sum. The association to
  the destination is recorded, but without saying which operation opened it.

## Parts

The parts can be released separately. Only B depends on new dependencies; C and
D build on B.

| Part | Content | Needed for |
|---|---|---|
| **A** | Keep search values out of the log | Worth doing regardless; required by D |
| **B** | `[otel]` section, exporter, metrics | Alerts, trends, several instances |
| **C** | Traces, and passing the trace on | Explaining single slow relays across systems |
| **D** | Log export | Only where log files cannot be collected |

**Recommendation:** build A and B, use them for a while, then decide on C and D.

## Decisions

| # | Decision | Choice |
|---|---|---|
| 1 | Protocol | **OTLP over HTTP with protobuf.** gRPC would bring in `tonic`; HTTP uses the `reqwest` 0.13 already in the tree. Adding the four 0.33 crates to a copy of the manifest resolved to eight new packages. |
| 2 | Source of metrics and traces | **The existing `PerfRecorder` and `OpMeter`**, not `#[instrument]` and `tracing-opentelemetry`. Much of the work crosses `spawn_blocking` and plain threads, where a current span is lost; the meter already handles that. The numbers also agree with the Performance tab. |
| 3 | HTTP client of the exporter | **Blocking `reqwest` client.** The SDK exports from threads of its own without a Tokio runtime, where the async client does not work. Do not enable the `reqwest-client` feature: it takes priority over the blocking one. |
| 4 | Operations switched off in the Performance tab | **Not exported either**, whether through `[performance] exclude` or the tab's switch. They are not measured at all. The manual has to say so, because the switch then also leaves a gap in the monitoring system. |
| 5 | Labels | Only closed sets: operation, backend, outcome, direction. **Never UIDs, addresses, paths or error texts.** The AE title is opt-in (`peer_label`), because any caller can invent one and each adds time series. |
| 6 | Configuration mistakes in `[otel]` | Log an error and run **without** telemetry, as for `[admin]`. Monitoring must not take DICOM service down. |
| 7 | Audit trail | **Not part of this.** It has its own path with guaranteed delivery (ADR-26); OTLP drops data when the collector is away. |

## Configuration

```toml
[otel]
enabled = true
# Base address of the collector; /v1/metrics, /v1/traces, /v1/logs are appended.
endpoint = "https://collector.example:4318"
# Sent with every export, for collectors that want a token. Secret.
headers = { Authorization = "Bearer ..." }
# CA or the collector's own certificate; without it the OS store.
tls_ca_cert = "collector-ca.pem"
interval_secs = 60
# Label operations with the calling AE title. Adds one set of series per peer.
peer_label = false

# Part C
traces = false
sample_ratio = 0.1
propagate = false

# Part D
logs = false
log_level = "warn"
```

Resource attributes identify the instance: `service.name = "dicom-gateway"`,
`service.version`, `service.instance.id` (from `config::instance_name`),
`host.name`, and the top-level `name` as `dicom_gateway.instance.name`.

The SDK also reads `OTEL_*` environment variables. `config.toml` wins for the
endpoint; for headers the environment wins, which is the SDK's rule.

## Part A — Search values out of the log

Arc42 §8.9 says that no patient-identifying values are logged. Before this part
that was not true. A search by `PatientName` or `PatientID` was written out here:

| Place | Level | What |
|---|---|---|
| `dicomweb/server/qido/handlers.rs`, study and series search | info | `params = ?params` |
| `dicomweb/server/qido/handlers.rs`, instance search | info | raw query string |
| `dicomweb/client/qido.rs` `log_request` | info | every filter with its value |
| `dicomweb/client/retry.rs` | info, warn, debug | `resp.url()` with the query |
| `dicomweb/server/mod.rs` `limit_concurrency` | warn | `request.uri()` with the query |
| `TraceLayer::new_for_http()`, DICOMweb and admin server | debug | URI in the request span |
| `dimse/scp/cfind.rs` | debug | identifier values |
| `fhir/backend_push.rs` | debug | search URLs with the patient identifier |
| `dicomweb/client/mod.rs` `request_failed`, `check_status` | error | the backend URL inside the error message, which **also went to the client** |
| `fhir/backend_push.rs`, failed patient lookup | warn | the URL in the error, and the fallback ID derived from the Patient ID |
| `fhir/subscription.rs` | debug | patient ID and subscription criteria |
| `dicomweb/server/auth.rs`, refused request | warn | the ID in `/fhir/Patient/{id}` |

The last four were found during implementation.

What was done:

- `src/redact.rs` holds the one list of parameters whose values may be shown.
  The Performance and Associations tabs use it too. Names stay visible, also at
  debug level.
- Every place above goes through it. `TraceLayer` opens its span with
  `redact::request_span`.
- `reqwest` and `hyper` need no cap: reading their source, the debug output
  names hosts, not URLs. The one exception in `hyper-util` is for a request URI
  that is not absolute, which `reqwest` does not produce.
- Three tests in `dicomweb/server/tests.rs` search for a marker name at every
  level with a debug log captured: against a backend that answers, one that is
  busy and one that cannot be reached. The DIMSE and FHIR places have no such
  test.

Log files written before the update still contain such values until
`retain_days` removes them. The release notes should say so.

## Part B — Metrics

Built as described below, with these differences:

- No `metrics` switch: metrics are the only signal so far, so `enabled` does it.
- The exporter does not follow redirects, because `reqwest` would take the
  configured headers along to another host.
- Failed exports are not retried within an interval. The values are running
  totals, so the next export makes up for a lost one.
- An outage is logged once when it starts and once when it ends. The SDK's own
  messages were two lines per interval.
- `[otel] tls_ca_cert` is watched for renewal. The check before the restart only
  reads the PEM file, because the blocking client cannot be built there.
- Of the background tasks, a failing FHIR push was verified live. The hooks for
  notifications, pipeline batches and dropped events have no test of their own.

### 1. Dependencies and module

`opentelemetry`, `opentelemetry_sdk` and `opentelemetry-otlp` at 0.33, the last
with `default-features = false` and
`["http-proto", "reqwest-blocking-client", "metrics"]`. The crates release
together and break often, so group them in Dependabot.

New module `src/telemetry.rs`:

```rust
/// Start exporting, or `None` when `[otel]` is off or unusable.
pub(crate) fn start(config: &Config, config_path: &Path, gateway: &Arc<GatewayState>) -> Option<Telemetry>;

impl Telemetry {
    /// Send what is left and stop, within `limit`.
    pub(crate) fn stop(self, limit: Duration);
}
```

The TLS client comes from `backend::tls`, which needs a blocking counterpart of
`reqwest_builder`, so that pinning a self-signed certificate works as it does
for the other outbound connections.

### 2. Recording

`PerfRecorder` gets a `OnceLock<Instruments>`, set by `telemetry::start`. The
instruments are fed in `record_op_from` and `record_assoc`, **before** the
recorder's lock is taken. Recording only adds to counters in memory; sending
happens on the SDK's thread.

| Instrument | Type | Labels |
|---|---|---|
| `dicom_gateway.operation.duration` | histogram, s | `operation`, `backend`, `outcome`, (`peer`) |
| `dicom_gateway.operation.phase.time` | counter, s | `operation`, `backend`, `phase` = receive / backend / delivery / script / gateway |
| `dicom_gateway.operation.instances` | counter | `operation`, `backend` |
| `dicom_gateway.operation.io` | counter, By | `operation`, `backend` |
| `dicom_gateway.association.duration` | histogram, s | `direction`, `purpose`, `outcome` |
| `dicom_gateway.backend.request.duration` | histogram, s | `request`, `outcome` |
| `dicom_gateway.backend.request.retries` | counter | `operation` |
| `dicom_gateway.background.duration` | histogram, s | `task`, `outcome` = success / failure |
| `dicom_gateway.background.dropped` | counter | `task` |
| `dicom_gateway.associations.active` | gauge | – |
| `dicom_gateway.requests.active` | gauge | `kind` = http / scu / dicomweb_backend / archive |
| `dicom_gateway.certificate.expiry` | gauge, s until expiry | – |
| `dicom_gateway.audit.dropped` | counter | – |

- Label values are the existing `id()` strings (`c_find`, `wado_series`,
  `success`, …). They become a public interface: renaming one breaks dashboards.
- The number of operations is the histogram's count; it gets no counter.
- Histogram limits in seconds: 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1,
  2.5, 5, 10, 30, 60, 300. The SDK's defaults are made for milliseconds.
- Gauges are read from `GatewayState` at each export and must hold only a `Weak`
  reference to it.
- The certificate gauge covers the frontend certificate and reuses the validity
  parsing in `cert_watch.rs`. The audit counter needs a look at what the spool
  already counts.
- Refused associations never carry a `peer` label, even with `peer_label` on.

### 3. Background work

| `task` | One measurement is | Where |
|---|---|---|
| `fhir_push` | one study pushed | `push_study` in `src/fhir/backend_push.rs` |
| `fhir_notification` | one notification delivered to a subscriber | `deliver` in `src/fhir/subscription.rs` |
| `pipeline_store` | one emitted batch stored; a failure if any instance failed | `store` in `src/pipeline/mod.rs` |

- These go straight to the instruments, **not** through `PerfRecorder`. They
  have no client and no phases, and would need a new kind of row in the
  Performance tab. That can follow later if it is wanted there.
- `push_study` logs its errors and returns nothing. It has to return a
  `Result`, logged by the caller, so that the outcome is known in one place.
- Events dropped because a FHIR task fell behind (`RecvError::Lagged`) have no
  duration, so they go to `dicom_gateway.background.dropped`, by the number the
  channel reports. Each is a push or notification that never happened.
- Patient operations are not included: they are started by a person who sees
  the result on the Patients page.

### 4. Start and stop

- **Start** in both `main.rs` and `service.rs`, after `config::validate` and
  before the Tokio runtime is created. The blocking client must not be created
  or dropped inside the runtime.
- **Stop** after `block_on` has returned and the archive is checkpointed, but
  before `restart_process()` (which replaces the process without running
  destructors) and before the Windows service reports `Stopped`.
- **Limit: 3 seconds.** The SDK's metrics provider ignores the timeout it is
  given and waits up to 5 seconds, so `stop` runs it on a thread and stops
  waiting after the limit. An unreachable collector must not hold up every
  config save.

### 5. Around it

- `[otel] tls_ca_cert` is read once at startup, so add it to the watched files
  and checks of plan 49.
- The config editor leaves unknown tables alone, so `[otel]` survives a save.
  Check that `headers` is masked wherever the admin UI shows the configuration.
  A form for the section is not part of this plan.
- The exporter's own errors go to the normal log. Confirm that a collector that
  is down for a day does not flood it: one line per failed interval is fine.

### 6. Tests

- With the SDK's in-memory exporter: one finished C-FIND and one failed
  WADO-RS give the expected series and labels.
- A FHIR push against a server answering 500, and a pipeline batch the backend
  refuses, each count as one failed background task.
- No exported label contains a UID, address or AE title with the defaults.
- With `wiremock` as collector: metrics arrive at `/v1/metrics` with the
  configured header, also when the gateway is stopped before the first interval.
- Collector that refuses connections, and one that accepts and never answers:
  the gateway starts, serves and stops within the limit.
- An invalid `[otel]` section logs an error and the gateway still serves.

### 7. Live check

Run the `grafana/otel-lgtm` container next to a scratch instance, send C-FIND,
C-GET, QIDO-RS and WADO-RS, and compare the counts with the Performance tab.
Then change the configuration under load and check that nothing is missing
around the restart. Windows needs its own run as a service.

## Part C — Traces

- **One span per operation**, with the existing phases as attributes.
  **One child span per backend request**, with kind, status and retries.
- **Creating them:** the SDK assigns span IDs itself, and a request must carry
  the ID of its own span. The backend span therefore starts with the
  `BackendRequest` and ends when that is dropped. The operation's span is
  started by `PerfRecorder::trace` as soon as its kind is known, dated back to
  `started_wall`, and ended in `record_op_from`.
- **One child span per association to a C-MOVE or SEND-RS destination**, with
  setup time, instances, bytes and outcome. A slow destination is a likely
  reason to look at a trace at all. `CStoreTarget::assoc_meter` in `src/push.rs`
  gets the operation's `OpMeter`, and `AssocMeter` ends the span when dropped.
  This covers parallel and supplementary associations too.
  - Associations to the DIMSE **backend** get no span of their own. They are
    pooled and can outlive the operation that opened them (plan 38); the
    backend request span already shows the time spent.
  - SEND-RS over STOW-RS opens no association. Its delivery stays a sum.
- **One root span per background task** from part B. Where a pipeline batch
  follows from one association, the span records that association's ID, as the
  operations do, rather than becoming their child: it may start long after
  they ended. An `on_settled` batch belongs to no association.
- **Archive, delivery and script times stay sums**, as attributes. A span for
  each database query and file read would give thousands per study and say
  little more.
- **Contents:** no UIDs, paths or error texts. `RequestRow::path` is already
  redacted but still contains study UIDs, so it is not used.
- **`propagate`** reads `traceparent` from DICOMweb requests and sends it to the
  DICOMweb backend. It is off by default: on a public instance any client could
  otherwise decide what gets sampled, and backends of other parties would
  receive our trace IDs.
- **DIMSE** has no standard field for a trace ID. A trace ends at a DIMSE peer
  and starts anew at a DIMSE caller.
- **Log lines** are not linked to traces. Because the traces do not use
  `tracing` spans, the link would need the trace ID on every log call.
- **Sampling** is decided at the start of an operation, so "keep every failed
  one" is not possible here. The collector can do that with tail sampling if
  `sample_ratio` is 1.

## Part D — Log export

Built as described below, with these additions:

- The export is created before `init_logging`, as it becomes a layer of it. A
  failure is kept and reported by `telemetry::start`, once for the whole
  section: a mistake in `[otel]` switches off all three signals.
- The excluded targets also cover `h2`, `tower`, `tokio`, `mio` and `want`, and
  hold even if `log_level` names one of them.
- When the configuration is refused, the line saying so is sent before the
  process ends. On a normal stop the export ends last, after the reason for a
  restart or a failure is logged.
- `attach` sets up logging too, but exports nothing.

- `opentelemetry-appender-tracing` as another layer in `init_logging`, with a
  filter of its own (`log_level`).
- **Requires part A.**
- Exclude the targets `opentelemetry*`, `reqwest`, `hyper` and `rustls` from
  this layer. Otherwise sending a log line produces new log lines.
- Logging is set up before the configuration is validated, so an `[otel]`
  mistake has to be reported after `init_logging`.

Where the log files are reachable, a collector's `filelog` receiver does the
same without any change to the gateway. That is the preferred way.

## Documentation

| Document | Change |
|---|---|
| Manual 03, 06 | `[otel]` reference; what is exported, example alerts (failure rate, failed FHIR pushes, refused associations, certificate expiry) |
| Manual 07 | Switching an operation off also stops its export |
| Arc42 §8.9, §9 | Telemetry path; new ADR for decisions 1–4 |
| STRIDE | New outbound connection carrying operational metadata; `headers` as a secret |

## Not included

- **A Prometheus `/metrics` endpoint.** It would suit a site that only runs
  Prometheus, and could use the same recording points. It needs an answer to
  how the scraper logs in to the admin server, so it is a separate decision.
- Ready-made dashboards.
- Measuring archive browser traffic, which is deliberately not recorded.

## Open questions

1. **What receives the data?** Part B was built for a collector or an
   OTLP-capable system. A site with Prometheus alone needs a collector in
   between, or the `/metrics` endpoint above.
2. ~~Is part D wanted?~~ Built, off by default.
