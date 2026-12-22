# dicom-gateway

Service that translates between DIMSE and DICOMweb, with a local archive, an admin
web UI and a tray application. Rust 2024 (toolchain pinned in `rust-toolchain.toml`),
tokio, axum, dicom-rs 0.10, rustls, SQLite. One crate: a library and two binaries,
`dicom-gateway` and `dicom-gateway-tray`.

Read before a larger change: `doc/arc42/05_building_block_view.md` (modules),
`08_crosscutting_concepts.md`, and `09_architecture_decisions.md` (why things are as
they are). If the code contradicts this file or those documents, say so.

## Architecture

Frontends (DIMSE SCP, DICOMweb, FHIR) reach the backends (DICOMweb server, PACS over
DIMSE, local archive) only through `BackendTrait` / the `Backend` enum.

- `src/main.rs`: startup, config watcher, restart. `src/service.rs`: Windows service.
- `src/dimse/scp/`: inbound DIMSE. `handler.rs` accepts a connection,
  `association.rs` runs it, one file per service. `src/dimse/scu/`: outbound DIMSE.
- `src/dicomweb/server/`: inbound DICOMweb, one folder per service.
  `src/dicomweb/client/`: outbound DICOMweb. Shared Part-10, JSON and media-type code
  sits directly in `src/dicomweb/`.
- `src/backend.rs`, `src/backend/`: the trait, its three implementations, the retrieve
  cache and the association pool.
- `src/archive/`: SQLite index plus Part-10 files. `src/fhir/`: FHIR over the archive.
- `src/push.rs`: retrieve and deliver, shared by C-MOVE, SEND-RS and archive browser.
- `src/pipeline/`: Rhai scripts run on C-STOREs, chosen by called AE title.
- `src/perf.rs`, `src/perf/`: operation timing. `src/telemetry.rs`, `src/telemetry/`:
  OpenTelemetry export of those measurements.
- `src/tui/state.rs`: `GatewayState`, the live state behind the TUI, observe endpoint
  (`src/observe/`) and admin UI. `src/tui/wire.rs` is the only conversion to
  `src/snapshot.rs`.
- `src/admin/`: admin UI. `src/archive_browser/`: archive browser, on its own port.
  Both serve plain HTML, CSS and JS from `assets/`, without a build step.
- `src/config.rs`, `src/config/`: typed configuration, one file per section, and
  `validate`. `src/config_edit/`: editing a config file without losing comments, shared
  by the admin UI and the tray.
- `src/audit/`: ATNA audit trail and repository. `src/bin/service_gui/`: the tray.
- `doc/`: manual, arc42, conformance statement (`dcs`), threat analysis (`stride`),
  `openapi.yaml`. `src/doc/plan-NN-*.md`: implementation plans.

**Library or binary?** `src/lib.rs` holds what the tray also needs. `config.rs`
(with `config/`), `auth.rs` and `backend/tls.rs` are compiled into **both** the library and the gateway
binary, so `crate::config::Config` and `dicom_gateway::config::Config` are different
types there. Those files may only use modules that exist in both crates. The
rest of the library is reached from the gateway binary as `dicom_gateway::…`; don't
declare it again with `mod` in `main.rs`.

## Invariants (bugs live here)

Credentials and access
- **The archive checks tokens, the other backends relay them.** A relaying backend gets
  the client's own token; the configured `auth_token` is used only when the client sent
  none. Never replace a client's token with it.
- **Nothing is shared across tokens.** Retrieve cache entries and pooled associations
  are keyed by credential. A new cache or pool must be too, or it hands one caller data
  that was only checked for another.
- **The peer's identity comes from `PresentedIdentity`** (`dimse/auth.rs`).
  `user_variables()` on a server association returns the gateway's own answer.
- **TLS and client authentication fail closed.** A broken setting refuses the listener;
  it never falls back to a weaker mode. The admin UI never trusts the gateway CA.
- **Admin, observe and telemetry problems never stop DICOM service.** They are logged,
  and the gateway keeps running.

Patient data
- **No patient data in logs, errors or telemetry.** Anything that logs a request, URL or
  matching key goes through `src/redact.rs`. Metric labels and trace attributes come
  from closed sets: no UIDs, addresses, paths or error texts.
- Audit events go through `src/audit/`, never through `tracing`. A new way to read,
  change, send or delete patient data needs its audit event.

DIMSE
- **Blocking calls stay off the async workers.** dicom-ul, SQLite and Rhai are
  synchronous: use `block_in_place` or `spawn_blocking`.
- **Set `TCP_NODELAY` on every socket**: `dimse::disable_nagle` for DIMSE, `tap_io` or
  `NoDelayAcceptor` for HTTP listeners. Without it each small message can wait 40 ms.
- **Release the association slot before sending A-RELEASE-RP.** Clients reconnect at
  once and would be refused. Record every refusal, or images go missing unexplained.
- **Encode for the accepted context.** Identifiers go through `identifier_for_context`;
  a PACS that accepted Explicit VR may drop the connection on Implicit bytes.
