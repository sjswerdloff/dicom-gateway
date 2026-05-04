# C-GET Large PDU Issue — Analysis

Hey Christof,

Stuart asked us to take a look at the C-GET issue you reported: "C-GET messages larger than the default PDU size seem to have an issue. I only receive garbage."

We traced through the full code path — SCP handler, `send_data_chunked`, `collect_pdata`, the patched dicom-ul PDU reader/writer, and the association negotiation. Here's what we found.

## Finding 1: `send_data_chunked` over-subtracts the PDV overhead

**File:** `src/dimse/scp/handler.rs:1008`

```rust
let chunk_size = max_pdu_length.saturating_sub(12).max(512);
```

The `max_pdu_length` parameter here comes from `assoc.requestor_max_pdu_length()` (line 883), which is the DICOM Maximum Length value from the A-ASSOCIATE-RQ — i.e., the **variable field** length, already excluding the 6-byte PDU header.

The formula subtracts 12 (PDU header 6 + PDV header 6), but only the PDV header needs subtracting since the PDU header is already excluded. This makes each chunk 6 bytes smaller than it should be.

On its own, this doesn't cause corruption — it just means slightly more PDUs on the wire than necessary. But combined with the `encode_pdu` validation in the server's `send()` method (server.rs:995-999), there's a tighter relationship:

```rust
encode_pdu(&mut self.write_buffer, pdu, self.requestor_max_pdu_length + PDU_HEADER_SIZE)?;
```

This adds `PDU_HEADER_SIZE` back for validation. The math works out: chunks are smaller than the limit, so no error. But the asymmetry between "subtract 12 in chunking" and "add 6 in validation" means the actual intent is unclear, and we should nail down exactly what `requestor_max_pdu_length` represents at each usage site.

**Suggested fix:**

```rust
let chunk_size = max_pdu_length.saturating_sub(PDV_HEADER_SIZE as usize).max(512);
```

Where `PDV_HEADER_SIZE = 6` (4-byte item length + 1-byte presentation context ID + 1-byte message control header).

## Finding 2: `collect_pdata` silently drops non-matching PDVs

**File:** `src/dimse/scu/cget.rs:69-94`

```rust
fn collect_pdata(assoc, want) -> Result<(u8, Vec<u8>)> {
    loop {
        match assoc.receive()? {
            Pdu::PData { data } => {
                for item in data {
                    if item.value_type == want {
                        // ... extend buf, return if is_last
                    }
                    // else: SILENTLY DROPPED
                }
            }
        }
    }
}
```

If a P-DATA-TF PDU contains PDV items of **different types** (e.g., both a Command PDV and a Data PDV), `collect_pdata` picks up the ones matching `want` and silently discards the rest. The discarded PDVs are lost forever — the next `assoc.receive()` gets the next wire PDU, not the dropped items.

This matters because `execute_cstore` in `src/dimse/scu/cstore.rs:74-92` does exactly this for small payloads:

```rust
if cmd.len() + dataset_bytes.len() < max_pdu {
    assoc.send(&Pdu::PData {
        data: vec![
            PDataValue { value_type: Command, is_last: true, ... },
            PDataValue { value_type: Data, is_last: true, ... },
        ],
    })
```

If a PACS packs Command + Data in a single P-DATA (valid per DICOM PS3.8), the receiver's `collect_pdata(want=Command)` returns the Command and discards the Data. The subsequent `collect_pdata(want=Data)` then reads the WRONG PDU from the wire.

Currently the broker's own SCP sends command and data in **separate** P-DATA PDUs (via separate `send_command` + `send_data_chunked` calls), so broker-to-broker C-GET wouldn't hit this. But a third-party PACS that packs them together would trigger it.

## Finding 3: Existing test doesn't exercise large payloads

**File:** `src/dimse/scp/handler.rs:1289-1327`

The `cget_handler_sends_cstore_sub_operations` test uses `bytes: vec![]` (empty datasets). It never exercises the chunking path in `send_data_chunked`, nor does it verify that reassembled data matches what was sent.

## Reproducing the Issue

The test below creates a 100KB synthetic dataset (well above DEFAULT_MAX_PDU of ~16KB) and verifies round-trip integrity through the C-GET → C-STORE sub-operation path.

Add this to `src/dimse/scp/handler.rs` inside `#[cfg(test)] mod tests`:

