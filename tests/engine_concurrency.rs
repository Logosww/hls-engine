#![cfg(not(target_arch = "wasm32"))]
use hls_engine::{crypto::resource::ResourceOptions, playlist::*, *};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::AsyncWrite;
#[allow(dead_code)]
#[path = "support/sample_crypto.rs"]
mod sample;

const CAP: u64 = 1024 * 1024;
#[derive(Debug, Default)]
struct Observed {
    active: AtomicUsize,
    peak: AtomicUsize,
    started: Mutex<Vec<String>>,
    finished: Mutex<Vec<String>>,
    changed: tokio::sync::Notify,
    finished_changed: tokio::sync::Notify,
    first_after_successor: AtomicBool,
    hold_first: AtomicBool,
}
struct Active(Arc<Observed>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}
#[derive(Debug, Clone)]
struct Probe {
    memory: MemorySource,
    observed: Arc<Observed>,
    stall: bool,
    fail: Option<String>,
}
impl Source for Probe {
    fn create_session_with_options(
        &self,
        options: &SourceSessionOptions,
    ) -> Option<Arc<dyn Source>> {
        assert!(options.demand_driven());
        assert!(options.max_resource_bytes().is_some());
        Some(Arc::new(self.clone()))
    }
    fn read_text<'a>(
        &'a self,
        location: &'a SourceLocation,
    ) -> Pin<Box<dyn Future<Output = SourceResult<TextResource>> + Send + 'a>> {
        self.memory.read_text(location)
    }
    fn read_bytes<'a>(
        &'a self,
        location: &'a SourceLocation,
        range: Option<&'a ByteRange>,
    ) -> Pin<Box<dyn Future<Output = SourceResult<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            let SourceLocation::Url(url) = location else {
                unreachable!()
            };
            let name = url.path().to_string();
            let active = self.observed.active.fetch_add(1, Ordering::SeqCst) + 1;
            let _guard = Active(self.observed.clone());
            self.observed.peak.fetch_max(active, Ordering::SeqCst);
            self.observed.started.lock().unwrap().push(name.clone());
            self.observed.changed.notify_one();
            if self.observed.hold_first.load(Ordering::SeqCst) {
                if name == "/seg0.ts" {
                    std::future::pending::<()>().await;
                }
                if self.fail.as_ref() == Some(&name) {
                    return Err(Error::invalid("injected read failure"));
                }
                return Ok(vec![0; CAP as usize]);
            }
            if self.stall {
                std::future::pending::<()>().await;
            }
            // Delays keep reads in flight; explicit notification below enforces
            // ordering when a test requires the first segment to finish later.
            tokio::time::sleep(Duration::from_millis(if name == "/seg0.ts" {
                40
            } else {
                2
            }))
            .await;
            if self.fail.as_ref() == Some(&name) {
                return Err(Error::invalid("injected read failure"));
            }
            let successor = match name.as_str() {
                "/seg0.ts" => Some("/seg1.ts"),
                "/seg1.m4s" => Some("/seg2.m4s"),
                _ => None,
            };
            if let Some(successor) = successor
                && self.observed.first_after_successor.load(Ordering::SeqCst)
            {
                loop {
                    let wake = self.observed.finished_changed.notified();
                    if self
                        .observed
                        .finished
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|s| s == successor)
                    {
                        break;
                    }
                    wake.await;
                }
            }
            let bytes = self.memory.read_bytes(location, range).await?;
            self.observed.finished.lock().unwrap().push(name);
            self.observed.finished_changed.notify_one();
            Ok(bytes)
        })
    }
}
fn fixture() -> (Probe, PlaylistSnapshot) {
    let base = url::Url::parse("https://probe.test/input.m3u8").unwrap();
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url(base.clone()),
            content: include_str!("fixtures/multi_input/ts/input.m3u8").into(),
        },
        PlaylistContext::new(InputId::new("primary").unwrap(), 0),
    )
    .unwrap();
    let mut memory = MemorySource::new();
    for index in 0..6 {
        let name = format!("seg{index}.ts");
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/multi_input/ts")
                .join(&name),
        )
        .unwrap();
        memory = memory.segment(base.join(&name).unwrap().to_string(), bytes);
    }
    (
        Probe {
            memory,
            observed: Arc::new(Observed::default()),
            stall: false,
            fail: None,
        },
        snapshot,
    )
}
fn options(concurrency: usize, buffers: u64) -> EngineOptions {
    EngineOptions::default()
        .with_download_concurrency(concurrency)
        .with_limits(EngineLimits::default().with_download_buffer_bytes(CAP * buffers))
        .with_resources(ResourceOptions::default().with_limits(CAP, CAP * 2, 2))
}
fn session(
    source: Arc<dyn Source>,
    snapshot: &PlaylistSnapshot,
    options: EngineOptions,
    checkpoint: Option<EngineCheckpoint>,
) -> EngineSession {
    let id = InputId::new("primary").unwrap();
    let inputs = EngineInputs::new(EngineInput::new(id.clone(), source), EmbeddedAudio::Keep);
    let keys = sample::keys(Arc::new(sample::Provider));
    let session = match checkpoint {
        Some(cp) => EngineSession::restore(inputs, keys, options, cp),
        None => EngineSession::new(inputs, keys, options),
    }
    .unwrap();
    session.handle().accept_snapshot(&id, snapshot).unwrap();
    session.handle().end_input(&id).unwrap();
    session
}
async fn output(session: EngineSession) -> Vec<u8> {
    session
        .into_bytes(8 * 1024 * 1024, OutputFormat::FragmentedMp4)
        .await
        .unwrap()
        .0
}
async fn wait_started(observed: &Observed, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let wake = observed.changed.notified();
            if observed.started.lock().unwrap().len() >= count {
                return;
            }
            wake.await;
        }
    })
    .await
    .unwrap();
}
fn media_len(indices: std::ops::Range<usize>) -> u64 {
    indices
        .map(|i| {
            std::fs::metadata(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("tests/fixtures/multi_input/ts/seg{i}.ts")),
            )
            .unwrap()
            .len()
        })
        .sum()
}

