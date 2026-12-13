# Portable fMP4 recovery

A host can keep a private output object and its latest checkpoint under one
exclusive lease on Native or WASM. Use the same backend and stable object ID
on every retry. Export the sealed object separately. A failed export leaves the
completed recording available for another attempt.

## Supported profile

| Dimension | Portable version 1 |
| --- | --- |
| Input | Ended, finite `EngineMode::Vod` snapshots for the complete presentation. Submit all selected inputs before starting the writer. |
| Tracks | MPEG-TS or fMP4, AVC and AAC-LC. One primary with embedded tracks, or video with one external AAC input. Select `EmbeddedAudio::Exclude` to replace embedded audio. Multiple inputs require a host waiter. |
| Encryption | Clear or complete AES-128 resources, including encrypted MAPs. Supply a stable provider version on every resolved key. |
| Timing | Strict AAC timestamps, fail on missing segments and timeline changes. No gaps, ranges, duration limit or restarts. Alignment and random access are checked during execution. |
| Output | A single fragmented MP4. Native and WASM both write zero creation and modification times in fragmented initialization headers for reproducibility. Classic output keeps its existing clock behavior. |

Live, EVENT, byte ranges, HEVC, Packed AAC, sample encryption, experimental GCM,
AAC repair, extra audio tracks, subtitles, splitting and classic finalization
are outside this store profile. Use [Native file recovery](engine.md#native-file-recovery)
for its broader profile. Borrowed writers, output factories and collected bytes
(including Blob wrappers) cannot resume. The capability query describes a
protocol. It cannot check permissions, lease validity or quota.

```rust
use hls_engine::{capabilities::*, playlist::InputId, EmbeddedAudio};
let input = InputCapability::new(InputContainer::TransportStream,
    InputEncryption::Aes128, vec![InputCodec::Avc, InputCodec::AacLc]);
let decision = query_capability(&CapabilityQuery::new(
    InputId::new("primary").unwrap(), input,
    OutputTarget::RecoverableFragmentedStore, EmbeddedAudio::Keep,
).with_resume(true));
assert!(decision.supported());
assert!(decision.requirements().contains(&CapabilityRequirement::StableKeyVersion));
```

## Starting and reopening

The host reads its latest atomic archive under the lease and can inspect
`is_finalizing()` before rebuilding network context. Keep the same input IDs,
track metadata, timeline options, anchors and requested durability. Provide
inert sources and a provider for offline recovery. The engine never reads media
or resolves a key during Finalizing or Completed verification.

```rust
use hls_engine::{*, crypto::key::KeySession, playlist::{InputId, PlaylistSnapshot}};

async fn record(
    store: &mut dyn RecoveryStore,
    archive: Option<&[u8]>,
    inputs: EngineInputs,
    keys: KeySession,
    snapshots: &[(InputId, PlaylistSnapshot)],
) -> EngineResult<EngineReport> {
    let options = EngineOptions::default().with_mode(EngineMode::Vod);
    let cp = archive.map(PortableCheckpoint::from_bytes).transpose()?;
    let offline = cp.as_ref().is_some_and(PortableCheckpoint::is_finalizing);
    let session = match cp {
        Some(cp) => EngineSession::restore_portable(inputs, keys, options, cp)?,
        None => EngineSession::new(inputs, keys, options)?,
    };
    if !offline {
        for (id, snapshot) in snapshots {
            session.handle().accept_snapshot(id, snapshot)?;
        }
    }
    session.write_recoverable_to_store(store, CheckpointDurability::Flush).await
}
```

The example above uses a single input. See the [Native demo](../examples/portable_demo.rs)
for multiple inputs and the [WASM bridge](../examples/portable_wasm.rs) for awaited
JS operations. Both build without serde or the default HTTP source.

## Host contract

1. Acquire the private task lease before reading either record. Fence **every**
   operation against revocation, including delayed writes. Keep the lease until
   outstanding work has drained or been fenced. A revision check alone protects
   only the checkpoint. Dropping a Rust future can leave a JS Promise running.
2. Return a read-only `StoreStatus` from `inspect`. Supply the exact length
   (`None` for absent), backend and object identity, seal state, actual latest
   archive and all capabilities. Check the archive limit before allocating.
   Represent offsets, lengths and revisions as checked u64 values. Use decimal
   strings or BigInt across JS boundaries. Refuse an inexact bridge up front.
3. For a new task the engine requires both records absent. It commits revision
   one with a zero prefix, then calls exclusive `create`. Only a matching intent
   authorizes creation during recovery. Never replace a pre-existing object.
4. Each initialization or complete fragment boundary uses ordered
   `append(expected_offset, bytes)` calls, then `persist(length, durability)`,
   then atomic `commit_checkpoint(expected_revision, checkpoint)`. Return the
   exact positive short-write count or fail. Check the actual length at each
   append and barrier. Acknowledge only after earlier operations finish.
   `Flush` provides no power-loss guarantee. Advertise `SyncAll` only if the
   host can synchronize the media and durably replace the archive. Preserve
   either the complete old or complete new archive on interruption.
5. For recovery, the supplied record must match the current stored archive.
   The engine validates configuration, queued descriptors and pending batches,
   including resource, MAP, sample and key-version digests. Replay is serial.
   It scans the entire committed prefix in reads of at most 256 KiB, checks
   SHA-256, reconstructs the init segment and checks box boundaries and every
   `mfhd` sequence. It rechecks the lease and status before truncating any
   unconfirmed tail. An equal length needs no truncation. A short prefix fails.
6. The last media barrier precedes a Finalizing record. `seal` must verify
   identity, exact length and digest and be safe to repeat after a lost reply.
   Success requires acknowledgement of the Completed record. Completed recovery
   checks the sealed object read-only. Neither terminal phase trims extra bytes.

`EngineEvent::Committed` signals logical progress. `bytes_written` includes
unconfirmed output. Only a confirmed checkpoint supplies a restart offset.
After an uncertain reply always reopen and read the latest record. Counts,
watermarks and absolute output may include history. Downloaded and committed
input bytes and peak reservations restart per session. Validated pending media
is admitted once after output verification and contributes committed bytes only
at logical commit. Prefetched payloads, window targets and window revisions
are session-local. Resize with `set_download_window` even during replay.

## Errors and archive compatibility

| Signal | Host action |
| --- | --- |
| `InvalidOptions`, `UnsupportedPlaylist` | Check the selected profile, archive version and capabilities. Do not overwrite. |
| `ReplayRequired` | Supply the required snapshots or unavailable replay data, then reopen. |
| `ResumeConflict` | Recheck the latest revision, lease, backend, media selection, descriptor identity and key versions. Keep credentials in the Source or Provider. |
| `ResumeCorruption` | Preserve both records for investigation. Avoid automatic truncation or restart. |
| `BudgetExceeded` | Review engine metadata, sample and replay limits. |
| `Output` | Inspect `EngineError::store_error()` for the host operation and redacted cause. Restore quota or permissions, then reopen. `Uncertain` may have taken effect. |
| `StoreStage::Seal` or `StoreStage::Completed` | A seal error can have an unknown outcome. Completed commit errors follow successful sealing. Recover offline from the actual latest record. |
| `Cancelled` or drop | Stop issuing work, isolate pending operations and keep the last record. |

`PortableCheckpoint::to_bytes/from_bytes` uses the independent `HLSPRT01`
binary envelope, with a backend/object digest, revision, configuration digest,
prefix length and hash, next sequence, durability, phase, bounded engine state
and checksum. The configured metadata limit and an absolute 64 MiB ceiling
apply. Optional serde encodes bytes, preserving wide integers. An archive
checksum detects accidental damage. The host authenticates ownership and
protects both records. Use opaque, non-secret input IDs and display metadata.
Raw keys, signed locations, transport credentials, sample payloads and speculative
downloads are excluded. Retain the replay context privately. Earlier remote
media outside the pending window is not fetched again.

Native file schemas 2, 3 and 4 keep their original layout and eligibility.
The two APIs reject each other's archives. There is no path conversion,
backend migration or browser storage dependency. Before enabling a browser
backend, test its actual OPFS/IndexedDB persistence, refresh, quota, permission
revocation, competing tabs and export retries.
