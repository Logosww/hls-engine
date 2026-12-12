//! Native observability benchmark. See docs/benchmarks.md for the 1.4 control.
#[path = "../tests/support/allocation.rs"]
mod allocation;
#[allow(dead_code)]
#[path = "../tests/support/sample_crypto.rs"]
mod sample;
use hls_engine::{playlist::*, *};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::io::AsyncWrite;

struct Sink {
    slow: bool,
    delay: Option<Pin<Box<tokio::time::Sleep>>>,
}
impl AsyncWrite for Sink {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if self.slow {
            let delay = self
                .delay
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(1))));
            std::task::ready!(delay.as_mut().poll(cx));
            self.delay = None;
        }
        Poll::Ready(Ok(buf.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mode = std::env::args().nth(1).expect("idle, poll or slow");
    assert!(matches!(mode.as_str(), "idle" | "poll" | "slow"));
    let slow = mode == "slow";
    let count = if slow { 128 } else { 2048 };
    let id = InputId::new("primary").unwrap();
    let segment = include_bytes!("../tests/fixtures/sample_crypto/fmp4_aac_clear/seg1.m4s");
    let source = MemorySource::new()
        .segment(
            "https://bench.test/init",
            include_bytes!("../tests/fixtures/sample_crypto/fmp4_aac_clear/init.mp4"),
        )
        .segment("https://bench.test/media", segment);
    let mut text = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:3\n#EXT-X-MAP:URI=\"init\"\n");
    for i in 0..count {
        if i > 0 {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        text.push_str("#EXTINF:2.005333333,\nmedia\n");
    }
    text.push_str("#EXT-X-ENDLIST\n");
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url("https://bench.test/index".parse().unwrap()),
            content: text,
        },
        PlaylistContext::new(id.clone(), 0),
    )
    .unwrap();
    let events = Arc::new(AtomicUsize::new(0));
    let counter = events.clone();
    let options = EngineOptions::default()
        .with_limits(
            EngineLimits::default()
                .with_queue(count, 8 << 20)
                .with_history(4),
        )
        .with_on_event(Arc::new(move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
    let session = EngineSession::new(
        EngineInputs::new(
            EngineInput::new(id.clone(), Arc::new(source)),
            EmbeddedAudio::Keep,
        ),
        sample::keys(Arc::new(sample::Provider)),
        options,
    )
    .unwrap();
    let handle = session.handle();
    handle.accept_snapshot(&id, &snapshot).unwrap();
    drop(snapshot);
    let (stop, rx) = std::sync::mpsc::channel();
    let sampler = (mode != "idle").then(|| {
        std::thread::spawn(move || {
            let mut polls = 0;
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                rx.recv_timeout(Duration::from_millis(1))
            {
                std::hint::black_box(handle.metrics());
                polls += 1;
            }
            polls
        })
    });
    let (base, _) = allocation::reset();
    let start = Instant::now();
    let report = session
        .write_to(&mut Sink { slow, delay: None })
        .await
        .unwrap();
    let seconds = start.elapsed().as_secs_f64();
    let (_, peak, _) = allocation::snapshot();
    let polls = sampler.map_or(0, |thread| {
        stop.send(()).unwrap();
        thread.join().unwrap()
    });
    assert_eq!(report.media().inputs()[0].committed(), count as u64);
    println!(
        "{}",
        serde_json::json!({"mode": mode, "segments": count,
        "mib_per_second": (segment.len()*count) as f64 / 1048576.0 / seconds,
        "peak_live_bytes": peak, "initial_live_bytes": base, "polls": polls,
        "events": events.load(Ordering::Relaxed), "output":report.media().bytes_written()})
    );
}