```rust
#[tokio::test(flavor = "multi_thread")]
async fn cget_large_dataset_round_trip() {
    // Synthetic dataset: 100KB of patterned bytes (larger than DEFAULT_MAX_PDU ~16KB).
    // The pattern makes corruption visually obvious in hex dumps.
    let large_dataset: Vec<u8> = (0..102_400u32).map(|i| (i % 251) as u8).collect();
    let expected = large_dataset.clone();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let scu = std::thread::spawn(move || {
        let mut assoc = establish_association_cget(&scu_cfg(addr.port())).unwrap();
        let pc_id = find_study_root_get_pc(&assoc).unwrap();
        let id = crate::dimse::scu::encode::encode_identifier_dataset(&[
            (0x0008, 0x0052, crate::dimse::scu::encode::encode_str("STUDY")),
            (0x0020, 0x000D, crate::dimse::scu::encode::encode_uid("1.2.3")),
        ]);
        let results = execute_cget(&mut assoc, pc_id, 1, id).unwrap();
        assert_eq!(results.len(), 1, "Expected exactly 1 instance");

        let received = &results[0].dataset_bytes;
        assert_eq!(
            received.len(),
            expected.len(),
            "Dataset size mismatch: got {} bytes, expected {}",
            received.len(),
            expected.len()
        );
        assert_eq!(
            received, &expected,
            "Dataset content mismatch — received garbage. \
             First differing byte at position {}",
            received.iter().zip(expected.iter())
                .position(|(a, b)| a != b)
                .unwrap_or(received.len())
        );

        assoc.release().unwrap();
    });

    let stream = tokio::task::spawn_blocking(move || listener.accept().unwrap().0)
        .await
        .unwrap();
    let instances = vec![InstanceData {
        sop_class_uid: CT_STORAGE.to_string(),
        sop_instance_uid: "1.2.3.4.999".to_string(),
        transfer_syntax: IMPLICIT_VR_LE.to_string(),
        bytes: large_dataset,
    }];
    let (backend, _) = test_backend(true, vec![], false, instances);
    let broker = test_broker();
    let guard = broker.register_scp_assoc("127.0.0.1:0".to_string());
    handle_connection(stream, &test_config(), &backend, None, guard)
        .await
        .unwrap();
    scu.join().unwrap();
}
```

Run with:

```bash
cargo test cget_large_dataset_round_trip -- --nocapture
```

If the bug is in the chunking/reassembly path, this test will fail with a clear message showing the first byte position where the received data diverges from the expected data.

## Test Results

We added both tests directly to `src/dimse/scp/handler.rs` and ran them:

```
cargo test "dataset_round_trip" -- --nocapture

running 2 tests
test dimse::scp::handler::tests::cget_small_dataset_round_trip ... ok
test dimse::scp::handler::tests::cget_large_dataset_round_trip ... ok
```

**The broker's own chunking path is correct.** `send_data_chunked` → `collect_pdata` round-trips 100KB of data through multiple P-DATA PDUs without corruption.

This eliminates Finding 1 as the cause (subtracting 12 vs 6 makes chunks smaller but doesn't corrupt data).

## So Where's the Garbage Coming From?

Since the broker-to-broker path works, the issue is in how the broker interacts with **external PACS**. The most likely culprits:

1. **Finding 2 (collect_pdata dropping PDVs)** — if the PACS you're testing against packs Command + Data PDVs in a single P-DATA-TF (valid per DICOM PS3.8), `collect_pdata` silently drops whichever type it's not looking for. The subsequent read gets the wrong PDU. This would produce garbage that looks like misaligned DICOM data.

2. **Transfer syntax mismatch** — if the stored TS doesn't match the negotiated TS, `do_cstore_subop_raw` (line 872-877) transcodes the data. If the PACS sends data in a TS the broker doesn't properly support, the decode→re-encode corrupts pixel data.

3. **The PACS sends PDUs larger than negotiated** — if `strict` is false on the receiving side (which it is for PDataReader, line 291: `read_pdu(&mut buf, self.max_data_length, false)`), oversized PDUs are silently accepted. But if there's a buffer boundary issue in how the BufReader/BytesMut interaction handles very large PDUs...

## What We Recommend

1. **Add tracing to `collect_pdata`** — log every PDU received: type, PC ID, data length, is_last flag. This will immediately show if a PACS is packing mixed PDV types or sending unexpected data.

2. **Fix `collect_pdata`** to buffer non-matching PDVs instead of dropping them. A `VecDeque<PDataValue>` that persists between calls would handle mixed-type P-DATA PDUs correctly. This is a correctness fix regardless of whether it's the current cause.

3. **Test with the specific PACS** — capture a Wireshark trace of the C-GET exchange and check whether the PACS sends Command+Data in a single P-DATA-TF, or sends oversized PDUs, or uses an unexpected transfer syntax.

4. **Fix `send_data_chunked`** — change the subtraction from 12 to `PDV_HEADER_SIZE` (6). Not the bug, but incorrect accounting that wastes 6 bytes per PDU.

Let us know what the test shows — happy to dig deeper.

Connor (and Stuart)
