# Engine integration and recovery

## Unified API

Use `EngineSession::new(EngineInputs, KeySession, EngineOptions)`. `EngineInputs`
selects the primary input, embedded-audio policy, additional audio and subtitle
tracks. The handle accepts typed snapshots and cues, ends individual inputs, and
controls pause, stop and cancellation. The Engine owns a single scheduler and shared media core; finite and open input use the same implementation.
The executable [Engine example](../examples/engine_demo.rs) demonstrates finite
snapshot admission, independent EOF and bounded byte output.

`into_bytes`, `write_to`, `write_to_file` and output-provider methods remain
available. Borrowed writers are flushed but never closed by the engine. Finite
snapshots/ENDLIST and explicit per-input EOF use the same core as open input.

## Concurrent downloads

Use `EngineOptions::with_download_concurrency(n)` to configure concurrent media
reads for built-in and custom sources, on native and WASM. The default is four.
`n` sets the initial admission limit for in-flight and ready, unconsumed
downloads across the operation. Set the separate byte budget through
`EngineLimits::with_download_buffer_bytes` (default 64 MiB). This accommodates
four downloads at the default 16 MiB per-resource reservation. Set concurrency
to one for serial reads.

```rust
use hls_engine::{EngineLimits, EngineOptions};

let options = EngineOptions::default()
    .with_download_concurrency(4)
    .with_limits(EngineLimits::default().with_download_buffer_bytes(64 * 1024 * 1024));
```

Each download reserves its declared byte-range length or the configured
`ResourceOptions::max_resource_bytes` before starting. The window retains that
reservation until consumption, including completed downloads and errors.
Effective concurrency is reduced when the byte budget fills. With concurrency
above one, the window must hold at least one maximum-size resource. Zero
concurrency or a zero window is invalid. Resource decryption/admission and
sample buffers retain their existing, separate budgets. `ResourceOptions` and
`ReqwestSource::with_concurrency` alone do not configure Engine scheduling.

The Engine peeks only at admitted descriptors and downloads raw resource bytes.
It consumes them in timeline order, resolving keys, decrypting and committing
progress at consumption. A later download failure is reported when that
segment is consumed. MAP reads continue through the existing context-aware
cache. Demanded reads take priority over another input's speculative window.

The writer future owns all speculative futures and buffers. Output backpressure
and pause stop refilling and polling the window. Cancellation, failure and
writer-future drop release it without detached download workers. Sources must
honor the demand-driven session and per-resource byte-cap contract.

Prefetched descriptors remain in the admission queue. Checkpoints retain their
existing queued identities and committed watermarks, with no downloaded bytes
or speculative key state. Recovery validates replay through the existing serial
path before opening the download window. Concurrency and window size may change
when resuming an existing checkpoint.

## Runtime download scheduling

The local 1.6.0-rc.0 candidate lets any clone of the Native or WASM handle
replace both limits. Without updates the configured window stays fixed.
The initial limits place no ceiling on later targets. The host owns throttling, retry policy and any
adaptive algorithm. Standalone Probe requests have independent budgets.

```rust
use hls_engine::{DownloadWindow, DownloadWindowStatus, EngineHandle, EngineResult};

fn reduce(handle: &EngineHandle) -> EngineResult<DownloadWindowStatus> {
    let applied = handle.set_download_window(DownloadWindow::new(2, 32 << 20))?;
    let now = handle.metrics();
    // Another clone may already have changed the target again.
    assert!(now.download_window().revision() >= applied.revision());
    Ok(applied)
}
```

Updates, admissions and metrics snapshots use one session lock. The synchronous
result acknowledges the accepted pair and its revision. A changed pair advances
the revision from its initial value of zero. Reapplying the same pair keeps the
revision and reports current excess. The same validation applies at startup and
at runtime. A zero value or an insufficient parallel budget returns
`EngineErrorKind::InvalidOptions` without changing the session. Revision
overflow returns `TimeOverflow`. Neither error fails the writer.

