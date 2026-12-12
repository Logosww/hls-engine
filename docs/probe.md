# Inspecting selected media

Use `probe` when a host needs actual media evidence before opening a file,
requesting write access or starting a transcode. Playlist parsing and
`query_capability` remain pure. A manifest-only inspection should stop after
`parse_playlist_snapshot`. The host fetches and selects the playlists, supplies
their final base locations, and decides whether to opt into media reads.

```rust
use hls_engine::{probe, EmbeddedAudio, EngineInput, ProbeLimits, ProbeReport,
                 ProbeRequest, ProbeResult, playlist::PlaylistSnapshot};

async fn inspect(primary: EngineInput, video: PlaylistSnapshot,
                 alternate: EngineInput, audio: PlaylistSnapshot) -> ProbeResult<ProbeReport> {
    let request = ProbeRequest::new(primary, video)
        .with_embedded_audio(EmbeddedAudio::Exclude)
        .with_audio(alternate, audio)
        .with_limits(ProbeLimits { max_resource_reads: 1, ..Default::default() });
    probe(request).await
}
```

Each input ID must be unique and match its snapshot. Use short opaque IDs
suitable for disclosure in a report. The builder assigns roles by construction.
The default `EmbeddedAudio::Keep` includes detected primary audio, even when
adding external audio. A primary may be audio-only. Excluding audio requires
evidence of primary video. Each external input requires its own audio evidence.
Detected tracks remain visible when unselected. A missing required track leaves
the input partial.

## Evidence and stopping

The operation starts at the beginning of each supplied snapshot. VOD, open
EVENT and Live inputs have the same rules. There is no reload, wait for ENDLIST,
live-edge search or lookahead. One round handles up to one non-GAP segment of
each unfinished input in declaration order. GAPs consume descriptor slots only.
A discontinuity ends configuration collection. Conflicting evidence across
segments preserves the earlier facts and stops that input.

- `complete` requires a recognized container and both configuration and sample
  evidence for every selected track seen in the input, with at least one
  selected track. A MAP alone can populate tracks and `configuration_from_map`.
  It cannot set `sample_observed`. A TS parameter set alone is not a picture.
- `partial` retains known facts. Inspect `stop_reason`, `issue` and `positions`.
  Even an untouched input has a report. Empty live input ends immediately with
  `snapshot_exhausted`. Missing evidence says nothing about later segments.
- `unsupported` identifies a rejected playlist profile, encryption method or
  media layout. Any unsupported input takes precedence over partial inputs.
- `Err(ProbeError)` ends the operation. Inspect the engine kind, stage, optional
  slot and resource, sample, key or provider kinds. Cancellation, failed reads,
  incorrect ranges, corrupt media, hard limits and failed authentication are
  errors. Raw provider and transport messages are discarded.

Each position records the original input, generation, epoch and sequence.
`map_encryption` and `media_encryption` describe declarations at that position.
A validated MAP may have been reused. `media_validated` records successful
preparation and demux. `protection` identifies an observed fMP4 sample scheme
(`cenc` or `cbcs`). Null means no scheme was established. CBC and sample
decryption do not authenticate media. A successful GCM read authenticates only
that resource. Track IDs 1 and 2 denote logical video and audio within an input.
Profile and level are numeric codec fields. Missing metadata stays null.

Container, codec, encryption and protection values use the corresponding
[capability dimensions](support.md). For example, after checking that a single
selected input is complete and its examined media and MAPs are clear, a host
can evaluate a proposed fragmented writer as follows.

```rust
use hls_engine::{capabilities::*, EmbeddedAudio, ProbeInputReport, ProbeStatus};

fn clear_writer(input: &ProbeInputReport, mode: SourceMode) -> Option<CapabilityDecision> {
    if input.status != ProbeStatus::Complete || input.positions.iter().any(|p|
        p.media_encryption != InputEncryption::Clear ||
        p.map_encryption.is_some_and(|v| v != InputEncryption::Clear)) {
        return None;
    }
    let codecs = input.tracks.iter().filter(|t| t.selected)
        .map(|t| t.codec).collect::<Option<Vec<_>>>()?;
    let facts = InputCapability::new(input.container?, InputEncryption::Clear, codecs);
    let query = CapabilityQuery::new(input.input_id.clone(), facts,
        OutputTarget::FragmentedWriter, EmbeddedAudio::Keep).with_source_mode(mode);
    Some(query_capability(&query))
}
```