fn assert_released(stats: &EngineDownloadStats) {
    assert_eq!(stats.in_flight(), 0);
    assert_eq!(stats.ready(), 0);
    assert_eq!(stats.buffered_bytes(), 0);
    assert_eq!(stats.reserved_bytes(), 0);
}

#[tokio::test]
async fn speculative_success_and_error_are_visible_before_the_first_commit() {
    for failed in [false, true] {
        let (mut probe, snapshot) = fixture();
        probe.observed.hold_first.store(true, Ordering::SeqCst);
        if failed {
            probe.fail = Some("/seg1.ts".into());
        }
        let session = session(
            Arc::new(probe),
            &snapshot,
            options(2, 8).with_resources(ResourceOptions::default().with_limits(
                4 * CAP,
                8 * CAP,
                2,
            )),
            None,
        );
        let handle = session.handle();
        let mut run = Box::pin(session.into_bytes(8 * 1024 * 1024, OutputFormat::FragmentedMp4));
        assert!(futures_util::poll!(&mut run).is_pending());
        let metrics = handle.metrics();
        assert_eq!(metrics.scope(), "session");
        assert_eq!(metrics.bytes_written(), 0);
        assert_eq!(metrics.inputs()[0].downloaded_bytes(), 0);
        assert_eq!(metrics.inputs()[0].committed_bytes(), 0);
        let stats = metrics.downloads();
        assert_eq!(stats.in_flight(), 1);
        assert_eq!(stats.ready(), 1);
        assert_eq!(stats.reserved_bytes(), 8 * CAP);
        let buffered = if failed { 0 } else { CAP };
        assert_eq!(stats.buffered_bytes(), buffered);
        assert_eq!(stats.peak_buffered_bytes(), buffered);
        drop(run);
        assert_released(handle.metrics().downloads());
        assert_eq!(handle.metrics().downloads().peak_buffered_bytes(), buffered);
        assert_eq!(handle.progress()[0].downloaded_bytes(), 0);
    }
}

#[tokio::test]
async fn two_sessions_have_independent_input_bytes_and_windows() {
    let (probe, snapshot) = fixture();
    let mut sessions = Vec::new();
    for concurrency in [1, 2] {
        let holder = Arc::new(Mutex::new(None::<EngineHandle>));
        let callback = holder.clone();
        let options = options(concurrency, 2).with_on_event(Arc::new(move |event| {
            if let EngineEvent::Committed { input, bytes } = event {
                let metrics = callback.lock().unwrap().as_ref().unwrap().metrics();
                assert_eq!(metrics.bytes_written(), bytes);
                assert_eq!(
                    input.committed_bytes(),
                    media_len(0..input.committed() as usize)
                );
                assert_eq!(
                    metrics.inputs()[0].committed_bytes(),
                    input.committed_bytes()
                );
            }
        }));
        let session = session(Arc::new(probe.clone()), &snapshot, options, None);
        let handle = session.handle();
        *holder.lock().unwrap() = Some(handle.clone());
        sessions.push(async move {
            let (out, report) = session
                .into_bytes(8 * 1024 * 1024, OutputFormat::FragmentedMp4)
                .await
                .unwrap();
            let metrics = handle.metrics();
            let stats = metrics.downloads();
            assert_released(stats);
            assert_eq!(report.media().download_stats(), stats);
            assert_eq!(stats.peak_buffered_bytes() == 0, concurrency == 1);
            assert_eq!(
                report.media().inputs()[0].downloaded_bytes(),
                media_len(0..6)
            );
            assert_eq!(handle.progress()[0].committed_bytes(), media_len(0..6));
            sample::canonical(out)
        });
    }
    let (a, b) = tokio::join!(sessions.pop().unwrap(), sessions.pop().unwrap());
    assert_eq!(a, b);
}

#[tokio::test]
async fn defaults_download_four_segments_concurrently() {
    let (probe, snapshot) = fixture();
    let expected = output(session(Arc::new(probe), &snapshot, options(1, 1), None)).await;
    let (probe, snapshot) = fixture();
    let observed = probe.observed.clone();
    let defaults = EngineOptions::default();
    assert_eq!(defaults.download_concurrency(), 4);
    assert_eq!(defaults.limits().download_buffer_bytes(), 64 * 1024 * 1024);
    let bytes = output(session(Arc::new(probe), &snapshot, defaults, None)).await;
    assert_eq!(observed.peak.load(Ordering::SeqCst), 4);
    assert_eq!(observed.started.lock().unwrap().len(), 6);
    assert_eq!(observed.active.load(Ordering::SeqCst), 0);
    assert_eq!(sample::canonical(bytes), sample::canonical(expected));
}

