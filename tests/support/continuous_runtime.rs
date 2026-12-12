use super::sample_corpus as sample;
use hls_engine::{crypto::key::*, playlist::*, *};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

pub async fn run(provider: Arc<dyn KeyProvider>) -> serde_json::Value {
    two_segment_vod(provider.clone()).await;
    let mut results = Vec::new();
    for case in sample::cases() {
        for (name, format) in [
            ("fragmented", OutputFormat::FragmentedMp4),
            ("classic", OutputFormat::Mp4),
        ] {
            let id = InputId::new("primary").unwrap();
            let mut source = MemorySource::new();
            for (file, bytes) in case.files {
                source = source.segment(format!("https://continuous.test/{file}"), *bytes);
            }
            let holder = Arc::new(Mutex::new(None::<EngineHandle>));
            let callback = holder.clone();
            let options = EngineOptions::default().with_on_event(Arc::new(move |event| {
                if let EngineEvent::Committed { input, bytes } = event {
                    let guard = callback.lock().unwrap();
                    let handle = guard.as_ref().unwrap();
                    let metrics = handle.metrics();
                    assert_eq!(metrics.bytes_written(), bytes);
                    assert_eq!(
                        metrics.inputs()[0].committed_bytes(),
                        input.committed_bytes()
                    );
                    assert!(input.downloaded_bytes() >= input.committed_bytes());
                    handle.stop();
                }
            }));
            let session = EngineSession::new(
                EngineInputs::new(
                    EngineInput::new(id.clone(), Arc::new(source)),
                    EmbeddedAudio::Keep,
                ),
                sample::keys(provider.clone()),
                options,
            )
            .unwrap();
            let handle = session.handle();
            *holder.lock().unwrap() = Some(handle.clone());
            let text = case
                .playlist
                .lines()
                .filter(|l| {
                    !l.starts_with("#EXT-X-ENDLIST") && !l.starts_with("#EXT-X-PLAYLIST-TYPE")
                })
                .collect::<Vec<_>>()
                .join("\n");
            let snapshot = parse_playlist_snapshot(
                &TextResource {
                    location: SourceLocation::Url(
                        url::Url::parse("https://continuous.test/input.m3u8").unwrap(),
                    ),
                    content: text,
                },
                PlaylistContext::new(id.clone(), 9_007_199_254_740_993)
                    .with_revision(9_007_199_254_740_994),
            )
            .unwrap();
            handle.accept_snapshot(&id, &snapshot).unwrap();
            assert_eq!(handle.metrics().inputs()[0].downloaded_bytes(), 0);
            let (bytes, report) = session.into_bytes(8 * 1024 * 1024, format).await.unwrap();
            let metrics = handle.metrics();
            let input = &report.media().inputs()[0];
            let media: u64 = case
                .files
                .iter()
                .filter(|(file, _)| *file != "init.mp4")
                .map(|(_, data)| data.len() as u64)
                .sum();
            let init = case
                .files
                .iter()
                .find(|(file, _)| *file == "init.mp4")
                .map_or(0, |(_, data)| data.len() as u64);
            assert_eq!(input.map_bytes(), init);
            assert_eq!(input.downloaded_bytes(), media);
            assert_eq!(input.committed_bytes(), media);
            assert_eq!(metrics.bytes_written(), bytes.len() as u64);
            assert_eq!(metrics.bytes_written(), report.media().bytes_written());
            assert_eq!(metrics.downloads(), report.media().download_stats());
            assert_eq!(metrics.downloads().reserved_bytes(), 0);
            // All fixtures fit in four slots and resolve synchronously.
            assert_eq!(metrics.downloads().peak_buffered_bytes(), media);
            assert_eq!(report.media().end_reason(), EngineEndReason::Stop);
            assert_eq!(
                report.media().inputs()[0].committed(),
                snapshot.segments().len() as u64
            );
            #[cfg(not(target_arch = "wasm32"))]
            if let Ok(dir) = std::env::var("HLS_CONTINUOUS_OUTPUT") {
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    std::path::Path::new(&dir).join(format!("{}-{name}.mp4", case.name)),
                    &bytes,
                )
                .unwrap();
            }
            let mut wire = serde_json::to_value(report.media()).unwrap();
            // Allocation sizes depend on pointer width; semantic reports must not.
            wire.as_object_mut().unwrap().remove("peaks");
            let hash = format!("{:x}", Sha256::digest(sample::canonical(bytes)));
            results.push(serde_json::json!({"name":format!("{}-{name}",case.name),"hash":hash,"report":wire}));
        }
    }
    serde_json::json!(results)
}

