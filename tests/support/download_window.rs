//! Deterministic admission tests shared by native and actual WASM writers.
use super::sample;
use hls_engine::{playlist::*, *};
use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::Poll,
};
use tokio::sync::Semaphore;

const MAX: u64 = 16 << 20;
const PLAYLIST: &str = include_str!("../fixtures/multi_input/ts/input.m3u8");
const SEGMENTS: [&[u8]; 6] = [
    include_bytes!("../fixtures/multi_input/ts/seg0.ts"),
    include_bytes!("../fixtures/multi_input/ts/seg1.ts"),
    include_bytes!("../fixtures/multi_input/ts/seg2.ts"),
    include_bytes!("../fixtures/multi_input/ts/seg3.ts"),
    include_bytes!("../fixtures/multi_input/ts/seg4.ts"),
    include_bytes!("../fixtures/multi_input/ts/seg5.ts"),
];

#[derive(Debug)]
struct Gate {
    started: Mutex<Vec<usize>>,
    released: Mutex<Vec<usize>>,
    gates: [Semaphore; 6],
    fail: Option<usize>,
}
impl Gate {
    fn new(fail: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            started: Mutex::default(),
            released: Mutex::default(),
            gates: std::array::from_fn(|_| Semaphore::new(0)),
            fail,
        })
    }
    fn allow_all(&self) {
        for gate in &self.gates {
            gate.close();
        }
    }
    fn assert_starts(&self, count: usize) {
        assert_eq!(
            *self.started.lock().unwrap(),
            (0..count).collect::<Vec<_>>()
        );
    }
}
struct Read<'a>(&'a Gate, usize);
impl Drop for Read<'_> {
    fn drop(&mut self) {
        self.0.released.lock().unwrap().push(self.1);
    }
}
impl Source for Gate {
    fn read_text<'a>(
        &'a self,
        _: &'a SourceLocation,
    ) -> Pin<Box<dyn Future<Output = SourceResult<TextResource>> + Send + 'a>> {
        unreachable!()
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
            let i = url.path()[4..5].parse::<usize>().unwrap();
            self.started.lock().unwrap().push(i);
            let _guard = Read(self, i);
            self.gates[i].acquire().await.unwrap_err();
            if self.fail == Some(i) {
                return Err(Error::invalid("injected failure"));
            }
            if let Some(r) = range {
                assert_eq!((r.offset, r.length), (0, SEGMENTS[i].len() as u64));
            }
            Ok(SEGMENTS[i].to_vec())
        })
    }
}
fn snapshot(name: &str, text: &str) -> PlaylistSnapshot {
    parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url("https://gate.test/index".parse().unwrap()),
            content: text.into(),
        },
        PlaylistContext::new(InputId::new(name).unwrap(), 0),
    )
    .unwrap()
}
fn session(source: &Arc<Gate>, text: &str, options: EngineOptions) -> EngineSession {
    let id = InputId::new("a").unwrap();
    let session = EngineSession::new(
        EngineInputs::new(
            EngineInput::new(id.clone(), source.clone()),
            EmbeddedAudio::Keep,
        ),
        sample::keys(Arc::new(sample::Provider)),
        options,
    )
    .unwrap();
    session
        .handle()
        .accept_snapshot(&id, &snapshot("a", text))
        .unwrap();
    session
}
async fn pending(mut run: Pin<&mut impl Future>) {
    std::future::poll_fn(|cx| {
        assert!(run.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}
fn check_closed(handle: &EngineHandle) {
    let before = handle.metrics();
    assert_eq!(
        handle
            .set_download_window(DownloadWindow::new(1, 1))
            .unwrap_err()
            .kind(),
        EngineErrorKind::Closed
    );
    assert_eq!(handle.metrics().download_window(), before.download_window());
}
fn window(n: usize) -> DownloadWindow {
    DownloadWindow::new(n, n as u64 * MAX)
}
pub async fn run() -> serde_json::Value {
    use sha2::{Digest, Sha256};
    let mut results = serde_json::Map::new();
    let fixed = cross_input(4).await;
    for n in [2, 1] {
        assert_eq!(cross_input(n).await, fixed);
    }
    pending_growth().await;
    lifecycle().await;
    isolation().await;
    let gate = Gate::new(None);
    gate.allow_all();
    let serial = session(
        &gate,
        PLAYLIST,
        EngineOptions::default().with_download_concurrency(1),
    );
    let (baseline, report) = serial
        .into_bytes(1 << 20, OutputFormat::FragmentedMp4)
        .await
        .unwrap();
    assert_eq!(
        report.media().download_stats(),
        &EngineDownloadStats::default()
    );
    let baseline = sample::canonical(baseline);
    for scenario in ["shrink", "bytes", "expand", "serial"] {
        let gate = Gate::new(None);
        let mut text = PLAYLIST.to_string();
        if scenario == "bytes" {
            for i in [1, 4] {
                text = text.replace(
                    &format!("seg{i}.ts"),
                    &format!("#EXT-X-BYTERANGE:{}@0\nseg{i}.ts", SEGMENTS[i].len()),
                );
            }
        }
        let s = session(
            &gate,
            &text,
            EngineOptions::default().with_download_concurrency(1),
        );
        let handle = s.handle();
        assert_eq!(handle.metrics().download_window().revision(), 0);
        let initial = if scenario == "expand" { 2 } else { 4 };
        let applied = handle.set_download_window(window(initial)).unwrap();
        assert_eq!(applied.revision(), 1);
        assert_eq!(
            handle.clone().set_download_window(window(initial)).unwrap(),
            applied
        );
        gate.assert_starts(0);
        let mut run = Box::pin(s.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
        pending(run.as_mut()).await;
        gate.assert_starts(initial);
        let before = handle.metrics();
        for bad in [
            window(0),
            DownloadWindow::new(0, MAX),
            DownloadWindow::new(1, 0),
            DownloadWindow::new(2, MAX - 1),
        ] {
            assert_eq!(
                handle.set_download_window(bad).unwrap_err().kind(),
                EngineErrorKind::InvalidOptions
            );
            let after = handle.metrics();
            assert_eq!(after.download_window(), before.download_window());
            assert_eq!(after.downloads(), before.downloads());
        }
        match scenario {
            "shrink" => {
                assert_eq!(before.downloads().reserved_bytes(), 4 * MAX);
                let status = handle.set_download_window(window(2)).unwrap();
                assert!(status.over_target());
                assert!(gate.released.lock().unwrap().is_empty());
                for (index, starts, slots) in [(0, 4, 3), (1, 4, 2), (2, 5, 2)] {
                    gate.gates[index].close();
                    pending(run.as_mut()).await;
                    gate.assert_starts(starts);
                    let metrics = handle.metrics();
                    assert_eq!(metrics.downloads().reserved_bytes(), slots * MAX);
                    assert_eq!(metrics.download_window().over_target(), slots > 2);
                }
            }
            "bytes" => {
                assert_eq!(
                    before.downloads().reserved_bytes(),
                    3 * MAX + SEGMENTS[1].len() as u64
                );
                let budget = MAX + SEGMENTS[4].len() as u64 - 1;
                assert!(
                    handle
                        .set_download_window(DownloadWindow::new(4, budget))
                        .unwrap()
                        .over_target()
                );
                for i in 0..3 {
                    gate.gates[i].close();
                    pending(run.as_mut()).await;
                    gate.assert_starts(4);
                }
                assert_eq!(handle.metrics().downloads().reserved_bytes(), MAX);
                gate.gates[3].close();
                pending(run.as_mut()).await;
                gate.assert_starts(5);
                assert_eq!(
                    handle.metrics().downloads().reserved_bytes(),
                    SEGMENTS[4].len() as u64
                );
            }
            "expand" => {
                handle
                    .set_download_window(DownloadWindow::new(8, 3 * MAX))
                    .unwrap();
                gate.assert_starts(2);
                // No Source has completed. Growth must still admit a third
                // read on the next poll, and only one fits this budget.
                pending(run.as_mut()).await;
                gate.assert_starts(3);
                assert_eq!(handle.metrics().downloads().reserved_bytes(), 3 * MAX);
                gate.gates[0].close();
                pending(run.as_mut()).await;
                gate.assert_starts(4);
                assert_eq!(handle.metrics().downloads().reserved_bytes(), 3 * MAX);
                handle.set_download_window(window(8)).unwrap();
                // A byte-only expansion must also refill behind a pending head.
                gate.assert_starts(4);
                for _ in 0..3 {
                    pending(run.as_mut()).await;
                    gate.assert_starts(6);
                }
                assert_eq!(handle.metrics().downloads().reserved_bytes(), 5 * MAX);
                gate.gates[1].close();
                pending(run.as_mut()).await;
                gate.assert_starts(6);
                assert_eq!(handle.metrics().downloads().reserved_bytes(), 4 * MAX);
            }
            "serial" => {
                gate.gates[1].close();
                pending(run.as_mut()).await;
                assert_eq!(handle.metrics().downloads().ready(), 1);
                handle
                    .set_download_window(DownloadWindow::new(1, 1))
                    .unwrap();
                for i in [0, 2, 3] {
                    gate.gates[i].close();
                    pending(run.as_mut()).await;
                    gate.assert_starts(if i == 3 { 5 } else { 4 });
                }
                let drained = *handle.metrics().downloads();
                assert_eq!(drained.reserved_bytes(), 0);
                assert!(drained.peak_buffered_bytes() > 0);
                handle.set_download_window(window(4)).unwrap();
                pending(run.as_mut()).await;
                gate.assert_starts(5);
                assert_eq!(handle.metrics().downloads(), &drained);
                gate.gates[4].close();
                pending(run.as_mut()).await;
                assert_eq!(handle.metrics().downloads().in_flight(), 1);
            }
            _ => unreachable!(),
        }
        gate.allow_all();
        let (out, report) = run.await.unwrap();
        gate.assert_starts(6);
        assert_eq!(report.media().inputs()[0].committed(), 6);
        let normalized = sample::canonical(out);
        assert_eq!(normalized, baseline);
        let metrics = handle.metrics();
        results.insert(
            scenario.into(),
            serde_json::json!({
                "hash": format!("{:x}", Sha256::digest(normalized)),
                "revision": metrics.download_window().revision().to_string(),
                "peak_buffered_bytes": metrics.downloads().peak_buffered_bytes().to_string(),
                "starts": *gate.started.lock().unwrap(),
                "released": *gate.released.lock().unwrap(),
            }),
        );
        check_closed(&handle);
    }
    let gate = Gate::new(Some(1));
    gate.gates[1].close();
    let s = session(
        &gate,
        PLAYLIST,
        EngineOptions::default().with_download_concurrency(2),
    );
    let handle = s.handle();
    let mut run = Box::pin(s.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
    pending(run.as_mut()).await;
    let stats = *handle.metrics().downloads();
    assert_eq!(
        (
            stats.ready(),
            stats.in_flight(),
            stats.reserved_bytes(),
            stats.buffered_bytes()
        ),
        (1, 1, 2 * MAX, 0)
    );
    handle.set_download_window(window(1)).unwrap();
    gate.allow_all();
    let error = run.await.unwrap_err();
    assert_eq!(
        error.slot(),
        Some(snapshot("a", PLAYLIST).segments()[1].slot())
    );
    gate.assert_starts(2);
    check_closed(&handle);
    serde_json::json!({"cases": results, "multi_hash": format!("{:x}", Sha256::digest(fixed))})
}

// A never-ready head must not require a Source wake, even on WASM.
// Poll with a separate waker so manual polling cannot hide a lost notification.
async fn pending_growth() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};
    #[derive(Default)]
    struct Counter(AtomicUsize);
    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    for end in ["cancel", "drop", "stop", "failure"] {
        let gate = Gate::new((end == "failure").then_some(3));
        let s = session(
            &gate,
            PLAYLIST,
            EngineOptions::default()
                .with_mode(EngineMode::Vod)
                .with_download_concurrency(2),
        );
        let handle = s.handle();
        let mut run = Box::pin(s.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
        let counter = Arc::new(Counter::default());
        let waker = Waker::from(counter.clone());
        fn poll(mut writer: Pin<&mut impl Future>, waker: &Waker) {
            assert!(
                writer
                    .as_mut()
                    .poll(&mut Context::from_waker(waker))
                    .is_pending()
            );
        }
        poll(run.as_mut(), &waker);
        gate.assert_starts(2);
        let wakes = || counter.0.load(Ordering::Relaxed);
        let before = wakes();
        let same = handle.metrics().download_window().target();
        assert_eq!(handle.set_download_window(same).unwrap().revision(), 0);
        assert_eq!(wakes(), before);
        handle.set_download_window(window(3)).unwrap();
        let notified = wakes();
        assert!(notified > before);
        handle.set_download_window(window(5)).unwrap();
        handle.set_download_window(window(4)).unwrap();
        assert_eq!(wakes(), notified);
        gate.assert_starts(2);
        if end == "cancel" {
            handle.cancel();
            assert_eq!(run.await.unwrap_err().kind(), EngineErrorKind::Cancelled);
            gate.assert_starts(2);
        } else if end == "stop" {
            handle.stop();
            poll(run.as_mut(), &waker);
            gate.assert_starts(2);
            gate.allow_all();
            run.await.unwrap();
        } else if end == "drop" {
            handle.pause().unwrap();
            poll(run.as_mut(), &waker);
            gate.assert_starts(2);
            handle.resume().unwrap();
            poll(run.as_mut(), &waker);
            gate.assert_starts(4);
            drop(run);
        } else {
            gate.gates[3].close();
            poll(run.as_mut(), &waker);
            gate.assert_starts(4);
            let stats = *handle.metrics().downloads();
            assert_eq!(
                (stats.in_flight(), stats.ready(), stats.buffered_bytes()),
                (3, 1, 0)
            );
            handle.set_download_window(window(1)).unwrap();
            gate.allow_all();
            assert_eq!(
                run.await.unwrap_err().slot(),
                Some(snapshot("a", PLAYLIST).segments()[3].slot())
            );
            gate.assert_starts(4);
        }
        check_closed(&handle);
        assert_eq!(handle.metrics().downloads().reserved_bytes(), 0);
        assert_eq!(
            gate.started.lock().unwrap().len(),
            gate.released.lock().unwrap().len()
        );
    }
}

async fn isolation() {
    let a = Gate::new(None);
    let b = Gate::new(None);
    let inspect = Gate::new(None);
    let first = session(&a, PLAYLIST, EngineOptions::default());
    let second = session(&b, PLAYLIST, EngineOptions::default());
    let handle = first.handle();
    let other = second.handle();
    let mut first = Box::pin(first.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
    let mut second = Box::pin(second.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
    let mut checking = Box::pin(probe(ProbeRequest::new(
        EngineInput::new(InputId::new("a").unwrap(), inspect.clone()),
        snapshot("a", PLAYLIST),
    )));
    pending(first.as_mut()).await;
    pending(second.as_mut()).await;
    pending(checking.as_mut()).await;
    handle.clone().set_download_window(window(1)).unwrap();
    assert_eq!(handle.set_download_window(window(2)).unwrap().revision(), 2);
    assert_eq!(other.metrics().download_window().revision(), 0);
    assert_eq!(other.metrics().downloads().in_flight(), 4);
    inspect.assert_starts(1);
    inspect.allow_all();
    assert_eq!(checking.await.unwrap().status, ProbeStatus::Complete);
    inspect.assert_starts(1);
    a.allow_all();
    b.allow_all();
    assert_eq!(
        sample::canonical(first.await.unwrap().0),
        sample::canonical(second.await.unwrap().0)
    );
}

struct Wait;
impl EngineWait for Wait {
    #[cfg(not(target_arch = "wasm32"))]
    fn wait(&self, _: std::time::Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::pending())
    }
    #[cfg(target_arch = "wasm32")]
    fn wait(&self, _: std::time::Duration) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        Box::pin(std::future::pending())
    }
}

// Both inputs deliberately use identical URLs. The first demand on b may
// evict only the tail needed to admit it, even when a was above target.
async fn cross_input(target: usize) -> Vec<u8> {
    let a = Gate::new(None);
    let b = Gate::new(None);
    let input = |name, source| EngineInput::new(InputId::new(name).unwrap(), source);
    let inputs = EngineInputs::new(input("a", a.clone()), EmbeddedAudio::Keep)
        .with_audio(input("b", b.clone()), TrackMetadata::new("en", "English"));
    let s = EngineSession::new(
        inputs,
        sample::keys(Arc::new(sample::Provider)),
        EngineOptions::default().with_waiter(Arc::new(Wait), std::time::Duration::from_secs(5)),
    )
    .unwrap();
    let handle = s.handle();
    for name in ["a", "b"] {
        handle
            .accept_snapshot(&InputId::new(name).unwrap(), &snapshot(name, PLAYLIST))
            .unwrap();
    }
    let mut run = Box::pin(s.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
    pending(run.as_mut()).await;
    a.assert_starts(4);
    b.assert_starts(0);
    handle.set_download_window(window(target)).unwrap();
    assert!(a.released.lock().unwrap().is_empty());
    a.gates[0].close();
    pending(run.as_mut()).await;
    b.assert_starts(1);
    assert_eq!(
        *a.released.lock().unwrap(),
        match target {
            4 => vec![0],
            2 => vec![0, 3, 2],
            1 => vec![0, 3, 2, 1],
            _ => unreachable!(),
        }
    );
    a.allow_all();
    b.allow_all();
    let (out, report) = run.await.unwrap();
    for input in report.media().inputs() {
        assert_eq!(input.committed(), 6);
        assert_eq!(
            input.committed_bytes(),
            SEGMENTS.iter().map(|b| b.len() as u64).sum::<u64>()
        );
    }
    sample::canonical(out)
}

async fn lifecycle() {
    for end in ["stop", "cancel", "drop"] {
        let gate = Gate::new(None);
        gate.gates[1].close();
        let s = session(&gate, PLAYLIST, EngineOptions::default());
        let handle = s.handle();
        let mut run = Box::pin(s.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
        pending(run.as_mut()).await;
        let peak = handle.metrics().downloads().peak_buffered_bytes();
        assert!(peak > 0);
        match end {
            "stop" => {
                handle.stop();
                check_closed(&handle);
                gate.allow_all();
                assert_eq!(
                    run.await.unwrap().1.media().end_reason(),
                    EngineEndReason::Stop
                );
            }
            "cancel" => {
                handle.cancel();
                check_closed(&handle);
                assert_eq!(run.await.unwrap_err().kind(), EngineErrorKind::Cancelled);
            }
            _ => drop(run),
        }
        check_closed(&handle);
        let stats = *handle.metrics().downloads();
        assert_eq!(stats.reserved_bytes(), 0);
        assert!(stats.peak_buffered_bytes() >= peak);
        assert_eq!(
            gate.started.lock().unwrap().len(),
            gate.released.lock().unwrap().len()
        );
    }
    for kind in ["", "#EXT-X-PLAYLIST-TYPE:EVENT\n"] {
        let text = PLAYLIST
            .replace("#EXT-X-ENDLIST", "")
            .replace("#EXT-X-VERSION:3", kind);
        let gate = Gate::new(None);
        let s = session(&gate, &text, EngineOptions::default());
        let handle = s.handle();
        assert_eq!(
            handle.pause().unwrap_err().kind(),
            EngineErrorKind::PauseUnsupported
        );
        handle.set_download_window(window(2)).unwrap();
        handle.end_input(&InputId::new("a").unwrap()).unwrap();
        gate.allow_all();
        assert!(
            s.into_bytes(1 << 20, OutputFormat::FragmentedMp4)
                .await
                .is_ok()
        );
        gate.assert_starts(6);
    }

    let gate = Gate::new(None);
    let holder = Arc::new(Mutex::new(None::<EngineHandle>));
    let callback = holder.clone();
    let options = EngineOptions::default()
        .with_mode(EngineMode::Vod)
        .with_download_concurrency(1)
        .with_on_event(Arc::new(move |event| {
            let guard = callback.lock().unwrap();
            let handle = guard.as_ref().unwrap();
            match event {
                EngineEvent::Committed { input, .. } if input.committed() == 1 => {
                    handle.set_download_window(window(2)).unwrap();
                    handle.pause().unwrap();
                }
                EngineEvent::State(EngineState::Finalizing | EngineState::Completed) => {
                    check_closed(handle)
                }
                _ => {}
            }
        }));
    let s = session(&gate, PLAYLIST, options);
    let handle = s.handle();
    *holder.lock().unwrap() = Some(handle.clone());
    gate.gates[0].close();
    let mut run = Box::pin(s.into_bytes(1 << 20, OutputFormat::FragmentedMp4));
    pending(run.as_mut()).await;
    assert_eq!(handle.state(), EngineState::Paused);
    assert_eq!(handle.set_download_window(window(4)).unwrap().revision(), 2);
    pending(run.as_mut()).await;
    gate.assert_starts(1);
    handle.resume().unwrap();
    pending(run.as_mut()).await;
    gate.assert_starts(5);
    gate.allow_all();
    run.await.unwrap();
}