#[tokio::test]
async fn downloads_overlap_but_output_and_commits_keep_order() {
    let (probe, snapshot) = fixture();
    let expected = output(session(Arc::new(probe), &snapshot, options(1, 1), None)).await;
    for (concurrency, buffers, peak) in [(2, 2, 2), (4, 4, 4), (8, 2, 2), (4, 1, 1)] {
        let (probe, snapshot) = fixture();
        let observed = probe.observed.clone();
        observed
            .first_after_successor
            .store(peak > 1, Ordering::SeqCst);
        let commits = Arc::new(Mutex::new(Vec::new()));
        let log = commits.clone();
        let options = options(concurrency, buffers).with_on_event(Arc::new(move |event| {
            if let EngineEvent::Committed { input, .. } = event {
                log.lock().unwrap().push(input.committed());
            }
        }));
        let bytes = tokio::time::timeout(
            Duration::from_secs(10),
            output(session(Arc::new(probe), &snapshot, options, None)),
        )
        .await
        .expect("parallel reads must release the first segment");
        assert_eq!(observed.peak.load(Ordering::SeqCst), peak);
        assert_eq!(observed.active.load(Ordering::SeqCst), 0);
        assert_eq!(observed.started.lock().unwrap().len(), 6);
        if peak > 1 {
            assert_ne!(observed.finished.lock().unwrap()[0], "/seg0.ts");
        }
        assert_eq!(*commits.lock().unwrap(), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(
            sample::canonical(bytes),
            sample::canonical(expected.clone())
        );
    }
}
#[tokio::test]
async fn cancellation_and_dropping_writer_release_all_downloads() {
    tokio::task::LocalSet::new()
        .run_until(async {
            for cancel in [true, false] {
                let (mut probe, snapshot) = fixture();
                probe.stall = true;
                let observed = probe.observed.clone();
                let session = session(Arc::new(probe), &snapshot, options(2, 4), None);
                let handle = session.handle();
                let task = tokio::task::spawn_local(async move {
                    session
                        .into_bytes(8 * 1024 * 1024, OutputFormat::FragmentedMp4)
                        .await
                });
                wait_started(&observed, 2).await;
                // No read can finish. Only the control update can wake the
                // writer to fill the rest of the window.
                handle
                    .set_download_window(DownloadWindow::new(4, 4 * CAP))
                    .unwrap();
                wait_started(&observed, 4).await;
                assert_eq!(observed.active.load(Ordering::SeqCst), 4);
                if cancel {
                    handle.cancel();
                    let error = tokio::time::timeout(Duration::from_secs(5), task)
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap_err();
                    assert_eq!(error.kind(), EngineErrorKind::Cancelled);
                } else {
                    task.abort();
                    assert!(task.await.unwrap_err().is_cancelled());
                }
                assert_eq!(observed.active.load(Ordering::SeqCst), 0);
                assert_released(handle.metrics().downloads());
                assert_eq!(observed.started.lock().unwrap().len(), 4);
            }
        })
        .await;
}
struct BlockedWriter(Arc<tokio::sync::Notify>);
impl AsyncWrite for BlockedWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.0.notify_one();
        Poll::Pending
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}
#[tokio::test]
async fn blocked_output_does_not_refill_the_download_window() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (probe, snapshot) = fixture();
            let observed = probe.observed.clone();
            let session = session(Arc::new(probe), &snapshot, options(3, 3), None);
            let handle = session.handle();
            let blocked = Arc::new(tokio::sync::Notify::new());
            let signal = blocked.clone();
            let task = tokio::task::spawn_local(async move {
                session.write_to(&mut BlockedWriter(signal)).await
            });
            tokio::time::timeout(Duration::from_secs(5), blocked.notified())
                .await
                .unwrap();
            let before = observed.started.lock().unwrap().len();
            let frozen = handle.metrics();
            let applied = handle
                .set_download_window(DownloadWindow::new(1, 1))
                .unwrap();
            assert!(applied.over_target());
            assert_eq!(handle.metrics().downloads(), frozen.downloads());
            handle
                .set_download_window(DownloadWindow::new(6, 6 * CAP))
                .unwrap();
            assert_eq!(frozen.inputs()[0].downloaded_bytes(), media_len(0..1));
            assert_eq!(frozen.inputs()[0].committed_bytes(), 0);
            assert_eq!(frozen.downloads().reserved_bytes(), 2 * CAP);
            assert_eq!(frozen.downloads(), handle.metrics().downloads());
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(observed.started.lock().unwrap().len(), before);
            assert_eq!(before, 3);
            assert_eq!(frozen.downloads(), handle.metrics().downloads());
            handle.cancel();
            assert_eq!(
                task.await.unwrap().unwrap_err().kind(),
                EngineErrorKind::Cancelled
            );
            assert_released(handle.metrics().downloads());
            assert_eq!(observed.active.load(Ordering::SeqCst), 0);
        })
        .await;
}
#[tokio::test]
async fn future_download_error_is_reported_at_its_consumption_position() {
    let (mut probe, snapshot) = fixture();
    probe.fail = Some("/seg4.ts".into());
    let observed = probe.observed.clone();
    let session = session(Arc::new(probe), &snapshot, options(6, 6), None);
    let handle = session.handle();
    let error = session
        .into_bytes(8 * 1024 * 1024, OutputFormat::FragmentedMp4)
        .await
        .unwrap_err();
    assert_eq!(error.slot().unwrap(), snapshot.segments()[4].slot());
    assert!(handle.progress()[0].committed() > 0);
    assert_eq!(handle.progress()[0].downloaded_bytes(), media_len(0..4));
    assert_released(handle.metrics().downloads());
    assert_eq!(observed.active.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn encrypted_profiles_have_identical_serial_and_parallel_output() {
    for case in sample::cases() {
        let id = InputId::new("primary").unwrap();
        let base = url::Url::parse("https://probe.test/input.m3u8").unwrap();
        let snapshot = parse_playlist_snapshot(
            &TextResource {
                location: SourceLocation::Url(base.clone()),
                content: case.playlist.into(),
            },
            PlaylistContext::new(id, 0),
        )
        .unwrap();
        let mut memory = MemorySource::new();
        for (name, bytes) in case.files {
            memory = memory.segment(base.join(name).unwrap().to_string(), *bytes);
        }
        let source = Arc::new(memory);
        let serial = output(session(source.clone(), &snapshot, options(1, 1), None)).await;
        let parallel = output(session(source, &snapshot, options(4, 4), None)).await;
        assert_eq!(
            sample::canonical(serial),
            sample::canonical(parallel),
            "{}",
            case.name
        );
    }
}
#[tokio::test]
async fn checkpoint_replays_prefetched_uncommitted_segments() {
    let (probe, snapshot) = fixture();
    let source = Arc::new(probe);
    let expected = output(session(source.clone(), &snapshot, options(1, 1), None)).await;
    let root = std::env::temp_dir().join(format!("hls-concurrent-recovery-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let path = root.join("output.mp4");
    let latest = Arc::new(Mutex::new(None));
    let capture = latest.clone();
    let recovery = RecoveryOptions::new(Arc::new(move |cp| {
        if cp.bytes_written() > 0 {
            *capture.lock().unwrap() = Some(cp);
            return Err(EngineError::output(
                std::io::Error::other("interrupted checkpoint").into(),
            ));
        }
        Ok(())
    }));
    let initial = session(source.clone(), &snapshot, options(4, 4), None);
    let handle = initial.handle();
    assert!(
        initial
            .write_recoverable_to_file(&path, recovery)
            .await
            .is_err()
    );
    let input = &handle.progress()[0];
    assert_eq!(input.committed_bytes(), media_len(0..1));
    assert_eq!(input.downloaded_bytes(), media_len(0..1));
    assert_eq!(source.observed.active.load(Ordering::SeqCst), 0);
    let checkpoint =
        EngineCheckpoint::from_bytes(&latest.lock().unwrap().take().unwrap().to_bytes()).unwrap();
    let partial = path.with_extension("mp4.hls-partial");
    let prefix = std::fs::read(&partial).unwrap();
    assert_eq!(prefix.len() as u64, checkpoint.bytes_written());
    std::io::Write::write_all(
        &mut std::fs::OpenOptions::new()
            .append(true)
            .open(&partial)
            .unwrap(),
        b"uncommitted tail",
    )
    .unwrap();
    let holder = Arc::new(Mutex::new(None::<EngineHandle>));
    let callback = holder.clone();
    let configured = options(2, 2).with_on_event(Arc::new(move |event| {
        if let EngineEvent::Committed { input, .. } = event {
            let guard = callback.lock().unwrap();
            let h = guard.as_ref().unwrap();
            match input.committed() {
                2 => assert!(
                    h.set_download_window(DownloadWindow::new(1, 1))
                        .unwrap()
                        .over_target()
                ),
                3 => assert_eq!(
                    h.set_download_window(DownloadWindow::new(4, 4 * CAP))
                        .unwrap()
                        .revision(),
                    2
                ),
                _ => {}
            }
        }
    }));
    source.observed.started.lock().unwrap().clear();
    let resumed = session(source.clone(), &snapshot, configured, Some(checkpoint));
    let handle = resumed.handle();
    *holder.lock().unwrap() = Some(handle.clone());
    assert_eq!(handle.metrics().download_window().revision(), 0);
    assert_eq!(
        handle.metrics().downloads(),
        &EngineDownloadStats::default()
    );
    let report = resumed
        .write_recoverable_to_file(&path, RecoveryOptions::new(Arc::new(|_| Ok(()))))
        .await
        .unwrap();
    assert_eq!(report.media().inputs()[0].committed(), 6);
    assert_eq!(handle.metrics().download_window().revision(), 2);
    assert_eq!(
        *source.observed.started.lock().unwrap(),
        (1..6).map(|i| format!("/seg{i}.ts")).collect::<Vec<_>>()
    );
    assert!(std::fs::read(&path).unwrap().starts_with(&prefix));
    // Only segment 0 reached ordered consumption before the interruption.
    assert_eq!(
        report.media().inputs()[0].downloaded_bytes(),
        media_len(1..6)
    );
    assert_eq!(
        report.media().inputs()[0].committed_bytes(),
        media_len(1..6)
    );
    assert_eq!(
        sample::canonical(std::fs::read(&path).unwrap()),
        sample::canonical(expected)
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn pause_keeps_the_window_bounded_and_resume_finishes() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (probe, snapshot) = fixture();
            let observed = probe.observed.clone();
            let session = session(
                Arc::new(probe),
                &snapshot,
                options(3, 3).with_mode(EngineMode::Vod),
                None,
            );
            let handle = session.handle();
            let task = tokio::task::spawn_local(output(session));
            wait_started(&observed, 3).await;
            handle.pause().unwrap();
            tokio::time::timeout(Duration::from_secs(5), handle.wait_paused())
                .await
                .unwrap()
                .unwrap();
            let started = observed.started.lock().unwrap().len();
            let paused = handle.metrics();
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(observed.started.lock().unwrap().len(), started);
            assert_eq!(paused.downloads(), handle.metrics().downloads());
            assert_eq!(
                paused.inputs()[0].downloaded_bytes(),
                handle.progress()[0].downloaded_bytes()
            );
            handle.resume().unwrap();
            assert!(
                !tokio::time::timeout(Duration::from_secs(5), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(handle.progress()[0].committed(), 6);
            assert_released(handle.metrics().downloads());
            assert_eq!(observed.active.load(Ordering::SeqCst), 0);
        })
        .await;
}

struct Wait;
impl EngineWait for Wait {
    fn wait(&self, duration: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(duration))
    }
}
#[tokio::test]
async fn multiple_encrypted_inputs_share_the_download_window() {
    async fn run(concurrency: usize) -> Vec<u8> {
        let (video, video_snapshot) = sample::input("fmp4_avc_cenc", "video");
        let (audio, audio_snapshot) = sample::input("fmp4_aac_cbcs", "audio");
        let inputs = EngineInputs::new(video, EmbeddedAudio::Exclude)
            .with_audio(audio, TrackMetadata::new("en", "English"));
        let session = EngineSession::new(
            inputs,
            sample::keys(Arc::new(sample::Provider)),
            options(concurrency, 2).with_waiter(Arc::new(Wait), Duration::from_secs(5)),
        )
        .unwrap();
        session
            .handle()
            .accept_snapshot(&InputId::new("video").unwrap(), &video_snapshot)
            .unwrap();
        session
            .handle()
            .accept_snapshot(&InputId::new("audio").unwrap(), &audio_snapshot)
            .unwrap();
        output(session).await
    }
    assert_eq!(
        sample::canonical(run(1).await),
        sample::canonical(run(4).await)
    );
}

#[tokio::test]
async fn ranges_on_one_url_have_distinct_buffers_and_exact_reservations() {
    let (probe, snapshot) = fixture();
    let expected = output(session(
        Arc::new(probe.clone()),
        &snapshot,
        options(1, 1),
        None,
    ))
    .await;
    let mut playlist = include_str!("fixtures/multi_input/ts/input.m3u8").to_string();
    let mut bundle = Vec::new();
    let mut sizes = Vec::new();
    for index in 0..6 {
        let name = format!("seg{index}.ts");
        let bytes = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/multi_input/ts")
                .join(&name),
        )
        .unwrap();
        playlist = playlist.replace(
            &name,
            &format!(
                "#EXT-X-BYTERANGE:{}@{}\nbundle.ts",
                bytes.len(),
                bundle.len()
            ),
        );
        sizes.push(bytes.len() as u64);
        bundle.extend(bytes);
    }
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url("https://probe.test/input.m3u8".parse().unwrap()),
            content: playlist,
        },
        PlaylistContext::new(InputId::new("primary").unwrap(), 0),
    )
    .unwrap();
    let probe = Probe {
        memory: MemorySource::new().segment("https://probe.test/bundle.ts", bundle),
        observed: Arc::new(Observed::default()),
        stall: false,
        fail: None,
    };
    let observed = probe.observed.clone();
    let resource_cap = *sizes.iter().max().unwrap();
    let window = sizes.iter().take(3).sum();
    let options = EngineOptions::default()
        .with_download_concurrency(4)
        .with_limits(EngineLimits::default().with_download_buffer_bytes(window))
        .with_resources(ResourceOptions::default().with_limits(resource_cap, resource_cap * 2, 2));
    let session = session(Arc::new(probe), &snapshot, options, None);
    let handle = session.handle();
    let bytes = output(session).await;
    assert_eq!(
        handle.progress()[0].downloaded_bytes(),
        sizes.iter().sum::<u64>()
    );
    assert_eq!(
        handle.progress()[0].committed_bytes(),
        sizes.iter().sum::<u64>()
    );
    assert!(handle.metrics().downloads().peak_buffered_bytes() <= window);
    assert!(observed.peak.load(Ordering::SeqCst) > 1);
    assert!(observed.peak.load(Ordering::SeqCst) <= 4);
    assert_eq!(observed.started.lock().unwrap().len(), 6);
    assert_eq!(sample::canonical(bytes), sample::canonical(expected));
}

#[cfg(feature = "default-source")]
#[tokio::test]
async fn reqwest_engine_downloads_overlap_without_source_prefetch() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = url::Url::parse(&format!(
        "http://{}/input.m3u8",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let observed = Arc::new(Observed::default());
    let log = observed.clone();
    let server = tokio::spawn(async move {
        let mut workers = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (mut socket, _) = accepted.unwrap();
                    let log = log.clone();
                    workers.spawn(async move {
                        let mut request = Vec::new();
                        while !request.windows(4).any(|b| b == b"\r\n\r\n") {
                            let mut chunk = [0; 1024];
                            let n = socket.read(&mut chunk).await.unwrap();
                            if n == 0 { return; }
                            request.extend_from_slice(&chunk[..n]);
                        }
                        let text = String::from_utf8(request).unwrap();
                        let path = text.split_whitespace().nth(1).unwrap();
                        assert!((0..6).any(|i| path == format!("/seg{i}.ts")));
                        let active = log.active.fetch_add(1, Ordering::SeqCst) + 1;
                        let _guard = Active(log.clone());
                        log.peak.fetch_max(active, Ordering::SeqCst);
                        log.started.lock().unwrap().push(path.into());
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        let bytes = std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/multi_input/ts").join(&path[1..])).unwrap();
                        let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                        socket.write_all(headers.as_bytes()).await.unwrap();
                        socket.write_all(&bytes).await.unwrap();
                    });
                }
                Some(result) = workers.join_next(), if !workers.is_empty() => { result.unwrap(); }
            }
        }
    });
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url(base),
            content: include_str!("fixtures/multi_input/ts/input.m3u8").into(),
        },
        PlaylistContext::new(InputId::new("primary").unwrap(), 0),
    )
    .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let source = Arc::new(ReqwestSource::with_client(client));
    let session = session(source, &snapshot, options(3, 3), None);
    let handle = session.handle();
    let result = output(session).await;
    assert_eq!(handle.progress()[0].downloaded_bytes(), media_len(0..6));
    assert_eq!(handle.progress()[0].committed_bytes(), media_len(0..6));
    server.abort();
    let _ = server.await;
    assert!(!result.is_empty());
    assert_eq!(observed.peak.load(Ordering::SeqCst), 3);
    assert_eq!(observed.started.lock().unwrap().len(), 6);
}

