---
name: run
description: How to start scratch dicom-gateway instances (local archive, and relays in front of it) and exercise them with DCMTK and curl. Use when a change must be tried in a running gateway, or to tell someone how to start one.
---

# Running a scratch gateway

Never use an existing deployment, its config or its archive. Put everything in a new
scratch folder, bind to `127.0.0.1`, and check first that the ports are free
(`ss -ltn`). Relative paths in a config resolve against the config's folder, so the
archive and `logs/` stay in there too.

```
cargo build --bin dicom-gateway
target/debug/dicom-gateway --no-tui --config <scratch>/archive.toml
```

Run it in the background and stop it afterwards. `--config` goes **before** a
subcommand: `dicom-gateway --config X attach --json` prints the live state once.

## Configs

`archive.toml`: both frontends and the admin UI over a local archive.

```toml
[frontend]
mode = "both"                  # only valid with the archive backend
[frontend.scp]
ae_title = "ARCHIVE"
host = "127.0.0.1"
port = 21112
[frontend.dicomweb]
bind_addr = "127.0.0.1:25136"
path = "/dicomweb"
[backend]
mode = "archive"
[archive]
dir = "store"
accept_any_aet = true
[log]
level = "debug"
file = true
[admin]
enabled = true
bind_addr = "127.0.0.1:28443"
```

`web-to-dimse.toml`: DICOMweb in front, the archive above as the PACS.

```toml
[frontend]
mode = "dicom_web"
[frontend.dicomweb]
bind_addr = "127.0.0.1:25137"
[backend]
mode = "dimse"
[dimse_client]
host = "127.0.0.1"
port = 21112
calling_ae_title = "RELAY"
called_ae_title = "ARCHIVE"
max_connections = 4
```

`dimse-to-web.toml`: DIMSE in front, the archive above as the DICOMweb server.

```toml
[frontend]
mode = "dimse"
[frontend.scp]
ae_title = "RELAY"
host = "127.0.0.1"
port = 21113
[backend]
mode = "dicom_web"
[dicomweb]
base_url = "http://127.0.0.1:25136/dicomweb"
```

A gateway as the PACS hides mistakes both sides share. For changes to outbound DIMSE,
also use DCMTK's `dcmqrscp`.

## Test data

Use generated data, not patient data. With `i.dump`:

```
(0008,0016) UI =SecondaryCaptureImageStorage
(0008,0018) UI [1.2.826.0.1.3680043.2.1125.1.3]
(0008,0060) CS [OT]
(0010,0010) PN [Test^Scratch]
(0010,0020) LO [SCRATCH1]
(0020,000d) UI [1.2.826.0.1.3680043.2.1125.1.1]
(0020,000e) UI [1.2.826.0.1.3680043.2.1125.1.2]
```

```
dump2dcm i.dump i.dcm
storescu -aec ARCHIVE 127.0.0.1 21112 i.dcm
```

The archive drops a second copy of the same SOP Instance UID; use a new UID or a new
archive folder to store again.

## Exercising it

```
echoscu -aec ARCHIVE 127.0.0.1 21112
findscu -S -aec RELAY -k QueryRetrieveLevel=STUDY -k StudyInstanceUID 127.0.0.1 21113
getscu  -S -aec RELAY -od got -k QueryRetrieveLevel=STUDY -k StudyInstanceUID=<uid> 127.0.0.1 21113

curl -H 'Accept: application/dicom+json' http://127.0.0.1:25137/dicomweb/studies
curl -o out.bin -H 'Accept: multipart/related; type="application/dicom"; transfer-syntax=*' \
     http://127.0.0.1:25137/dicomweb/studies/<uid>

curl http://127.0.0.1:28443/api/snapshot    # live state
curl http://127.0.0.1:28443/api/perf        # operation timing
```

- A gateway that refuses its config says why on stderr and exits.
- Changing the config file restarts the process.
- DCMTK keeps Nagle's algorithm on, which adds about 40 ms per message. Set
  `TCP_NODELAY=1` in its environment before comparing speeds.
- A pipeline script can be tried without a gateway:
  `dicom-gateway --config X pipeline-test --ae <AE> --out <dir> <files>`.