// Force the second slot to complete first without using a timer or a runtime.
#[derive(Debug)]
struct DelayedFirst(MemorySource);
impl Source for DelayedFirst {
    fn read_text<'a>(
        &'a self,
        location: &'a SourceLocation,
    ) -> std::pin::Pin<Box<dyn Future<Output = SourceResult<TextResource>> + Send + 'a>> {
        self.0.read_text(location)
    }
    fn read_bytes<'a>(
        &'a self,
        location: &'a SourceLocation,
        range: Option<&'a ByteRange>,
    ) -> std::pin::Pin<Box<dyn Future<Output = SourceResult<Vec<u8>>> + Send + 'a>> {
        Box::pin(async move {
            if matches!(location, SourceLocation::Url(url) if url.path() == "/seg1.m4s") {
                let mut first = true;
                std::future::poll_fn(|cx| {
                    if std::mem::take(&mut first) {
                        cx.waker().wake_by_ref();
                        std::task::Poll::Pending
                    } else {
                        std::task::Poll::Ready(())
                    }
                })
                .await;
            }
            self.0.read_bytes(location, range).await
        })
    }
}

async fn two_segment_vod(provider: Arc<dyn KeyProvider>) {
    use std::task::Poll;
    let case = sample::cases()
        .into_iter()
        .find(|c| c.name == "fmp4_hevc_clear")
        .unwrap();
    let id = InputId::new("primary").unwrap();
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url("https://vod.test/index".parse().unwrap()),
            content: case.playlist.into(),
        },
        PlaylistContext::new(id.clone(), 0),
    )
    .unwrap();
    let mut source = MemorySource::new();
    for (name, data) in case.files {
        source = source.segment(format!("https://vod.test/{name}"), *data);
    }
    let first = case.files[1].1.len() as u64;
    let second = case.files[2].1.len() as u64;
    let source = Arc::new(DelayedFirst(source));
    let mut outputs = vec![];
    for concurrency in [1, 2] {
        let options = EngineOptions::default()
            .with_mode(EngineMode::Vod)
            .with_download_concurrency(concurrency)
            .with_on_event(Arc::new(move |event| {
                if let EngineEvent::Committed { input, .. } = event {
                    assert_eq!(
                        input.committed_bytes(),
                        if input.committed() == 1 {
                            first
                        } else {
                            first + second
                        }
                    );
                }
            }));
        let session = EngineSession::new(
            EngineInputs::new(
                EngineInput::new(id.clone(), source.clone()),
                EmbeddedAudio::Keep,
            ),
            sample::keys(provider.clone()),
            options,
        )
        .unwrap();
        let handle = session.handle();
        handle.accept_snapshot(&id, &snapshot).unwrap();
        let mut run = std::pin::pin!(session.into_bytes(8 << 20, OutputFormat::FragmentedMp4));
        std::future::poll_fn(|cx| {
            assert!(run.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let before = handle.metrics();
        assert_eq!(before.inputs()[0].downloaded_bytes(), 0);
        if concurrency == 1 {
            assert_eq!(before.downloads(), &EngineDownloadStats::default());
        } else {
            assert_eq!(before.downloads().ready(), 1);
            assert_eq!(before.downloads().in_flight(), 1);
            assert_eq!(before.downloads().buffered_bytes(), second);
        }
        let (out, report) = run.await.unwrap();
        let input = &report.media().inputs()[0];
        assert_eq!(input.downloaded_bytes(), first + second);
        assert_eq!(input.committed_bytes(), first + second);
        assert_eq!(
            report.media().download_stats().peak_buffered_bytes(),
            if concurrency == 1 { 0 } else { first + second }
        );
        outputs.push(sample::canonical(out));
    }
    assert_eq!(outputs[0], outputs[1]);
}