#[tokio::test]
async fn encrypted_checkpoint_recovery_preserves_order_and_key_state() {
    for name in ["ts_avc_sample", "fmp4_avc_cenc", "fmp4_aac_cbcs"] {
        let case = sample::cases()
            .into_iter()
            .find(|case| case.name == name)
            .unwrap();
        let base = url::Url::parse("https://probe.test/input.m3u8").unwrap();
        let snapshot = parse_playlist_snapshot(
            &TextResource {
                location: SourceLocation::Url(base.clone()),
                content: case.playlist.into(),
            },
            PlaylistContext::new(InputId::new("primary").unwrap(), 0),
        )
        .unwrap();
        let mut memory = MemorySource::new();
        for (file, bytes) in case.files {
            memory = memory.segment(base.join(file).unwrap().to_string(), *bytes);
        }
        let source = Arc::new(memory);
        let expected = output(session(source.clone(), &snapshot, options(1, 1), None)).await;
        let root = std::env::temp_dir().join(format!(
            "hls-parallel-encrypted-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("output.mp4");
        let latest = Arc::new(Mutex::new(None));
        let capture = latest.clone();
        let recovery = RecoveryOptions::new(Arc::new(move |cp| {
            if cp.bytes_written() > 0 {
                *capture.lock().unwrap() = Some(cp);
                return Err(EngineError::output(
                    std::io::Error::other("interruption").into(),
                ));
            }
            Ok(())
        }));
        assert!(
            session(source.clone(), &snapshot, options(4, 4), None)
                .write_recoverable_to_file(&path, recovery)
                .await
                .is_err()
        );
        let checkpoint = latest.lock().unwrap().take().unwrap();
        session(source, &snapshot, options(4, 4), Some(checkpoint))
            .write_recoverable_to_file(&path, RecoveryOptions::new(Arc::new(|_| Ok(()))))
            .await
            .unwrap();
        assert_eq!(
            sample::canonical(std::fs::read(&path).unwrap()),
            sample::canonical(expected),
            "{name}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn invalid_download_windows_are_rejected_at_construction() {
    let (source, _) = fixture();
    for options in [
        options(0, 1),
        options(2, 0),
        options(2, 1).with_resources(ResourceOptions::default()),
    ] {
        let result = EngineSession::new(
            EngineInputs::new(
                EngineInput::new(InputId::new("primary").unwrap(), Arc::new(source.clone())),
                EmbeddedAudio::Keep,
            ),
            sample::keys(Arc::new(sample::Provider)),
            options,
        );
        assert!(matches!(result, Err(error) if error.kind() == EngineErrorKind::InvalidOptions));
    }
}

#[tokio::test]
async fn live_snapshot_updates_refill_only_admitted_segments() {
    let (probe, snapshot) = fixture();
    let expected = output(session(Arc::new(probe), &snapshot, options(1, 1), None)).await;
    let (probe, _) = fixture();
    let observed = probe.observed.clone();
    let id = InputId::new("primary").unwrap();
    let parse = |text: String, revision| {
        parse_playlist_snapshot(
            &TextResource {
                location: SourceLocation::Url("https://probe.test/input.m3u8".parse().unwrap()),
                content: text,
            },
            PlaylistContext::new(InputId::new("primary").unwrap(), 0).with_revision(revision),
        )
        .unwrap()
    };
    let text = include_str!("fixtures/multi_input/ts/input.m3u8");
    let first = parse(
        format!("{}seg2.ts\n", text.split("seg2.ts").next().unwrap()),
        0,
    );
    let next = parse(text.into(), 1);
    let holder = Arc::new(Mutex::new(None::<EngineHandle>));
    let callback = holder.clone();
    let configured = options(3, 3).with_on_event(Arc::new(move |event| {
        if let EngineEvent::Committed { input, .. } = event
            && input.committed() == 1
        {
            callback
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .accept_snapshot(&InputId::new("primary").unwrap(), &next)
                .unwrap();
        }
    }));
    let session = EngineSession::new(
        EngineInputs::new(
            EngineInput::new(id.clone(), Arc::new(probe)),
            EmbeddedAudio::Keep,
        ),
        sample::keys(Arc::new(sample::Provider)),
        configured,
    )
    .unwrap();
    let handle = session.handle();
    *holder.lock().unwrap() = Some(handle.clone());
    handle.accept_snapshot(&id, &first).unwrap();
    let actual = tokio::time::timeout(Duration::from_secs(5), output(session))
        .await
        .unwrap();
    assert_eq!(observed.started.lock().unwrap().len(), 6);
    assert_eq!(observed.peak.load(Ordering::SeqCst), 3);
    assert_eq!(handle.progress()[0].committed(), 6);
    assert_eq!(handle.progress()[0].committed_bytes(), media_len(0..6));
    assert_eq!(sample::canonical(actual), sample::canonical(expected));
}

#[tokio::test]
async fn audio_demand_evicts_ready_video_without_counting_it_twice() {
    let video = sample::cases()
        .into_iter()
        .find(|case| case.name == "fmp4_avc_clear")
        .unwrap();
    let mut text = video.playlist.to_owned();
    let mut memory = MemorySource::new();
    let mut expected = 0;
    for (name, data) in video.files {
        memory = memory.segment(format!("https://probe.test/{name}"), *data);
        if name.ends_with(".m4s") {
            text = text.replace(name, &format!("#EXT-X-BYTERANGE:{}@0\n{name}", data.len()));
            expected += data.len() as u64;
        }
    }
    let observed = Arc::new(Observed::default());
    observed.first_after_successor.store(true, Ordering::SeqCst);
    let video = Probe {
        memory,
        observed: observed.clone(),
        stall: false,
        fail: None,
    };
    let id = InputId::new("video").unwrap();
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url("https://probe.test/index".parse().unwrap()),
            content: text,
        },
        PlaylistContext::new(id.clone(), 0),
    )
    .unwrap();
    let (audio, audio_snapshot) = sample::input("fmp4_aac_clear", "audio");
    let inputs = EngineInputs::new(
        EngineInput::new(id.clone(), Arc::new(video)),
        EmbeddedAudio::Exclude,
    )
    .with_audio(audio, TrackMetadata::new("en", "English"));
    // Both ranged video segments fit. One un-ranged audio request needs the entire budget.
    let session = EngineSession::new(
        inputs,
        sample::keys(Arc::new(sample::Provider)),
        options(2, 1).with_waiter(Arc::new(Wait), Duration::from_secs(5)),
    )
    .unwrap();
    let handle = session.handle();
    handle.accept_snapshot(&id, &snapshot).unwrap();
    handle
        .accept_snapshot(&InputId::new("audio").unwrap(), &audio_snapshot)
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), output(session))
        .await
        .unwrap();
    let finished = observed.finished.lock().unwrap();
    assert_eq!(finished.iter().filter(|s| *s == "/seg2.m4s").count(), 2);
    let progress = handle.progress();
    let audio = sample::cases()
        .into_iter()
        .find(|case| case.name == "fmp4_aac_clear")
        .unwrap();
    let audio_bytes = audio
        .files
        .iter()
        .filter(|(name, _)| name.ends_with(".m4s"))
        .map(|(_, data)| data.len() as u64)
        .sum::<u64>();
    for (lane, size) in progress.iter().zip([expected, audio_bytes]) {
        assert_eq!(lane.downloaded_bytes(), size);
        assert_eq!(lane.committed_bytes(), size);
    }
    assert_released(handle.metrics().downloads());
}