A handle accepts updates before the writer starts, during preparation, running,
VOD pause and output backpressure. Calls from event callbacks are safe. After
stop or cancellation is accepted, while draining or finalizing, and after
termination or writer drop, the setter returns `Closed`. Queries remain available.
Updates perform no I/O, polling or implicit resume.

When an in-order parallel read is pending, increasing either limit can make
room for more work. If both a slot and byte capacity are available, the
engine signals the writer after releasing the control lock. Its next poll
checks the latest target and queued descriptors, even if every current
Source read is still pending. For example, growing from two to four slots
with a 64 MiB budget can start reads three and four before read one finishes.
A byte-only increase can do the same when slots were already free.

Several updates before that poll share a notification. Repeating a target
or shrinking alone requests no refill. A paused writer waits for resume,
and a blocked sink still controls output backpressure. The host must keep
driving the writer future. The acknowledgment guarantees neither immediate
I/O nor a full window. The scheduler never waits solely for window capacity.

For each new prefetch, concurrency must exceed one, a slot must be free and
the whole reservation must fit the remaining byte budget. A shrink may leave
existing slots above either limit. This includes slots reserved before their
first poll. Ordered consumption releases them, with no fixed time to drain. For
example, after reducing four 16 MiB reservations to two slots and 32 MiB,
three slots exceed the target. Two fill it exactly. At one, another 16 MiB
reservation fits. This excerpt shows the first release.

```json
{
  "download_window": {
    "revision": "1", "concurrency": 2, "buffer_bytes": "33554432", "over_target": true
  },
  "downloads": {
    "in_flight": 2, "ready": 1, "reserved_bytes": "50331648",
    "buffered_bytes": "1048576", "peak_buffered_bytes": "2097152"
  }
}
```

`over_target` means `in_flight + ready > concurrency` or
`reserved_bytes > buffer_bytes`. It says nothing about throttling or
`EngineState::Draining`. A required descriptor already in the window is reused
even above target. On a miss, the writer may evict speculative slots from the
tail only until the required read can proceed. Evicted descriptors remain
queued and may require another read. Matching uses the full descriptor,
including input, generation, range and encryption context.

At one slot the writer consumes matching work first and starts direct reads
only when old slots are gone. Raising the target during a direct read lets that
read finish once. A new session starts with its own options, revision zero and
an empty window. Resume validation stays serial. The target, revision and
statistics are excluded from configuration IDs and checkpoints.

### JSON bridge

With `serde`, deserialize a `DownloadWindow` from a slot count and a decimal
byte string. The portable wire accepts `u32` slot counts on both platforms.
A larger native `usize` cannot be serialized through this bridge. Reject
out-of-range values before any JS-to-integer conversion. The
[WASM recorder](../examples/continuous_wasm.rs) takes a JSON string and
returns a serialized `DownloadWindowStatus`.

```js
const target = { concurrency: 2, buffer_bytes: String(32n * 1024n * 1024n) }
const applied = JSON.parse(recorder.set_download_window(JSON.stringify(target)))
const snapshot = JSON.parse(recorder.metrics())
const laterUpdate = BigInt(snapshot.download_window.revision) > BigInt(applied.revision)
```

## Session metrics

Native and WASM expose the same read-only API.
Enable `features = ["serde"]` for JSON bridge integration.
Run `cargo run --locked --features serde --example engine_demo` for snapshots
before the first commit and after output completion. The
[WASM recorder](../examples/continuous_wasm.rs) exposes the same JSON via
`metrics()`.

Keep an `EngineHandle` before starting the writer. Each `handle.metrics()` returns
an owned `EngineMetrics` snapshot under one lock. It is safe inside an event
callback, while paused or under backpressure. Reading it performs no I/O and
does not poll any future. Use one snapshot when comparing fields.