- **At most 128 presentation contexts.** Build storage proposals with
  `StorageContexts`. A C-GET also needs the SCP role (`apply_scp_roles`).
- Send the C-STORE response before any recording, audit or notification work.

Streaming
- **Stored and relayed datasets stay byte-identical.** Transcode only where an instance
  is sent and the peer accepted another syntax.
- **Never collect a whole study in memory.** Retrieves stream over a channel, bounded by
  the byte budget in `backend/readahead.rs`. A failure midway must be visible to the
  receiver (failed count, missing closing boundary), never look like a complete answer.

Archive
- **The files are the truth, the index can be rebuilt.** Store: write the file, then the
  row. Delete: remove the file, then the row. The other order loses or resurrects
  instances at the next start.
- **The first copy of a SOP Instance UID wins.** A re-send is dropped
  (`Stored::AlreadyStored`) and triggers no change entry or notification. Otherwise it
  would undo a patient correction.
- **Attributes are rewritten only through `archive/modify.rs`**, which leaves all other
  bytes alone and records the previous values.
- **The `/changes` sequence never goes backwards**, and dropped changes are always
  reported as `truncated`.
- Schema changes are additive and run at startup on existing archives.

Web UI
- **All links, fetches and redirects are relative**, so the UI works behind a path
  prefix. This relies on every page being one level deep.
- The content security policy forbids inline scripts and styles. State-changing requests
  need the CSRF token: a header on `fetch`, a hidden field in a form, which its handler
  must check itself. Text from configs or DICOM must be HTML-escaped.

## Conventions

- **At most 800 lines of non-test code per file** (Rust, JS, CSS). Split by topic before
  a file passes that, with re-exports so callers keep their paths; `src/perf.rs` and
  `src/perf/` show the shape. Several older files are still over the limit (issue #32):
  don't add a new topic to them. Keep moves in a commit of their own.
- Larger test modules go in their own file (`tests.rs` or `#[path = "…_tests.rs"]`).
  Test files have no line limit.
- Keep functions readable in one piece: give each service, config section or page part
  its own function instead of extending a long `match` or form.
- Look for an existing helper before writing one. Share logic when a fix to one copy
  would be missed in the other; leave small, harmless repetition alone.
- The admin main page and the archive browser are ES modules: `app.js` and
  `browser.js` wire up what the other `assets/*.js` export. A new module needs its
  entry in `APP_MODULES` (`admin/server.rs`) or `BROWSER_MODULES`
  (`archive_browser/mod.rs`). A module cannot assign to an imported variable, so
  state lives in the module that changes it. The admin stylesheets are listed in
  `STYLESHEETS`, in cascade order: a page may leave one out but never change the
  order. The other admin pages' scripts are still one scope each, where a second
  function with the same name silently replaces the first.
- **Don't run `cargo fmt`.** The code isn't rustfmt-formatted, so it would rewrite the
  whole repository. Match the surrounding style.
- New Rust files start with the licence header, then a `//!` comment saying what the
  module is for. Comments explain why, not what.
- Use tags from `dicom_dictionary_std::tags`. Missing or malformed attributes from
  outside are handled, never a panic.
- **A new config key** touches its section in `config/` (with a default that keeps old
  files valid), `config/validate.rs`, `config/paths.rs` if it is a path,
  `config_edit/draft/` (`read.rs` and `write.rs`), `admin/form/` (the sub-tab's
  section function and its `apply_…`) and `doc/manual/03_configuration_reference.md`.
  A key missing from one direction is silently lost on save. `[observe]` and `[admin]`
  are deliberately not editable from the browser.
- **The snapshot format** (`src/snapshot.rs`) grows by new fields with
  `#[serde(default)]`, so a tray and a service of different builds still connect.
  Raise `PROTOCOL_VERSION` only when a field is renamed, removed, retyped or changes
  meaning; the tray and `attach` then refuse the other version.
- Non-standard extensions are off by default, archive-only and named as non-standard.
- dicom-rs workarounds are commented where they are used.

## Workflow

- Stay on the current branch. Create branches, commit and push only when asked. `main`
  takes pull requests only.
- Before handing over code, run what CI runs on Linux and Windows:
  `cargo test` and `cargo clippy --all-targets -- -D warnings`. `tools/readbench` is a
  separate crate and not covered. Say so if Windows-only code was not compiled.
- Tests need no network, PACS or fixtures from your machine. Anything that does is
  `#[ignore]`d. Tests on timing compare with measured latency, not fixed limits.
- Try DIMSE client changes against a local DCMTK `dcmqrscp`, never against a clinical
  PACS. Use a scratch folder with its own config and free ports for live tests, never a
  running deployment.
- **Web UI and tray changes are tested by the maintainer.** Check the API with `curl` and
  hand over a short list of what to look at. Don't automate a browser.
- Larger features get a plan in `src/doc/` first. Afterwards, note in it what was built
  differently, and update the manual, arc42 (an ADR for a lasting decision), `stride`
  for new exposure, and `dcs` / `openapi.yaml` for changed DICOM or HTTP behaviour.
