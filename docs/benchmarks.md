# Memory and recording costs

Fragmented Engine output is bounded by configured admission, resource, sample,
probe, history and metadata limits. It does not keep a whole-recording sample
index. A slow output writer stops new reads and applies backpressure to every
selected input. `into_bytes` additionally retains the complete output up to its
explicit capacity.

Native classic MP4 finalization reads disk staging and constructs the index
needed for seeking. Its index grows with sample count, including subtitle
samples. Source resources, codec configuration and mux copies also consume
memory; a queue counter alone is not a total process-memory measurement.

Schema-2 checkpoints retain the active replay window and completed-child
identities. Their size is bounded by the metadata limit. Split ledgers grow with
the number of completed outputs; reaching that limit returns `BudgetExceeded`
and preserves completed children. Recovery verifies the committed prefix with a
fixed read buffer rather than loading the entire output.

## Reproduce measurements

Run from the repository root with release optimization:

```sh
cargo run --locked --release --features serde --example engine_budget
HLS_ENGINE_BUDGET_GCM=1 cargo run --locked --release --features serde,experimental-gcm --example engine_budget
cargo run --locked --release --features serde --example multitrack_budget
cargo run --locked --release --features serde --example continuous_budget
```

The Engine harness measures 64/512/4096 segments with one or three selected
inputs, interruption and restoration, checkpoint size, first resumed checkpoint
latency, active allocations and classic index growth. The GCM variant rotates
provider key versions across epochs using independent synthetic fixtures.

The runtime harness repeats long multi-input recordings in native Rust, Node
WASM and Chrome. Rust allocator peaks, WASM linear memory and JavaScript heap
measure different layers and must not be added or compared as equivalent values.
Read the per-run JSON under `target/` for actual measurements on the current host.
CI uploads these artifacts; elapsed time and allocator overhead are platform dependent.

## Native finalization with insufficient header reservation

Run the manual dense-file benchmark (allow space for two large media files):

```sh
python3 scripts/benchmark_finalization.py
# Shorter run:
python3 scripts/benchmark_finalization.py --sizes-mib 256,2048 --repeats 3
```

The default run compares Copy and InPlace with an insufficient 8 KiB reservation
at 256 MiB, 2 GiB and 8 GiB. The 8 GiB case also tests the default 1 MiB
reservation, which is insufficient for its sample index. All InPlace measurements
assert that media relocation actually occurred. Each strategy gets a newly
written, physically allocated input; no sparse media, reflinks or source clones
are used. The operation order rotates across three repetitions.

This measures the real internal scanner and finalizers in release mode with
16 KiB synthetic samples and 256 samples per fragment. The payload is not valid
AAC; this is an I/O/index benchmark, not a decoder benchmark or production capture.
Output faststart layout and beginning/middle/end sample payloads are checked
outside the timed region. Codec and player-facing correctness are covered by
`scripts/verify_media.py` separately.

Input generation and input `sync_all` are measured separately and excluded from
`finalize_seconds`. Finalization includes scanning, indexing, copying/relocation
and output flush, matching the ordinary file writer's synchronization policy.
`finalize_sync_seconds` additionally includes a measured output `sync_all` call.
`pipeline_seconds` adds synthetic input preparation; it does not measure HLS
network transfer, decryption, demuxing or publication. The OS cache is not purged;
freshly written input is naturally cached to the extent available memory permits.
Do not run compilation or other I/O benchmarks concurrently with measurements.

### Local result: 2026-11-14

Apple M3, 8 GiB RAM, macOS 27.2.1, local APFS, Rust 1.100.0, release build.
Numbers below are seconds, medians of three runs at 256 MiB and six runs at
2/8 GiB. Sizes describe media payload; actual files include container metadata.
Both reservations were insufficient in every reported InPlace run.

| Payload | InPlace reservation | Copy finalization | InPlace finalization | Time change | Copy including sync_all | InPlace including sync_all |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 256 MiB | 8 KiB | 0.115 | 0.026 | -77.5% | 0.124 | 0.104 |
| 2 GiB | 8 KiB | 1.947 | 1.298 | -33.3% | 2.082 | 2.051 |
| 8 GiB | 8 KiB | 13.716 | 13.926 | +1.5% | 13.804 | 14.480 |
| 8 GiB | 1 MiB | 13.716 | 14.007 | +2.1% | 13.804 | 14.282 |

