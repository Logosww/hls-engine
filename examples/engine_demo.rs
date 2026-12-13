//! A finite selected input uses the same EngineSession as open input.
use hls_engine::{crypto::key::*, playlist::*, *};
use std::sync::Arc;
struct Clock;
impl KeyClock for Clock {
    fn now(&self) -> u64 {
        0
    }
}
struct NoKeys;
impl KeyProvider for NoKeys {
    fn resolve(&self, _: KeyRequest) -> KeyFuture<KeyResolution> {
        Box::pin(async { KeyResolution::Unavailable })
    }
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = InputId::new("primary")?;
    let base = url::Url::parse("https://example.test/list.m3u8")?;
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url(base),
            content: "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nseg0.ts\n#EXT-X-ENDLIST\n"
                .into(),
        },
        PlaylistContext::new(input.clone(), 0),
    )?;
    let source = MemorySource::new().segment(
        "https://example.test/seg0.ts",
        include_bytes!("../tests/fixtures/media/ts_avc_regular/seg0.ts"),
    );
    let keys = KeySession::new(
        "recording",
        "authorization",
        Arc::new(NoKeys),
        Arc::new(Clock),
        KeySessionOptions::default(),
    )?;
    let session = EngineSession::new(
        EngineInputs::new(
            EngineInput::new(input.clone(), Arc::new(source)),
            EmbeddedAudio::Keep,
        ),
        keys,
        EngineOptions::default().with_on_event(Arc::new(|event| {
            if let EngineEvent::Committed { input, bytes } = event {
                println!(
                    "{} committed {} input bytes, output so far {bytes}",
                    input.input_id().as_str(),
                    input.committed_bytes()
                );
            }
        })),
    )?;
    let handle = session.handle();
    handle.accept_snapshot(&input, &snapshot)?;
    handle.end_input(&input)?;
    let applied = handle.set_download_window(DownloadWindow::new(2, 32 << 20))?;
    let before = handle.metrics();
    assert_eq!(*before.download_window(), applied);
    assert_eq!(before.inputs()[0].downloaded_bytes(), 0);
    #[cfg(feature = "serde")]
    println!("{}", serde_json::to_string(&before)?);
    let (bytes, report) = session
        .into_bytes(8 * 1024 * 1024, OutputFormat::FragmentedMp4)
        .await?;
    let after = handle.metrics();
    let media = report.media();
    assert_eq!(
        after.inputs()[0].committed_bytes(),
        media.inputs()[0].committed_bytes()
    );
    assert_eq!(after.downloads(), media.download_stats());
    assert_eq!(after.bytes_written(), media.bytes_written());
    assert_eq!(media.bytes_written(), bytes.len() as u64);
    println!(
        "{} bytes, {} tracks, {} peak buffered bytes",
        bytes.len(),
        report.tracks().len(),
        media.download_stats().peak_buffered_bytes()
    );
    #[cfg(feature = "serde")]
    println!("{}", serde_json::to_string(&after)?);
    Ok(())
}
