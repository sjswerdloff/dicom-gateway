---
name: verify
description: How to verify a change in dicom-gateway before it is committed - tests, clippy, a live check against a scratch instance, and the checklist handed over for UI changes. Use after implementing any nontrivial change.
---

# Verifying a change

## 1. Always

```
cargo test
cargo clippy --all-targets -- -D warnings
```

CI runs the same on Linux and Windows. Don't run `cargo fmt`. For `tools/readbench`,
run the commands in its own folder.

Code under `#[cfg(windows)]` is not compiled on Linux: say that it is unverified.

## 2. Changed behaviour on the wire

Try it on scratch instances (skill `run`), with the frontend and backend combination it
affects. Compare with the build before the change when it fixes a bug: the old one should
show it. Look at the log for warnings and errors as well as at the answer.

| Changed | Also check |
|---|---|
| Outbound DIMSE | DCMTK `dcmqrscp`, not only the gateway's own archive |
| Retrieve or store | Bytes unchanged; a failure midway is reported, not hidden |
| Authentication, tokens | With a token, without one, and with a wrong one |
| Archive | Restart on an existing archive; a re-sent instance |
| Config keys | An old config still starts; a save in the web editor keeps the key |
| Logging, telemetry | No patient name, ID or birth date in the output |

## 3. Web UI and tray

The maintainer tests these by hand; don't automate a browser. Check the pages and the
API with `curl`, then hand over a short list:

1. which instance or config to use, and how to get data into it,
2. what to click,
3. what should be seen, including what must not have changed.

## 4. Report

Say what was run and what it showed, and what was not tested. Also check that no file
grew past 800 lines of non-test code, and that the documents named in `CLAUDE.md` under
*Workflow* are up to date.