#[tokio::test]
async fn short_range_does_not_reach_ordered_consumption() {
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url("https://probe.test/input.m3u8".parse().unwrap()),
            content: format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1,\n#EXT-X-BYTERANGE:{}@0\nseg1.ts\n#EXT-X-ENDLIST\n", CAP + 1),
        },
        PlaylistContext::new(InputId::new("primary").unwrap(), 0),
    ).unwrap();
    for concurrency in [1, 2] {
        let (probe, _) = fixture();
        // The probe returns 1 MiB even though the request asks for one more byte.
        probe.observed.hold_first.store(true, Ordering::SeqCst);
        let options = options(concurrency, 4)
            .with_resources(ResourceOptions::default().with_limits(2 * CAP, 4 * CAP, 2));
        let session = session(Arc::new(probe), &snapshot, options, None);
        let handle = session.handle();
        let error = session.write_to(&mut tokio::io::sink()).await.unwrap_err();
        assert_eq!(
            error.resource_error().unwrap().kind(),
            crypto::resource::ResourceErrorKind::InvalidRange
        );
        assert_eq!(
            handle.metrics().downloads(),
            &EngineDownloadStats::default()
        );
        let input = &handle.progress()[0];
        assert_eq!((input.downloaded_bytes(), input.committed_bytes()), (0, 0));
    }
}

