//! Checkout-only latency and pending-poll benchmark. See docs/benchmarks.md.
#[allow(dead_code)]
#[path = "../tests/support/sample_crypto.rs"]
mod sample;
use futures_util::future::BoxFuture;
use hls_engine::{playlist::*, *};
use sha2::{Digest, Sha256};
use std::{
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Waker},
    time::{Duration, Instant},
};

struct TimedSource {
    memory: MemorySource,
    mode: String,
    control: OnceLock<EngineHandle>,
    start: OnceLock<Instant>,
    starts: Mutex<Vec<u128>>,
}
impl std::fmt::Debug for TimedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TimedSource")
    }
}
impl Source for TimedSource {
    fn read_text<'a>(&'a self, _: &'a SourceLocation) -> BoxFuture<'a, SourceResult<TextResource>> {
        unreachable!()
    }
    fn read_bytes<'a>(
        &'a self,
        location: &'a SourceLocation,
        range: Option<&'a ByteRange>,
    ) -> BoxFuture<'a, SourceResult<Vec<u8>>> {
        Box::pin(async move {
            let SourceLocation::Url(url) = location else {
                unreachable!()
            };
            if url.path() != "/init.mp4" {
                let i: usize = url
                    .path()
                    .strip_prefix("/seg")
                    .unwrap()
                    .strip_suffix(".m4s")
                    .unwrap()
                    .parse()
                    .unwrap();
                {
                    let mut starts = self.starts.lock().unwrap();
                    assert_eq!(i, starts.len() + 1);
                    starts.push(self.start.get().unwrap().elapsed().as_micros());
                }
                if self.mode == "poll" {
                    std::future::pending::<()>().await;
                }
                if self.mode == "pending" && i == 2 {
                    self.control
                        .get()
                        .unwrap()
                        .set_download_window(DownloadWindow::new(4, 64 << 20))
                        .unwrap();
                }
                tokio::time::sleep(Duration::from_millis(if i % 2 == 1 { 250 } else { 25 })).await;
            }
            self.memory.read_bytes(location, range).await
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mode = std::env::args()
        .nth(1)
        .expect("fixed2, fixed4, pending or poll");
    let n = match mode.as_str() {
        "fixed2" | "pending" => 2,
        "fixed4" | "poll" => 4,
        _ => panic!("unknown mode"),
    };
    let case = sample::cases()
        .into_iter()
        .find(|case| case.name == "fmp4_aac_clear")
        .unwrap();
    let mut memory = MemorySource::new();
    for (file, bytes) in case.files {
        memory = memory.segment(format!("https://admission.test/{file}"), *bytes);
    }
    let source = Arc::new(TimedSource {
        memory,
        mode: mode.clone(),
        control: OnceLock::new(),
        start: OnceLock::new(),
        starts: Mutex::default(),
    });
    let id = InputId::new("audio").unwrap();
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url("https://admission.test/index".parse().unwrap()),
            content: case.playlist.into(),
        },
        PlaylistContext::new(id.clone(), 0),
    )
    .unwrap();
    let session = EngineSession::new(
        EngineInputs::new(
            EngineInput::new(id.clone(), source.clone()),
            EmbeddedAudio::Keep,
        ),
        sample::keys(Arc::new(sample::Provider)),
        EngineOptions::default().with_download_concurrency(n),
    )
    .unwrap();
    let handle = source.control.get_or_init(|| session.handle());
    handle.accept_snapshot(&id, &snapshot).unwrap();
    let mut run = Box::pin(tokio::task::unconstrained(
        session.into_bytes(1 << 20, OutputFormat::FragmentedMp4),
    ));
    let start = source.start.get_or_init(Instant::now);
    if mode == "poll" {
        let mut cx = Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());
        let now = Instant::now();
        let polls = 500_000;
        for _ in 0..polls {
            assert!(run.as_mut().poll(&mut cx).is_pending());
        }
        let ns = now.elapsed().as_nanos() as f64 / polls as f64;
        assert_eq!(source.starts.lock().unwrap().len(), 4);
        println!("{}", serde_json::json!({"mode":mode,"ns_per_poll":ns}));
    } else {
        let (bytes, report) = run.await.unwrap();
        let elapsed = start.elapsed().as_micros();
        assert_eq!(report.media().inputs()[0].committed(), 4);
        assert_eq!(source.starts.lock().unwrap().len(), 4);
        println!(
            "{}",
            serde_json::json!({"mode":mode,"us":elapsed,"starts_us":*source.starts.lock().unwrap(),
            "hash":format!("{:x}",Sha256::digest(sample::canonical(bytes)))})
        );
    }
}