At 8 GiB, Copy ranged from 10.82 to 23.34 seconds and InPlace with the default
1 MiB reservation ranged from 10.79 to 17.07 seconds. These ranges exceed the
median difference: there is no demonstrated stable large-file speed advantage.
Including synthetic input preparation, the respective 8 GiB pipeline medians
were 19.21 and 20.93 seconds; preparation variability makes this a secondary
metric, not an isolated finalizer comparison. The 2 GiB apparent advantage at
flush nearly disappears once output synchronization is included.

The copy path seeks/reads/writes individual samples (16 KiB here), while the
relocating path uses 1 MiB blocks. That can explain some small-file CPU/I/O-call
savings, but this benchmark does not isolate cache, filesystem copy-on-write,
writeback or thermal effects. Do not generalize it to every storage device or
sample distribution. Keep InPlace optional: avoiding a second full file is the
clear design benefit; insufficient reservation still incurs full media movement.

[Raw measurements and environment](https://github.com/Logosww/hls-engine/blob/v1.3.0/docs/benchmarks/native-finalization-2026-11-14.json)
retain both batches. The initial 256 MiB measurements are marked pilot-only
because a brief Clippy compilation overlapped that early group; its table uses
the separate sequential confirmation run. All 2 GiB and 8 GiB observations are
included, with no outlier trimming. No compilation overlapped the confirmation
batch. All measured outputs passed the faststart and sample-probe checks.

## Session metrics

Local comparison on 2026-12-12, macOS 27.3 arm64, rustc 1.100.0, release
builds without default features. The control was 1.4.0 at `0349c41`. The candidate
was 1.5.0-rc.1. Both ran the same four-slot, single-input fragmented MP4 workload
using MemorySource and a current-thread Tokio runtime. Each logical segment
reuses a 24,955-byte clear AAC fMP4 resource after a discontinuity. The test
retains four history entries. Timing begins after snapshot admission and covers
the writer through completion. Throughput divides raw media bytes by elapsed
time. Peak live bytes measure requested allocations with the shared counting
allocator, including the admitted queue. RSS and allocator page retention are
outside this measurement.

Medians below cover two batches of ten measured processes per version and mode.
Each batch discarded two warmups per version and mode and alternated which
version ran first. The poller waits 1 ms between reads on a separate thread.
It calls `progress()` on 1.4 and `metrics()` on the candidate. Slow mode keeps
polling and also makes every write wait for a 1 ms Tokio timer. Actual wake
intervals vary with the OS. The Git checkout includes individual runs in
`docs/benchmarks/session-metrics-2026-12-12.csv`.

| Mode | Segments | 1.4 MiB/s | RC MiB/s | 1.4 peak bytes | RC peak bytes | Events each | Output bytes each |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| No reads | 2,048 | 210.373 | 210.429 | 1,946,373 | 1,946,573 | 4,101 | 53,049,959 |
| Poll | 2,048 | 210.335 | 210.342 | 1,946,699 | 1,946,899 | 4,101 | 53,049,959 |
| Slow writer with polling | 128 | 9.122 | 9.130 | 368,523 | 368,723 | 261 | 3,316,199 |

Median throughput differences were below 0.1% in this workload. Median peak
live allocations rose by 200 bytes per mode. Every paired run produced the
same event count and output length. These results characterize local processing
and backpressure. Network and downstream bridge costs require separate tests.

Run the candidate from the 1.5 checkout with the following commands. To reproduce
the control, copy the 1.5 `examples/metrics_budget.rs` into a 1.4.0 checkout, replace
`handle.metrics()` with `handle.progress()` and use the same commands.

```sh
cargo build --locked --release --no-default-features --example metrics_budget
target/release/examples/metrics_budget idle
target/release/examples/metrics_budget poll
target/release/examples/metrics_budget slow
```

## Runtime download scheduling

Local run before the pending-read optimization on 2026-12-13 using macOS
27.3 arm64, rustc 1.100.0, release, no default features. The single-input workload above uses 2,048 clear AAC
segments of 24,955 bytes each. Each process starts with four slots and 64 MiB.
The periodic and frequent modes alternate between two slots / 32 MiB and
four slots / 64 MiB inside commit callbacks. The source counts media reads,
excluding MAPs. No sampler thread or artificial delay runs in these modes.

After two warmups per mode, 12 rounds rotated the starting mode. Each
measurement times the writer in a fresh process after snapshot admission.
The Git checkout contains all 36 observations in
`docs/benchmarks/download-window-2026-12-13.csv`.

| Mode | Updates | Median MiB/s | Range MiB/s | Peak buffered bytes | Extra media reads |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fixed | 0 | 216.014 | 209.392–218.659 | 99,820 | 0 |
| Every 64 commits | 32 | 216.850 | 210.784–218.684 | 99,820 | 0 |
| Every commit | 2,048 | 216.862 | 214.135–218.074 | 99,820 | 0 |

All runs produced 53,049,959 output bytes and 4,101 events. Median throughput
differed by less than 0.4% from fixed, within the observed run-to-run spread.
The initial four ready segments set the same peak in every run. This workload
shows no measurable slowdown from frequent updates. Network latency, host
policy, contention between writers and cross-input eviction can change costs.

```sh
cargo build --locked --release --no-default-features --example metrics_budget
target/release/examples/metrics_budget fixed
target/release/examples/metrics_budget periodic
target/release/examples/metrics_budget frequent
```

### Expansion during a pending read

Local comparison on 2026-12-13 using macOS 27.3 arm64, rustc 1.100.0,
release, no default features, and the same RC lockfile for all three builds.
The original RC scanned once per ordered demand. The experimental
`recheck.patch` checked the revision under the session lock on each poll
and waited for a natural wake. The current RC signals the waiting writer
on growth and uses an atomic flag to skip unchanged scans.

The checkout example `examples/window_admission.rs` uses four clear AAC
fMP4 segments in memory. Source timers delay them by 250, 25, 250 and 25 ms
respectively. In the pending case, the second read synchronously raises the
target from two to four slots while holding the budget at 64 MiB. Times
start just before the first writer poll. Total times include output to memory.
Each cell is the median
of six fresh processes per build and mode after one warmup.

| Build | Fixed 2 total (ms) | Fixed 4 total (ms) | Pending 2 → 4 total (ms) | Third read starts after (ms), pending |
| --- | ---: | ---: | ---: | ---: |
| Original RC | 505.41 | 254.41 | 505.82 | 253.108 |
| Experimental recheck | 505.67 | 254.38 | 279.71 | 27.242 |
| Current RC | 505.36 | 254.09 | 254.20 | 0.111 |

Each timed run started exactly four media reads and committed four segments.
All normalized MP4 SHA-256 values matched. Signaling saved about 252 ms
relative to the original RC in this workload, where the third read is slow
and can overlap the first. No HTTP, SDK or JS bridge time is included.

Two fixed-window controls used four slots. The first measured 500,000
explicit polls per process with all four reads pending, a no-op waker and
Tokio cooperative budgeting disabled for the writer. The second used the
2,048-segment `metrics_budget fixed` workload above. Each column reports
the median of 12 processes per build after two warmups. All comparisons
rotated build order across rounds.

| Build | ns per pending poll | Fixed MiB/s |
| --- | ---: | ---: |
| Original RC | 113.68 | 237.25 |
| Experimental recheck | 116.39 | 236.94 |
| Current RC | 115.65 | 237.96 |

The current build cost about 2 ns more per repeated pending poll (+1.7%).
The fixed throughput difference (+0.3%) was within the observed spread.
All throughput runs had zero extra media reads and a 99,820-byte peak.
Individual observations are in `docs/benchmarks/window-admission-2026-12-13.csv`
in the Git checkout. To repeat one round, use the following commands.

```sh
cargo build --locked --release --no-default-features --example window_admission --example metrics_budget
target/release/examples/window_admission fixed2
target/release/examples/window_admission fixed4
target/release/examples/window_admission pending
target/release/examples/window_admission poll
target/release/examples/metrics_budget fixed
```

## Portable prefix verification

On 2026-12-13, a Native release build on Apple Silicon streamed a simulated
zero-padded final mdat. The timer covers the resumed writer through verified
truncation, where the test deliberately loses the host acknowledgement.
It excludes fixture construction. The synthetic padding exercises storage
arithmetic and hashing only. See [reproduction commands](runtime-tests.md#portable-recovery-verification).

| Committed bytes | Uncommitted tail | Read calls | Largest read | Archive | Wall time |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 8,388,608 | 2 MiB | 32 | 256 KiB | 8,824 B | 24.86 ms |
| 4,294,967,396 | 2 MiB | 16,385 | 256 KiB | 8,824 B | 8.39 s |

The isolated large test reported 5,177,344 bytes maximum RSS using
`/usr/bin/time -l` on the release test binary with `--ignored r09 --nocapture`.
A repeat alongside other tests took 9.11 s. The host synthesizes zeroes on
demand and retains no log per block. The engine also retains bounded metadata,
the init segment and pending replay samples. Checkpoint size varies with
the selected tracks, queued descriptors, samples and history. Measure
real storage and Promise latency separately.