#[path = "support/download_window.rs"]
mod download_window;

#[tokio::test]
async fn runtime_window_admission() {
    download_window::run().await;
}

#[tokio::test]
async fn cloned_handles_order_updates_without_affecting_other_sessions_or_probe() {
    let (source, snapshot) = fixture();
    let source = Arc::new(source);
    let one = session(source.clone(), &snapshot, options(2, 2), None);
    let two = session(source.clone(), &snapshot, options(4, 4), None);
    let h = one.handle();
    let independent = two.handle();
    let mut writer = Box::pin(output(one));
    assert!(futures_util::poll!(&mut writer).is_pending());
    let (input, playlist) = sample::input("fmp4_avc_clear", "probe");
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let workers = [3, 5].map(|n| {
        let handle = h.clone();
        let ready = barrier.clone();
        std::thread::spawn(move || {
            ready.wait();
            (1..=1000)
                .map(|i| {
                    let target = DownloadWindow::new(n, n as u64 * CAP + i);
                    let applied = handle.set_download_window(target).unwrap();
                    assert_eq!(applied.target(), target);
                    let snapshot = handle.metrics();
                    let status = snapshot.download_window();
                    assert!(status.revision() >= applied.revision());
                    assert_eq!(status.buffer_bytes() / CAP, status.concurrency() as u64);
                    applied
                })
                .collect::<Vec<_>>()
        })
    });
    barrier.wait();
    let (probed, other) = tokio::join!(probe(ProbeRequest::new(input, playlist)), output(two));
    assert_eq!(probed.unwrap().status, ProbeStatus::Complete);
    assert_eq!(independent.metrics().download_window().revision(), 0);
    let mut changes = workers
        .into_iter()
        .flat_map(|worker| worker.join().unwrap())
        .collect::<Vec<_>>();
    changes.sort_by_key(DownloadWindowStatus::revision);
    for (i, change) in changes.iter().enumerate() {
        assert_eq!(change.revision(), i as u64 + 1);
    }
    assert_eq!(changes.last().unwrap(), h.metrics().download_window());
    assert_eq!(sample::canonical(writer.await), sample::canonical(other));
}

