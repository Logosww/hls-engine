//! Offline bridge examples with no writer, output session or key provider.
use hls_engine::{playlist::*, *};
use std::{future::Future, pin::Pin, sync::Arc};

#[derive(Debug)]
struct AlreadyCancelled;
impl CancelToken for AlreadyCancelled {
    fn is_cancelled(&self) -> bool {
        true
    }
    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(std::future::ready(()))
    }
}

fn selected(name: &str, text: &str, source: MemorySource) -> (EngineInput, PlaylistSnapshot) {
    let id = InputId::new(name).unwrap();
    let snapshot = parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url(url::Url::parse("https://example.test/list").unwrap()),
            content: format!("#EXTM3U\n#EXT-X-TARGETDURATION:3\n{text}"),
        },
        PlaylistContext::new(id.clone(), 0),
    )
    .unwrap();
    (EngineInput::new(id, Arc::new(source)), snapshot)
}

fn primary() -> ProbeRequest {
    let (input, snapshot) = selected(
        "primary",
        "#EXTINF:2,\nvideo\n",
        MemorySource::new().segment(
            "https://example.test/video",
            include_bytes!("../tests/fixtures/media/ts_avc_video_only/seg0.ts"),
        ),
    );
    ProbeRequest::new(input, snapshot)
}

fn show(result: ProbeResult<ProbeReport>) {
    #[cfg(feature = "serde")]
    println!(
        "{}",
        match result {
            Ok(report) => serde_json::json!({"report":report}),
            Err(error) => serde_json::json!({"error":error}),
        }
    );
    #[cfg(not(feature = "serde"))]
    println!("{result:?}");
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let report = probe(primary()).await.unwrap();
    assert_eq!(report.status, ProbeStatus::Complete);
    show(Ok(report));

    let (audio, snapshot) = selected(
        "audio-1",
        "#EXT-X-MAP:URI=\"init\"\n#EXTINF:2,\naudio\n",
        MemorySource::new()
            .segment(
                "https://example.test/init",
                include_bytes!("../tests/fixtures/media/fmp4_aac_audio_only/init.fmp4"),
            )
            .segment(
                "https://example.test/audio",
                include_bytes!("../tests/fixtures/media/fmp4_aac_audio_only/seg0.m4s"),
            ),
    );
    let request = primary()
        .with_embedded_audio(EmbeddedAudio::Exclude)
        .with_audio(audio, snapshot)
        .with_limits(ProbeLimits {
            max_resource_reads: 1,
            ..Default::default()
        });
    let report = probe(request).await.unwrap();
    assert_eq!(report.inputs[1].stop_reason, ProbeStopReason::ReadLimit);
    show(Ok(report));

    let (input, snapshot) = selected(
        "primary",
        "#EXT-X-I-FRAMES-ONLY\n#EXTINF:2,\nvideo\n",
        MemorySource::new(),
    );
    let report = probe(ProbeRequest::new(input, snapshot)).await.unwrap();
    assert_eq!(report.status, ProbeStatus::Unsupported);
    show(Ok(report));

    let (input, snapshot) = selected("primary", "#EXTINF:2,\nmissing\n", MemorySource::new());
    let error = probe(ProbeRequest::new(input, snapshot)).await.unwrap_err();
    assert_eq!(error.kind(), EngineErrorKind::Resource);
    show(Err(error));

    let error = probe(primary().with_cancel_token(Arc::new(AlreadyCancelled)))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), EngineErrorKind::Cancelled);
    show(Err(error));
}