| Rust accessor | Diagnostic JSON | Meaning |
| --- | --- | --- |
| `metrics.scope()` | `scope` | `"session"` for input bytes and download peaks |
| `metrics.inputs()` or `handle.progress()` | `inputs[]` | One `EngineInputProgress` per selected media input, keyed by `input_id` |
| `input.downloaded_bytes()` | `downloaded_bytes` | Validated media consumed in order at the existing `downloaded()` point |
| `input.committed_bytes()` | `committed_bytes` | Original lengths of logically committed segments, updated with the watermark |
| `input.map_bytes()` | `map_bytes` | Initialization bytes loaded on cache misses, including reloads |
| `metrics.download_window()` | `download_window` | Target, revision and excess at the same instant as occupancy |
| `metrics.downloads()` or `report.media().download_stats()` | `downloads` | One shared `EngineDownloadStats` window |
| `metrics.bytes_written()` or `report.media().bytes_written()` | `bytes_written` | Absolute engine output across all parts |

Media and MAP lengths use the selected resource range before whole-resource or
sample decryption. Count a segment once across probing, embedded tracks, sample
trimming and split replay. A committed range-scan segment counts in full even
when it emits no samples. GAPs contribute zero media bytes. Different logical
positions, generations and inputs count independently even with identical URLs.
A later demux or write failure retains consumed bytes. Discarded prefetch and
failed validation contribute zero media bytes. Totals saturate at `u64::MAX`.
Sum each metric over inputs separately. Leave unknown totals unset. Keep HTTP
traffic, retries, cache hits, manifests, keys and sidecars out of these totals.

`EngineEvent::Committed { input, bytes }` carries the updated input and the
absolute output count at that commit. Never sum event byte values. A logical
commit need not imply durable publication. Classic MP4 finalization can revise
the current part's size. Await success and use the final media report for the
completed size, including parts evicted from retained history.

### Window and lifetime

Each download accessor has the same snake_case JSON name. `in_flight()` counts
pending futures including those waiting for another poll. `ready()` includes
errors waiting for ordered delivery. Their sum can exceed the target after a shrink.
`reserved_bytes()` covers both kinds of slots. `buffered_bytes()` counts only
successful ready payloads and cannot exceed the reservation. A full byte budget
can prevent another read even with a free slot. `peak_buffered_bytes()` captures
even a ready result consumed in the same poll. A session that stays serial
reports five zeros. Switching to serial retains the peak after occupancy drains.

The window excludes Source internals, MAP caches, key material, decryption,
sample queues and output buffers. For queue and sample limits see `EnginePeaks`.
Measure process memory separately. After success, failure, cancellation or
writer drop, a retained handle shows zero current occupancy and retains the
session peak and cumulative counters. A generation change, playlist slide,
output split or history truncation does not reset them.

### Recovery and bridge compatibility

Restored segment counts, watermarks and output may include checkpoint history.
Input byte counters and the window start fresh. A pending resource contributes
once when replay and output validation succeed, then contributes to committed
bytes at its actual commit. Validation-only reads and offline completion add no
input bytes. No new statistics enter checkpoint schemas 2, 3 or 4. For a restart
or a separate AAC repair attempt, reconcile a host baseline against the selected
input and watermark before combining progress across sessions.

Diagnostic report schema 1 adds the three byte fields to each input and
`downloads` to `media`. Strict consumers should allow these fields before
upgrading and treat absent fields from 1.4 as unavailable. The standalone
snapshot includes `scope` and, since 1.6, `download_window`. The final report
keeps the existing `downloads` shape. Byte values and wide counters use decimal
strings.
Use `BigInt` in JavaScript, keeping the strings for JSON round trips. Slot counts
are JSON numbers. The bridge can map names to camelCase. A snapshot while the
first of two downloads is pending looks like this.

```json
{
  "scope": "session",
  "download_window": {
    "revision": "0", "concurrency": 2, "buffer_bytes": "8388608", "over_target": false
  },
  "inputs": [{
    "input_id": "primary", "total": null, "discovered": "2", "accepted": "2",
    "downloaded": "0", "downloaded_bytes": "0", "committed_bytes": "0",
    "map_bytes": "0", "decrypted": "0", "committed": "0", "committed_slot": null
  }],
  "downloads": {
    "in_flight": 1, "ready": 1, "reserved_bytes": "8388608",
    "buffered_bytes": "1048576", "peak_buffered_bytes": "1048576"
  },
  "bytes_written": "0"
}
```