// The first poll may change the target after later slots have been reserved.
// Destructors must also be able to query and attempt updates on writer drop.
#[tokio::test]
async fn reentrant_source_and_concurrent_writer_drop() {
    #[derive(Default)]
    struct Reentrant {
        control: std::sync::OnceLock<EngineHandle>,
        starts: AtomicUsize,
        closed: AtomicUsize,
    }
    impl std::fmt::Debug for Reentrant {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Reentrant")
        }
    }
    struct Pending<'a>(&'a Reentrant);
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            let h = self.0.control.get().unwrap();
            assert_released(h.metrics().downloads());
            if h.set_download_window(DownloadWindow::new(1, 1))
                .is_err_and(|e| e.kind() == EngineErrorKind::Closed)
            {
                self.0.closed.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
    impl Source for Reentrant {
        fn read_text<'a>(
            &'a self,
            _: &'a SourceLocation,
        ) -> Pin<Box<dyn Future<Output = SourceResult<TextResource>> + Send + 'a>> {
            unreachable!()
        }
        fn read_bytes<'a>(
            &'a self,
            _: &'a SourceLocation,
            _: Option<&'a ByteRange>,
        ) -> Pin<Box<dyn Future<Output = SourceResult<Vec<u8>>> + Send + 'a>> {
            Box::pin(async move {
                let _pending = Pending(self);
                if self.starts.fetch_add(1, Ordering::SeqCst) == 0 {
                    let h = self.control.get().unwrap();
                    assert_eq!(h.metrics().downloads().in_flight(), 4);
                    assert!(
                        h.set_download_window(DownloadWindow::new(1, 1))
                            .unwrap()
                            .over_target()
                    );
                }
                std::future::pending().await
            })
        }
    }
    let (_, snapshot) = fixture();
    let source = Arc::new(Reentrant::default());
    let s = session(source.clone(), &snapshot, options(4, 4), None);
    let h = s.handle();
    source.control.get_or_init(|| h.clone());
    let mut run = Box::pin(output(s));
    assert!(futures_util::poll!(&mut run).is_pending());
    assert_eq!(source.starts.load(Ordering::SeqCst), 4);
    let start = Arc::new(std::sync::Barrier::new(2));
    let ready = start.clone();
    let other = h.clone();
    let update = std::thread::spawn(move || {
        ready.wait();
        other.set_download_window(DownloadWindow::new(2, 2 * CAP))
    });
    start.wait();
    drop(run);
    let expected = match update.join().unwrap() {
        Ok(status) => {
            assert_eq!(status.revision(), 2);
            status.target()
        }
        Err(error) => {
            assert_eq!(error.kind(), EngineErrorKind::Closed);
            DownloadWindow::new(1, 1)
        }
    };
    assert_eq!(h.metrics().download_window().target(), expected);
    assert_eq!(source.closed.load(Ordering::SeqCst), 4);
}