For multiple inputs, include every selected rendition and the actual embedded
audio policy. Supply the host's range, playback, key, waiter, output and
recovery conditions. Defer decisions when a required dimension is unknown.
A complete probe cannot establish full track enumeration, future keys, clock
alignment, duration, output size, decoder availability or download success.

## Resource and cancellation contract

| Default | Scope |
| --- | --- |
| 2 segment attempts | Per input, including an attempt stopped at its MAP |
| 32 descriptors | Per input, including GAPs and a boundary position |
| 8 logical Source reads | Entire call, including MAPs and reads stopped by the Source |
| 32 MiB delivered bytes | Entire call, before decryption, MAP and media combined |
| 16 MiB per resource | Default `ResourceOptions` hard limit |
| 65,536 samples and 64 MiB sample bytes | Per demux, including the current MAP in the byte check |

Use `with_limits` for probe budgets and `with_resource_options` for existing
resource, protected-sample, encrypted-range and experimental GCM controls.
The stricter applicable bound wins. Existing protected-sample waiting limits
still apply. Each successful delivery counts once, including media that only
partially contributes to initialization. Cached MAPs consume no additional
read or bytes. The reader retains one MAP per active input. This accounting
does not measure process memory or network traffic.

The host Source must honor demand-driven sessions, avoid speculative work and
apply `SourceSessionOptions::max_resource_bytes()` during the read. For an
unknown length this is the smaller of the hard bound and remaining bytes.
If the body exceeds it, discard the partial data and return
`Error::resource_limit_exceeded(actual_limit)`. Only the tighter probe limit
produces a partial result. A stricter host limit or an overlong successful
return produces an error. Known ranges that cannot fit are skipped without a
Source call. No range is synthesized or shortened. Another input can still
use the remaining bytes. The host owns redirects, authentication, retries,
transport byte accounting, timing and the overall deadline.

Without `with_key_session`, encrypted resources stop at `key_required`. Clear
MAP evidence may already be available. Transfer a fresh [KeySession](key-sessions.md)
to authorize resolution. MAPs retain their original key context. GCM requires
both the Cargo feature and `ResourceOptions::with_experimental_gcm(true)`.
Keys and transport retries are outside logical Source counters.

Use `with_cancel_token(Arc<dyn CancelToken>)` for cancellation or a host deadline.
A cancelled token causes zero reads on entry. Dropping the future releases
operation-owned leases and key waiters. Sources with background work must
isolate it per session. There is no writer, output allocation, checkpoint,
download event, cache handoff or change to [session metrics](engine.md#session-metrics).

## Host bridge and reproducible checks

Run `cargo run --locked --features serde --example probe_demo` for five offline
JSON lines. The example wraps each value as `{"report": ...}` or
`{"error": ...}`. Use the report status or the error kind as the discriminator.
The following excerpts omit the tracks and positions.

```json
{"report":{"status":"complete","usage":{"resource_reads":1,"media_bytes":"72004","map_bytes":"0"}}}
{"report":{"status":"partial","inputs":[{"input_id":"primary","status":"complete"},{"input_id":"audio-1","status":"partial","stop_reason":"read_limit","container":null,"tracks":[]}]}}
{"report":{"status":"unsupported","inputs":[{"stop_reason":"unsupported_playlist"}]}}
{"error":{"kind":"resource","stage":"media","resource":"read"}}
{"error":{"kind":"cancelled","stage":"validation"}}
```

With `serde`, wide integers are decimal strings, including all byte counters,
generations, epochs and sequences. Logical calls and descriptor counts are
bounded u32 values. The Rust API works with serialization disabled.

The fixtures in `tests/support/probe.rs` give the following logical costs.
The fMP4 case uses valid trailing free boxes to reach exact byte sizes.

| Case | Reads | MAP bytes | Media bytes | Result |
| --- | ---: | ---: | ---: | --- |
| AVC + AAC TS with another segment available | 1 | 0 | 97760 | complete |
| HEVC + AAC TS with another segment available | 1 | 0 | 79524 | complete |
| fMP4, known range, 65536 bytes | 2 | 4096 | 61440 | complete |
| fMP4, known range, 65535 bytes | 1 | 4096 | 0 | byte_limit |
| fMP4, unknown length, 65535 bytes | 2 | 4096 | 0 | byte_limit |
| Mixed TS + external Packed AAC, one read | 1 | 0 | 97760 | external read_limit |

Run `cargo test --locked --all-features --test probe --test http_policy` for
native contracts and `python3 scripts/verify_runtime.py --browser` for shared
Native, Node/WASM and Chrome/WASM cases. WASM uses a host Source with
`--no-default-features`. Native HTTP retry tests do not apply to that build.