See the benchmarks for [polling](benchmarks.md#session-metrics) and
[window updates](benchmarks.md#runtime-download-scheduling).

## Native file finalization

Native `write_to_file` and `write_to_files` accept an optional classic MP4
finalization strategy:

```rust
use hls_engine::{FileFinalizationStrategy, FileOutputOptions, OutputFormat};

let options = FileOutputOptions::default()
    .with_format(OutputFormat::StreamingMp4)
    .with_finalization_strategy(FileFinalizationStrategy::InPlace)
    .with_header_reserve_bytes(1024 * 1024); // Optional; 1 MiB is the default.

// Pass these options to session.write_to_file(path, options).await
// or session.write_to_files(provider, options).await.
```

| Strategy | Finalization | Successful output |
| --- | --- | --- |
| `Copy` (default) | Copy samples into a second temporary file, then publish it | Compact faststart MP4 |
| `InPlace`, reservation fits | Write the complete index into the reserved header area | Faststart MP4 in the same temporary file |
| `InPlace`, reservation too small | Move the media region towards the end of the same file, then write the index at the front | Faststart MP4; no fallback to a tail index |

`Copy` remains the default: it copies samples into a compact, faststart file.
`InPlace` also always produces faststart: `ftyp + moov + [free] + mdat`.
It reserves 1 MiB before the intermediate fMP4. At finalization it writes the
complete index into this space. If space is insufficient, it shifts the media
region towards the end of the same file, copying blocks from end to beginning
with a 1 MiB buffer. It recalculates offsets and any `stco` to `co64` growth before
modifying the file. It never falls back to a tail index or creates a second full
media file. The old initialization and fragment headers remain as unreferenced
bytes inside `mdat`, so the result is not byte-identical to the compact copy output.

Use `with_header_reserve_bytes(n)` to tune the reservation: zero disables it and
forces same-file relocation; nonzero values must be at least eight bytes. Values
1–7 return `InvalidOptions` when the in-place strategy is active. Excess space
remains a `free` box. If the final index leaves only 1–7 bytes, the file is expanded
and relocated as needed to maintain valid box boundaries. The reservation is a
performance hint, not an index size limit. Enough space avoids media copying; insufficient space requires one
full read/write pass over the moved region. Index memory still scales with sample
count. Filesystem allocation and copy-on-write behavior can affect disk usage.
Both `Mp4` and `StreamingMp4` file output support this option. `Copy` and
`FragmentedMp4` ignore the header reservation; `FragmentedMp4` also ignores the
finalization strategy. Split files reserve and finalize independently. The
strategy changes the engine-owned temporary file, not an existing input file or
a previously published destination.

The strategy and reservation methods are Native-only. WASM, borrowed writers and
`into_bytes` keep their interfaces and output layouts. Recoverable output selects
its strategy separately through `RecoveryOptions`; see the recovery section below.
In-place finalization is not a crash-recovery protocol. Failures and cancellation
before publication do not publish a destination; the private temporary file may
have been partially modified. Publication retains the existing no-clobber rule.

Choose `InPlace` when avoiding a second full media file matters. It is not a
promise of faster finalization when the reservation is insufficient. In the
[local benchmark](benchmarks.md#local-result-2026-11-14), 8 GiB inputs showed no
stable speed advantage: median finalization was 13.72 seconds for Copy and
14.01 seconds for InPlace with the default 1 MiB reservation. These are local
synthetic I/O measurements, not production-player validation. Keep Copy as the
default until representative production workloads justify a change.

The repository exporter accepts the same opt-in strategy:

```sh
cargo run --locked --example engine_export -- input.m3u8 output.mp4 --in-place
# Force the insufficient-reservation path while still producing faststart:
cargo run --locked --example engine_export -- input.m3u8 output.mp4 --in-place --header-reserve-bytes 0
```

## Portable store recovery

Use `EngineSession::restore_portable` and `write_recoverable_to_store` for a
finite, strict fMP4 recording on a host-owned exclusive lease. The
[host contract](portable-recovery.md) covers replay, error handling, version 1
archives, durability and offline completion. A confirmed checkpoint is the
durable progress boundary. Runtime download limits can change on recovery.

## Native file recovery

`write_recoverable_to_file(path, RecoveryOptions)` writes a persistent
`path.hls-partial` sibling and emits `EngineCheckpoint` through a separate,
fallible callback. The default is fragmented MP4 and Flush. Use
`with_output_format(OutputFormat::StreamingMp4)` for Native classic finalization
and `with_durability(CheckpointDurability::SyncAll)` for file synchronization.

### Optional in-place recovery output

Native recoverable classic output also supports the opt-in strategy:

```rust
use hls_engine::{CheckpointCallback, FileFinalizationStrategy, OutputFormat, RecoveryOptions};
use std::sync::Arc;

fn recovery_options(persist: Arc<CheckpointCallback>) -> RecoveryOptions {
    RecoveryOptions::new(persist)
        .with_output_format(OutputFormat::StreamingMp4)
        .with_finalization_strategy(FileFinalizationStrategy::InPlace)
        .with_header_reserve_bytes(1024 * 1024)
}
```

With `InPlace`, **only downloading is recoverable**. The same reservation rules
apply: zero or at least eight bytes, default 1 MiB, same-file relocation when
insufficient, and successful output always faststart. Strategy and reservation
must match when restoring a recording. Fragmented output ignores both options.
Existing checkpoint schemas remain unchanged; Copy remains the default and keeps
its existing finalization recovery guarantees.

Before modifying a partial, the engine creates and synchronizes
`<output>.hls-partial.in-place`. This persistent marker makes restoration from
any incomplete checkpoint for that child fail with `ResumeConflict`, including
older download snapshots. A Finalizing checkpoint can still resume if the marker
has not been created. Once created, the marker is conservative: cancellation,
I/O errors or process termination require abandoning that child even if its
media has not yet changed. There is no relocation journal or rollback.

Keep the marker alongside its partial. Do not delete it to force a retry.
After an interruption, start a new recording at a new destination, or explicitly
abandon and clean the old recording and checkpoints. After a Completed checkpoint
is durably saved, intermediate files and markers can be removed; restoring that
Completed checkpoint validates the final output without needing intermediates.
If publication succeeds but the Completed callback fails, the output may exist,
but an incomplete checkpoint still cannot resume the in-place operation.

Split children reserve and finalize independently. A checkpoint for the next
child can resume downloading despite markers on previously completed children;
an older checkpoint for a finalized child is refused. Fixed subtitle sidecars
retain their existing coordinated publication, but in-place finalization does
not promise recovery of an interrupted joint publication. Marker synchronization
does not add stronger power-loss guarantees than the existing platform and
checkpoint-persistence contract (the parent directory is also synced on Unix).

### Default copy recovery guarantees

Persist callbacks atomically. Flush does not guarantee survival of power loss;
SyncAll does not persist the caller's checkpoint or directory entries. Keep the
partial and any checkpoint-referenced finalization artifact until the completed
checkpoint has been durably persisted. The engine deliberately retains those
files so a crash between publication and checkpoint persistence can recover.

To restore, construct fresh sources/key providers and call
`EngineSession::restore(inputs, keys, options, checkpoint)`. Re-submit snapshots
covering queued/lookahead resources and replay accepted subtitle cues before
running the recoverable file writer. This replay is bounded by the configured
admission/resource/sample limits. Stable resource locations identify the same
resources; put renewed transport credentials in the source/provider rather than
rewriting resource identities. Encrypted replay requires a stable provider key
version. A version mismatch is `ResumeConflict`, including identical key bytes
with a different provider version.

The engine verifies replay identities and sample hashes, validates the complete
committed file prefix and fragment count, then truncates an uncommitted tail.
Corruption/conflict does not modify the old file. Finalizing and completed
checkpoints require no source or cue replay. Final publication never overwrites
an unrelated destination. Repeated recovery at the publication boundary is
idempotent.
Once a Completed checkpoint is durable, its intermediate files may be removed.
Completed recovery verifies the final file alone. A failed completion callback
returns an error carrying the already-published output; it does not expose a
premature Completed state. Cancellation after publication cannot retract that file.

Schema 2 has a checksummed binary archive (`to_bytes`/`from_bytes`). Optional serde
uses `{schema_version: 2, archive: <lowercase hex>}`, preserving all integer widths.
The archive is versioned metadata, not an encrypted container: it holds codec
configuration, track metadata, clocks, watermarks, packet/cue/key-version hashes
and file identities. It contains no raw keys, resource URLs, credentials or
packet/cue payloads. Its checksum detects accidental corruption, not adversarial
modification. Schema 2 is frozen for 1.x. Changes to the binary layout or replay
semantics require a new schema version and an explicit compatibility/migration
path; an existing fixture must not be regenerated to hide incompatibility.
`tests/fixtures/checkpoint/engine-schema2.bin` pins the original binary envelope
and its lossless serde representation. Media-only operations still emit schema 2.
Fixed subtitle files opt into schema 3, which preserves the original envelope
fields and adds a joint file ledger and receipt state; both versions are readable.
See [joint subtitle recovery](subtitle-sidecars.md#joint-native-fixed-file-recovery)
for adapter obligations and the explicit no-in-place-migration boundary.
Schema 1 is unsupported. Existing Engine schema 2/3 checkpoints remain readable in Strict mode.

Public configuration structures keep private fields and builders, with read-only
accessors for options, budgets and recovery settings. New report/error/event
variants remain non-exhaustive where extension is supported. Public `Engine*`
types include event callbacks, input progress, mappings, output reports, media
reports and peaks so callers can name the complete stable API through the root API. GCM remains an explicitly enabled experimental draft-22 profile;
its status does not weaken the stable clear/AES/sample-encryption contracts.

Split policies use the supplied path for output 0, followed by
`<path>.part-000001.mp4`, `<path>.part-000002.mp4`, and so on. Each child has its own
`.hls-partial` sibling. Checkpoints carry an ordered size/hash ledger of completed
children. Recovery verifies that ledger before touching the active partial.
`completed_output(index)` exposes a child's size/hash; `output_index()` identifies
the active child. The ledger shares the configured metadata budget and therefore
has a finite capacity even when report history is truncated.

A checkpoint with `bytes_written() == 0` records acquisition intent before file
creation. Persist it as usual; it can recover a missing file or a partially written
header. `is_sealed()` records an intermediate child's publication boundary and is
separate from whole-session `is_finalizing()`/`is_completed()`. The callback may
run several times at one media position. `durability()` reports the guarantee of
that checkpoint; the caller may explicitly select a different guarantee when
continuing. A successfully published child remains available if a later child fails.

Default missing-data policy returns `ReplayRequired` without modifying the file.
For open inputs, explicit Skip/Split accepts eviction only when the new manifest's
media sequence proves the old resource has left the window in the same generation.
It records a gap and requires a random-access video boundary before continuing.
An omitted snapshot, an interior hole or a resource rewrite does not count as
window eviction. Collapse follows the declared shared gap interval; incompatible
per-input collapse intervals return `TimelineAmbiguous` before output acquisition.

Native file capability queries accept supported recovery combinations and list
caller checkpoint persistence, identity replay and stable key versions as explicit
requirements. Borrowed writers, collected bytes and WASM filesystem recovery
remain rejected by the recovery query.

Normal rolling manifests may evict committed segments while retaining required
lookahead. Restored progress includes newly admitted segments and retained revision,
generation, epoch and timestamp-wrap state; identity is per resource, not a digest
of the entire manifest. Resource/MAP digests and key versions are checked before
output truncation. Missing subtitle replay also fails before changing the file.

## Experimental GCM

Enable Cargo feature `experimental-gcm` and
`EngineOptions::with_experimental_gcm(true)`. It implements only the fixed HLS
draft-22 whole-resource layout: 32-byte key, 16-byte leading IV and 16-byte trailing
authentication tag. KEY must not include IV. The provider returns
`AvailableKey::aes256_gcm(SecretKey::aes256(bytes)?)`.

Authentication precedes demux, clear-resource observation and output. Complete
encrypted byte ranges require explicit attestation; arbitrary ciphertext slices
and I-frame playlists remain rejected. GCM never becomes a stable-standard claim
merely because the crate has a stable major version.

`EngineError::cause()` preserves resource, sample and media causes. Context accessors
expose input, generation, epoch, source track and sample when available; authentication
failure has its own kind. Capability decisions distinguish `container_supported()`
from `playback_supported()` and retain explicit player rejection reasons. Recovery
queries distinguish the native file persistence contract from ordinary writer output.

## Migration

See [1.1 migration](migration-1.1.md) for removed entrypoints and checkpoint rules.

## Recording costs

Fragmented recording uses bounded active resource/sample queues. Classic MP4
finalization builds a sample index whose size grows with the recording. Split
checkpoints retain a completed-output size/hash ledger within the metadata limit;
exhaustion returns `BudgetExceeded` and preserves completed children.
See [memory bounds](benchmarks.md) and [CI checks](runtime-tests.md) for measurement
commands and artifact locations.

Fresh output acquisition uses exclusive creation, including split children: a file
created by another writer after intent persistence is preserved and produces an
output error. Reopening an existing partial is reserved for explicit recovery of
the same output checkpoint.

## Optional AAC overlap repair

```rust
use hls_engine::{AacTimestampPolicy, EngineOptions};
use std::time::Duration;
let options = EngineOptions::default().with_aac_timestamp_policy(
    AacTimestampPolicy::RepairOverlaps { max_shift: Duration::from_millis(50) }
);
```

Strict is the default. The caller must provide a nonzero, representable limit;
50 ms above is an example, not a recommended universal threshold. Repair applies
only to selected MPEG-TS AAC-LC tracks, after decryption and timestamp unwrapping.
It keeps sample contents and order, extends overlapping clocks to the preceding
sample end and preserves forward gaps. It never drops frames or synthesizes audio.
Each corrected frame's shift from its original timestamp must fit the limit,
including accumulated corrections. Excess returns `AacTimestampRepairLimitExceeded`;
`aac_timestamp_error()` exposes the slot, original/expected times and limit.

When Strict rejects a recognized MPEG-TS AAC-LC overlap, it returns
`EngineErrorKind::AacTimestampOverlap`. `aac_overlap_error()` exposes an
`AacTimestampOverlapError` containing the input/segment slot, unwrapped source
time (`original`), required next-frame time (`expected`) and their difference
(`overlap`). This includes equal/backward timestamps and increasing timestamps
that still overlap the preceding frame. Existing rounding tolerance is unchanged.
Other timeline problems remain `TimelineAmbiguous`; fMP4 and Packed AAC errors
are not classified as repairable TS overlaps. The diagnostic describes the local
failure, not a guarantee that a complete retry will fit a repair limit. A caller
may explicitly create a new repair session; neither automatic fallback nor
cross-policy checkpoint restore is implied.

Exact sample clocks avoid accumulating 44.1 kHz rounding error. State continues
across segments and resets at discontinuity, generation/configuration changes and
missing segments. Video, fMP4 and Packed AAC retain their existing validation.
Excluded audio does not participate. A valid output timeline does not establish
that a damaged source's original audiovisual synchronization was recovered.

`EngineReport::media().aac_repairs()` returns bounded per-input counters, maximum
shift and first/last positions. At most one `AacTimestampRepaired` event is emitted
per repaired segment. Reports describe processed samples, including lookahead;
commit events separately identify durable output. Strict JSON omits `aac_repairs`.

Repair sessions write schema 4 checkpoints, including sidecar sessions. Strategy,
limit and algorithm version are bound to configuration identity. Restore requires
identical options and preserves pending repaired samples without applying repair
a second time. Strict retains the frozen schema 2/3 encoding and identity. A
schema 2/3 checkpoint cannot be resumed with repair enabled.
