//! Deterministic cases shared by native, Node and browser builds.
use hls_engine::{capabilities::*, playlist::*, *};
use std::sync::Arc;
pub const VIDEO: &[u8] = include_bytes!("../fixtures/media/ts_avc_video_only/seg0.ts");
pub const MIXED: &[u8] = include_bytes!("../fixtures/media/ts_avc_regular/seg0.ts");
pub const PACKED: &[u8] = include_bytes!("../fixtures/packed_aac/clear/seg0.bin");
pub const INIT: &[u8] = include_bytes!("../fixtures/media/fmp4_aac_audio_only/init.fmp4");
pub const AUDIO: &[u8] = include_bytes!("../fixtures/media/fmp4_aac_audio_only/seg0.m4s");
pub const ONE: &str = "#EXTINF:2,\nfirst.mp3?signature=secret\n";

pub fn snapshot(id: &str, body: &str) -> PlaylistSnapshot {
    parse_playlist_snapshot(
        &TextResource {
            location: SourceLocation::Url(
                url::Url::parse("https://private.test/list?token=secret").unwrap(),
            ),
            content: format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:9007199254740993\n{body}"
            ),
        },
        PlaylistContext::new(InputId::new(id).unwrap(), 9007199254740994),
    )
    .unwrap()
}
pub fn input(id: &str, source: Arc<dyn Source>) -> EngineInput {
    EngineInput::new(InputId::new(id).unwrap(), source)
}
pub fn media(id: &str, bytes: &[u8]) -> EngineInput {
    input(
        id,
        Arc::new(
            MemorySource::new().segment("https://private.test/first.mp3?signature=secret", bytes),
        ),
    )
}
pub fn single(bytes: &[u8]) -> ProbeRequest {
    ProbeRequest::new(
        media("video", bytes),
        snapshot("video", &format!("{ONE}#EXTINF:2,\nnever\n")),
    )
}
pub fn padded(bytes: &[u8], size: usize) -> Vec<u8> {
    let mut out = bytes.to_vec();
    out.extend_from_slice(&((size - bytes.len()) as u32).to_be_bytes());
    out.extend_from_slice(b"free");
    out.resize(size, 0);
    out
}
pub fn fragment(known: bool, limit: u64) -> ProbeRequest {
    let source = MemorySource::new()
        .segment("https://private.test/map", padded(INIT, 4096))
        .segment("https://private.test/segment", padded(AUDIO, 61440));
    let body = if known {
        "#EXT-X-MAP:URI=\"map\",BYTERANGE=\"4096@0\"\n#EXTINF:2,\n#EXT-X-BYTERANGE:61440@0\nsegment\n"
    } else {
        "#EXT-X-MAP:URI=\"map\"\n#EXTINF:2,\nsegment\n"
    };
    ProbeRequest::new(input("audio", Arc::new(source)), snapshot("audio", body)).with_limits(
        ProbeLimits {
            max_total_bytes: limit,
            ..Default::default()
        },
    )
}
pub fn unsupported() -> Vec<u8> {
    let mut bytes = VIDEO[..3 * 188].to_vec();
    assert_eq!(bytes[2 * 188 + 17], 0x1b);
    bytes[2 * 188 + 17] = 0x02; // MPEG-2 video in the PMT
    bytes
}
pub async fn cases() -> (Vec<ProbeReport>, ProbeError) {
    let mut reports = vec![];
    for (bytes, codec) in [
        (MIXED, InputCodec::Avc),
        (
            include_bytes!("../fixtures/media/ts_hevc_regular/seg0.ts").as_slice(),
            InputCodec::Hevc,
        ),
    ] {
        let report = probe(single(bytes)).await.unwrap();
        assert_eq!(report.status, ProbeStatus::Complete);
        assert_eq!(report.usage.resource_reads, 1);
        assert_eq!(report.usage.media_bytes, bytes.len() as u64);
        let r = &report.inputs[0];
        assert_eq!(r.container, Some(InputContainer::TransportStream));
        assert_eq!(r.tracks.len(), 2);
        assert_eq!(r.tracks[0].codec, Some(codec));
        assert_eq!(
            (r.tracks[0].width, r.tracks[0].height),
            (Some(320), Some(180))
        );
        assert!(r.tracks[0].profile.is_some() && r.tracks[0].level.is_some());
        assert_eq!(r.tracks[1].codec, Some(InputCodec::AacLc));
        assert_eq!(r.tracks[1].sample_rate, Some(48000));
        reports.push(report);
    }
    for (known, limit, reads) in [(true, 65536, 2), (true, 65535, 1), (false, 65535, 2)] {
        let report = probe(fragment(known, limit)).await.unwrap();
        assert_eq!(report.usage.resource_reads, reads);
        assert_eq!(report.usage.map_bytes, 4096);
        let complete = limit == 65536;
        assert_eq!(report.usage.media_bytes, if complete { 61440 } else { 0 });
        let r = &report.inputs[0];
        assert_eq!(
            r.stop_reason,
            if complete {
                ProbeStopReason::EvidenceReady
            } else {
                ProbeStopReason::ByteLimit
            }
        );
        assert_eq!(r.container, Some(InputContainer::FragmentedMp4));
        assert!(r.tracks[0].configuration_from_map && r.tracks[0].configuration_complete);
        assert_eq!(r.tracks[0].sample_observed, complete);
        assert_eq!(r.tracks[0].channel_count, Some(1));
        reports.push(report);
    }
    for reads in [1, 2] {
        let report = probe(
            single(MIXED)
                .with_audio(media("alt", PACKED), snapshot("alt", ONE))
                .with_embedded_audio(EmbeddedAudio::Exclude)
                .with_limits(ProbeLimits {
                    max_resource_reads: reads,
                    ..Default::default()
                }),
        )
        .await
        .unwrap();
        assert_eq!(report.usage.resource_reads, reads);
        assert_eq!(report.inputs[0].status, ProbeStatus::Complete);
        assert!(!report.inputs[0].tracks[1].selected);
        let alt = &report.inputs[1];
        assert_eq!(alt.role, ProbeRole::Audio);
        if reads == 1 {
            assert_eq!(report.status, ProbeStatus::Partial);
            assert_eq!(alt.stop_reason, ProbeStopReason::ReadLimit);
            assert_eq!(alt.usage, ProbeUsage::default());
            assert!(alt.tracks.is_empty() && alt.container.is_none());
        } else {
            assert_eq!(report.status, ProbeStatus::Complete);
            assert_eq!(alt.container, Some(InputContainer::PackedAac));
            assert_eq!(alt.tracks.len(), 1);
            assert_eq!(
                (alt.tracks[0].sample_rate, alt.tracks[0].channel_count),
                (Some(44100), Some(2))
            );
        }
        reports.push(report);
    }
    let report = probe(single(&unsupported())).await.unwrap();
    assert_eq!(report.status, ProbeStatus::Unsupported);
    assert_eq!(report.usage.resource_reads, 1);
    reports.push(report);
    let error = probe(ProbeRequest::new(
        input("video", Arc::new(MemorySource::new())),
        snapshot("video", ONE),
    ))
    .await
    .unwrap_err();
    assert_eq!(
        error.resource,
        Some(crypto::resource::ResourceErrorKind::Read)
    );
    (reports, error)
}
