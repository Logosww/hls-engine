#[path = "support/probe.rs"]
mod shared;
use hls_engine::{
    capabilities::*,
    crypto::{key::*, resource::*},
    playlist::*,
    *,
};
use shared::*;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
#[allow(dead_code)]
#[path = "support/sample_crypto.rs"]
mod sample;

#[tokio::test]
async fn early_stop_exact_budget_map_only_selection_and_redaction() {
    let (reports, error) = cases().await;
    assert!(!format!("{error:?} {error} {reports:?}").contains("secret"));
    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(&(&reports, &error)).unwrap();
        for s in [
            "secret",
            "signature",
            "private.test",
            "first.mp3",
            "MemorySource",
        ] {
            assert!(!json.contains(s));
        }
        assert!(json.contains("\"sequence\":\"9007199254740993\""));
        assert!(json.contains("\"media_bytes\":\"61440\""));
        assert!(json.contains("\"container\":\"ts\""));
    }
}

#[derive(Clone, Debug, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<String>>>,
    caps: Arc<Mutex<Vec<u64>>>,
    stopped: Arc<AtomicUsize>,
}
impl Recorder {
    fn read_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
    fn request(&self, body: &str) -> ProbeRequest {
        ProbeRequest::new(
            input("main", Arc::new(self.clone())),
            snapshot("main", body),
        )
    }
}
impl Source for Recorder {
    fn create_session_with_options(
        &self,
        options: &SourceSessionOptions,
    ) -> Option<Arc<dyn Source>> {
        assert!(options.demand_driven());
        self.caps
            .lock()
            .unwrap()
            .push(options.max_resource_bytes().unwrap());
        Some(Arc::new(self.clone()))
    }
    fn stop_session(&self) {
        self.stopped.fetch_add(1, Ordering::SeqCst);
    }
    fn read_text<'a>(
        &'a self,
        _: &'a SourceLocation,
    ) -> Pin<Box<dyn Future<Output = SourceResult<TextResource>> + Send + 'a>> {
        panic!("unexpected refresh")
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
            self.calls.lock().unwrap().push(url.path().to_owned());
            match url.path() {
                "/pending" => std::future::pending().await,
                "/broken" => Ok(vec![0; 188]),
                "/short" => {
                    assert_eq!(range.unwrap().length, 188);
                    Ok(vec![0; 187])
                }
                "/hard" => Err(Error::resource_limit_exceeded(8)),
                "/map" => Ok(INIT.to_vec()),
                "/audio" => Ok(AUDIO.to_vec()),
                "/packed" => Ok(PACKED.to_vec()),
                "/encrypted" => Ok(include_bytes!("fixtures/packed_aac/aes128/seg0.bin").to_vec()),
                "/headers" => Ok(VIDEO[..188 * 3].to_vec()),
                "/config" => {
                    let mut data = VIDEO[..188 * 4].to_vec();
                    // Keep the SPS and remove the PPS from this configuration-only PES.
                    let pps = data
                        .windows(5)
                        .position(|w| w == [0, 0, 0, 1, 0x68])
                        .unwrap();
                    data[pps..].fill(0);
                    Ok(data)
                }
                "/other" => Ok(include_bytes!("fixtures/media/ts_hevc_regular/seg0.ts").to_vec()),
                "/video" => {
                    assert!(range.is_none());
                    Ok(VIDEO.to_vec())
                }
                _ => panic!("unexpected read"),
            }
        })
    }
}
#[derive(Debug)]
struct Token(tokio::sync::watch::Sender<bool>);
impl Token {
    fn new() -> Arc<Self> {
        Arc::new(Self(tokio::sync::watch::channel(false).0))
    }
    fn cancel(&self) {
        self.0.send_replace(true);
    }
}
impl CancelToken for Token {
    fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }
    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = self.0.subscribe().wait_for(|v| *v).await;
        })
    }
}
#[derive(Default)]
struct PendingKeys {
    calls: AtomicUsize,
    aborted: AtomicUsize,
}
impl KeyProvider for PendingKeys {
    fn resolve(&self, _: KeyRequest) -> KeyFuture<KeyResolution> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
    fn abort(&self, _: &KeyRequest) {
        self.aborted.fetch_add(1, Ordering::SeqCst);
    }
}
const ENCRYPTED: &str =
    "#EXT-X-KEY:METHOD=AES-128,URI=\"private-key\",IV=0x01\n#EXTINF:1,\nencrypted\n";
const GOOD: &str = "#EXTINF:1,\nvideo\n";
#[tokio::test]
async fn validation_and_cancellation_before_io() {
    let s = Recorder::default();
    let keys = Arc::new(PendingKeys::default());
    let id = InputId::new("main").unwrap();
    let _ = query_capability(&CapabilityQuery::new(
        id,
        InputCapability::new(
            InputContainer::TransportStream,
            InputEncryption::Clear,
            vec![InputCodec::Avc],
        ),
        OutputTarget::FragmentedWriter,
        EmbeddedAudio::Keep,
    ));
    for req in [
        s.request(ENCRYPTED)
            .with_audio(input("main", Arc::new(s.clone())), snapshot("main", GOOD)),
        s.request(ENCRYPTED)
            .with_audio(input("other", Arc::new(s.clone())), snapshot("wrong", GOOD)),
        s.request(ENCRYPTED).with_limits(ProbeLimits {
            max_total_bytes: 0,
            ..Default::default()
        }),
        s.request(ENCRYPTED)
            .with_audio(media("alt", PACKED), snapshot("alt", ONE))
            .with_limits(ProbeLimits {
                max_descriptors_per_input: u32::MAX,
                ..Default::default()
            }),
        s.request(ENCRYPTED)
            .with_resource_options(ResourceOptions::default().with_sample_limit(0)),
    ] {
        assert_eq!(
            probe(req.with_key_session(sample::keys(keys.clone())))
                .await
                .unwrap_err()
                .kind(),
            EngineErrorKind::InvalidOptions
        );
    }
    let token = Token::new();
    token.cancel();
    let err = probe(
        s.request(ENCRYPTED)
            .with_cancel_token(token)
            .with_key_session(sample::keys(keys.clone())),
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), EngineErrorKind::Cancelled);
    assert_eq!(s.read_count(), 0);
    assert!(s.caps.lock().unwrap().is_empty());
    assert_eq!(keys.calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn bounded_gaps_empty_live_event_and_round_robin() {
    let s = Recorder::default();
    let empty = probe(s.request("")).await.unwrap();
    assert_eq!(
        empty.inputs[0].stop_reason,
        ProbeStopReason::SnapshotExhausted
    );
    let gaps = "#EXTINF:1,\n#EXT-X-GAP\nmissing\n".repeat(50);
    let r = probe(s.request(&format!("#EXT-X-PLAYLIST-TYPE:EVENT\n{gaps}{GOOD}")))
        .await
        .unwrap();
    assert_eq!(r.inputs[0].stop_reason, ProbeStopReason::DescriptorLimit);
    assert_eq!(r.usage.descriptors_examined, 32);
    assert_eq!(r.usage.segments_attempted, 0);
    assert_eq!(s.read_count(), 0);
    let r = probe(
        s.request(&format!("#EXTINF:1,\nheaders\n{GOOD}"))
            .with_audio(
                input("alt", Arc::new(s.clone())),
                snapshot("alt", "#EXTINF:1,\npacked\n"),
            ),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ProbeStatus::Complete);
    assert_eq!(r.usage.resource_reads, 3);
    assert_eq!(
        s.calls.lock().unwrap().as_slice(),
        ["/headers", "/packed", "/video"]
    );
}
#[tokio::test]
async fn incomplete_configuration_epoch_conflict_and_cache() {
    for (body, limit, reason, reads) in [
        ("#EXTINF:1,\nvideo\n", 1, ProbeStopReason::SegmentLimit, 1),
        ("#EXTINF:1,\nvideo\n", 2, ProbeStopReason::EvidenceReady, 2),
        (
            "#EXT-X-DISCONTINUITY\n#EXTINF:1,\nvideo\n",
            2,
            ProbeStopReason::EpochBoundary,
            1,
        ),
        (
            "#EXTINF:1,\nother\n",
            2,
            ProbeStopReason::ConfigurationChanged,
            2,
        ),
    ] {
        let s = Recorder::default();
        let r = probe(
            s.request(&format!("#EXTINF:1,\nconfig\n{body}"))
                .with_limits(ProbeLimits {
                    max_segments_per_input: limit,
                    ..Default::default()
                }),
        )
        .await
        .unwrap();
        assert_eq!(r.inputs[0].stop_reason, reason);
        assert_eq!(s.read_count(), reads);
        assert_eq!(r.inputs[0].tracks[0].codec, Some(InputCodec::Avc));
        assert_eq!(
            r.inputs[0].tracks[0].configuration_complete,
            reason == ProbeStopReason::EvidenceReady
        );
        assert_eq!(
            r.inputs[0].tracks[0].sample_observed,
            reason == ProbeStopReason::EvidenceReady
        );
    }
    let s = Recorder::default();
    let r = probe(
        s.request("#EXT-X-MAP:URI=\"map\"\n#EXTINF:2,\naudio\n#EXTINF:2,\naudio\n")
            .with_embedded_audio(EmbeddedAudio::Exclude),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ProbeStatus::Partial);
    assert_eq!(r.usage.map_bytes, INIT.len() as u64);
    assert_eq!(r.usage.media_bytes, 2 * AUDIO.len() as u64);
    assert_eq!(
        s.calls.lock().unwrap().as_slice(),
        ["/map", "/audio", "/audio"]
    );
}
#[tokio::test]
async fn remaining_budget_and_hard_failures() {
    let s = Recorder::default();
    let r = probe(
        s.request("#EXTINF:1,\n#EXT-X-BYTERANGE:100000@0\nnever\n")
            .with_audio(
                input("alt", Arc::new(s.clone())),
                snapshot("alt", "#EXTINF:1,\npacked\n"),
            )
            .with_limits(ProbeLimits {
                max_total_bytes: PACKED.len() as u64,
                ..Default::default()
            }),
    )
    .await
    .unwrap();
    assert_eq!(r.inputs[0].stop_reason, ProbeStopReason::ByteLimit);
    assert_eq!(r.inputs[1].status, ProbeStatus::Complete);
    assert_eq!(s.read_count(), 1);
    assert_eq!(*s.caps.lock().unwrap(), [PACKED.len() as u64]);
    for (body, kind) in [
        (
            "#EXTINF:1,\n#EXT-X-BYTERANGE:188@0\nshort\n",
            ResourceErrorKind::InvalidRange,
        ),
        ("#EXTINF:1,\nbroken\n", ResourceErrorKind::MediaValidation),
        ("#EXTINF:1,\nhard\n", ResourceErrorKind::ResourceTooLarge),
        (GOOD, ResourceErrorKind::ResourceTooLarge),
    ] {
        let s = Recorder::default();
        let e = probe(
            s.request(&format!("{body}{GOOD}"))
                .with_limits(ProbeLimits {
                    max_total_bytes: 512,
                    ..Default::default()
                }),
        )
        .await
        .unwrap_err();
        assert_eq!(e.resource, Some(kind));
        assert_eq!(s.read_count(), 1);
    }
    let s = Recorder::default();
    let e = probe(s.request(GOOD).with_limits(ProbeLimits {
        max_samples: 1,
        ..Default::default()
    }))
    .await
    .unwrap_err();
    assert_eq!(e.kind, EngineErrorKind::BudgetExceeded);
    assert_eq!(s.read_count(), 1);
}
#[tokio::test]
async fn cancellation_and_drop_isolate_source_and_provider() {
    for waiting_key in [false, true] {
        for cancel in [false, true] {
            let token = Token::new();
            let s = Recorder::default();
            let keys = Arc::new(PendingKeys::default());
            let body = if waiting_key {
                ENCRYPTED
            } else {
                "#EXTINF:1,\npending\n"
            };
            let mut f = Box::pin(probe(
                s.request(&format!("{body}{GOOD}"))
                    .with_cancel_token(token.clone())
                    .with_key_session(sample::keys(keys.clone())),
            ));
            assert!(futures_util::poll!(&mut f).is_pending());
            assert_eq!(s.read_count(), 1);
            assert_eq!(keys.calls.load(Ordering::SeqCst), usize::from(waiting_key));
            let other = probe(s.request(GOOD).with_key_session(sample::keys(keys.clone())))
                .await
                .unwrap();
            assert_eq!(other.status, ProbeStatus::Complete);
            if cancel {
                token.cancel();
                let error = f.await.unwrap_err();
                assert_eq!(error.kind, EngineErrorKind::Cancelled);
                assert_eq!(error.stage, ProbeStage::Media);
                assert_eq!(error.slot.unwrap().sequence(), 9007199254740993);
            } else {
                drop(f);
            }
            assert_eq!(s.read_count(), 2);
            assert_eq!(s.stopped.load(Ordering::SeqCst), 2);
            assert_eq!(
                keys.aborted.load(Ordering::SeqCst),
                usize::from(waiting_key)
            );
        }
    }
}

#[derive(Default)]
struct Provider(Mutex<Vec<KeyResourceKind>>);
impl KeyProvider for Provider {
    fn resolve(&self, r: KeyRequest) -> KeyFuture<KeyResolution> {
        self.0.lock().unwrap().push(r.resource().kind());
        #[cfg(feature = "experimental-gcm")]
        if r.reference().method() == &EncryptionMethod::Aes256Gcm {
            return Box::pin(async {
                KeyResolution::Available(AvailableKey::aes256_gcm(
                    SecretKey::aes256((0..32).collect()).unwrap(),
                ))
            });
        }
        sample::Provider.resolve(r)
    }
}
struct Reject;
impl KeyProvider for Reject {
    fn resolve(&self, _: KeyRequest) -> KeyFuture<KeyResolution> {
        Box::pin(async {
            KeyResolution::Failure(ProviderFailure::new(
                ProviderFailureKind::Authorization,
                Arc::new(std::io::Error::other("sensitive denial")),
            ))
        })
    }
}

#[tokio::test]
async fn authorization_raw_bytes_and_sample_protection() {
    let s = Recorder::default();
    let p = Arc::new(Provider::default());
    let r = probe(s.request(ENCRYPTED)).await.unwrap();
    assert_eq!(r.inputs[0].stop_reason, ProbeStopReason::KeyRequired);
    assert_eq!(s.read_count(), 0);
    let r = probe(
        s.request(ENCRYPTED)
            .with_key_session(sample::keys(p.clone())),
    )
    .await
    .unwrap();
    assert_eq!(r.status, ProbeStatus::Complete);
    assert_eq!(
        r.usage.media_bytes,
        include_bytes!("fixtures/packed_aac/aes128/seg0.bin").len() as u64
    );
    assert_ne!(r.usage.media_bytes, PACKED.len() as u64);
    assert_eq!(s.read_count(), 1);
    assert_eq!(p.0.lock().unwrap().len(), 1);
    let err = probe(
        s.request(ENCRYPTED)
            .with_key_session(sample::keys(Arc::new(Reject))),
    )
    .await
    .unwrap_err();
    assert_eq!(err.provider, Some(ProviderFailureKind::Authorization));
    assert!(!format!("{err:?} {err}").contains("sensitive"));
    assert_eq!(s.read_count(), 2);
    for (name, scheme, reads) in [
        ("ts_avc_sample", None, 1),
        ("ts_aac_sample", None, 1),
        ("fmp4_avc_cenc", Some(InputProtectionScheme::Cenc), 2),
        ("fmp4_hevc_cbcs", Some(InputProtectionScheme::Cbcs), 2),
        ("fmp4_aac_cbcs", Some(InputProtectionScheme::Cbcs), 2),
    ] {
        let (input, snap) = sample::input(name, "primary");
        let p = Arc::new(Provider::default());
        let r = probe(ProbeRequest::new(input, snap).with_key_session(sample::keys(p.clone())))
            .await
            .unwrap();
        assert_eq!(r.status, ProbeStatus::Complete);
        assert_eq!(r.inputs[0].positions[0].protection, scheme);
        assert_eq!(r.usage.resource_reads, reads);
        assert_eq!(p.0.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn frozen_aes_map_and_range_policy() {
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    let mut buf = vec![0; INIT.len() + 16];
    buf[..INIT.len()].copy_from_slice(INIT);
    let cipher =
        cbc::Encryptor::<aes::Aes128>::new_from_slices(&sample::KEY, &sequence_iv(1)).unwrap();
    let encrypted = cipher
        .encrypt_padded_mut::<Pkcs7>(&mut buf, INIT.len())
        .unwrap();
    let source = Arc::new(
        MemorySource::new()
            .segment("https://private.test/map", encrypted.to_vec())
            .segment("https://private.test/audio", AUDIO),
    );
    let body = format!(
        "#EXT-X-KEY:METHOD=AES-128,URI=\"key\",IV=0x01\n#EXT-X-MAP:URI=\"map\",BYTERANGE=\"{}@0\"\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:2,\naudio\n",
        encrypted.len()
    );
    let p = Arc::new(Provider::default());
    let request = || {
        ProbeRequest::new(input("a", source.clone()), snapshot("a", &body))
            .with_key_session(sample::keys(p.clone()))
    };
    assert_eq!(
        probe(request()).await.unwrap_err().resource,
        Some(ResourceErrorKind::UnconfirmedRange)
    );
    assert!(p.0.lock().unwrap().is_empty());
    let r = probe(request().with_resource_options(
        ResourceOptions::default().with_encrypted_ranges(EncryptedRangePolicy::CompleteResources),
    ))
    .await
    .unwrap();
    assert_eq!(r.status, ProbeStatus::Complete);
    assert_eq!(r.usage.resource_reads, 2);
    assert_eq!(r.usage.map_bytes, encrypted.len() as u64);
    assert_eq!(*p.0.lock().unwrap(), [KeyResourceKind::Map]);
    let pos = &r.inputs[0].positions[0];
    assert_eq!(pos.media_encryption, InputEncryption::Clear);
    assert_eq!(pos.map_encryption, Some(InputEncryption::Aes128));
}

#[tokio::test]
async fn gcm_opt_in_and_authentication() {
    let p = Arc::new(Provider::default());
    let request = |bytes: &[u8], enabled| {
        ProbeRequest::new(
            media("main", bytes),
            snapshot(
                "main",
                &format!("#EXT-X-KEY:METHOD=AES-256-GCM,URI=\"key\"\n{ONE}"),
            ),
        )
        .with_key_session(sample::keys(p.clone()))
        .with_resource_options(ResourceOptions::default().with_experimental_gcm(enabled))
    };
    let data = include_bytes!("fixtures/gcm/resource-0.gcm");
    for enabled in [false, true] {
        let report = probe(request(data, enabled)).await.unwrap();
        if enabled && cfg!(feature = "experimental-gcm") {
            assert_eq!(report.status, ProbeStatus::Complete);
            assert_eq!(report.usage.media_bytes, data.len() as u64);
            assert_eq!(report.usage.resource_reads, 1);
            let mut damaged = data.to_vec();
            *damaged.last_mut().unwrap() ^= 1;
            assert_eq!(
                probe(request(&damaged, true)).await.unwrap_err().kind,
                EngineErrorKind::AuthenticationFailed
            );
            assert_eq!(p.0.lock().unwrap().len(), 2);
        } else {
            assert_eq!(report.status, ProbeStatus::Unsupported);
            assert_eq!(report.usage.resource_reads, 0);
            assert!(p.0.lock().unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn probe_success_and_failure_do_not_touch_download_metrics_or_events() {
    async fn download(inspect: bool) -> (Vec<u8>, u64, u64, usize) {
        let s = Recorder::default();
        let primary = input("main", Arc::new(s.clone()));
        let snap = snapshot("main", &format!("{GOOD}#EXT-X-ENDLIST\n"));
        let events = Arc::new(AtomicUsize::new(0));
        let counter = events.clone();
        let session = EngineSession::new(
            EngineInputs::new(primary.clone(), EmbeddedAudio::Keep),
            sample::keys(Arc::new(sample::Provider)),
            EngineOptions::default().with_on_event(Arc::new(move |_| {
                counter.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .unwrap();
        let handle = session.handle();
        if inspect {
            let before = events.load(Ordering::SeqCst);
            assert_eq!(
                probe(ProbeRequest::new(primary.clone(), snap.clone()))
                    .await
                    .unwrap()
                    .status,
                ProbeStatus::Complete
            );
            assert!(
                probe(ProbeRequest::new(
                    primary,
                    snapshot("main", "#EXTINF:2,\nbroken\n")
                ))
                .await
                .is_err()
            );
            assert_eq!(events.load(Ordering::SeqCst), before);
            assert_eq!(s.read_count(), 2);
        }
        let m = handle.metrics();
        assert_eq!(m.inputs()[0].downloaded_bytes(), 0);
        assert_eq!(m.inputs()[0].committed_bytes(), 0);
        assert_eq!(m.bytes_written(), 0);
        assert_eq!(*m.downloads(), EngineDownloadStats::default());
        handle
            .accept_snapshot(snap.context().input_id(), &snap)
            .unwrap();
        let (bytes, report) = session
            .into_bytes(1024 * 1024, OutputFormat::FragmentedMp4)
            .await
            .unwrap();
        let i = &report.media().inputs()[0];
        assert_eq!(i.downloaded_bytes(), VIDEO.len() as u64);
        assert_eq!(i.committed_bytes(), VIDEO.len() as u64);
        assert_eq!(s.read_count(), if inspect { 3 } else { 1 });
        (
            sample::canonical(bytes),
            i.downloaded_bytes(),
            i.committed_bytes(),
            events.load(Ordering::SeqCst),
        )
    }
    let baseline = download(false).await;
    let inspected = download(true).await;
    assert!(baseline == inspected);
}

#[tokio::test]
async fn in_band_change_and_missing_evidence_do_not_claim_unsupported() {
    let mut bytes = VIDEO[..188 * 4].to_vec();
    let mut changed = VIDEO[188 * 3..188 * 4].to_vec();
    let sps = changed
        .windows(5)
        .position(|w| w == [0, 0, 0, 1, 0x67])
        .unwrap();
    changed[sps + 7] ^= 1;
    bytes.extend(changed);
    let report = probe(single(&bytes)).await.unwrap();
    assert_eq!(report.status, ProbeStatus::Partial);
    assert_eq!(
        report.inputs[0].stop_reason,
        ProbeStopReason::ConfigurationChanged
    );
    assert_eq!(report.usage.resource_reads, 1);

    let report = probe(
        ProbeRequest::new(media("main", &VIDEO[..2 * 188]), snapshot("main", ONE))
            .with_audio(media("alt", &unsupported()), snapshot("alt", ONE)),
    )
    .await
    .unwrap();
    assert_eq!(report.status, ProbeStatus::Unsupported);
    assert_eq!(report.inputs[0].status, ProbeStatus::Partial);
    assert!(report.inputs[0].tracks.is_empty());
    assert_eq!(report.inputs[1].status, ProbeStatus::Unsupported);
    assert_eq!(report.usage.resource_reads, 2);
}

#[tokio::test]
async fn primary_audio_and_unauthorized_protected_media() {
    let report = probe(single(PACKED)).await.unwrap();
    assert_eq!(report.status, ProbeStatus::Complete);
    assert_eq!(report.inputs[0].tracks.len(), 1);
    assert_eq!(report.inputs[0].tracks[0].kind, TrackType::Audio);
    assert_eq!(report.usage.resource_reads, 1);
    let (input, snap) = sample::input("fmp4_avc_cenc", "primary");
    let r = probe(ProbeRequest::new(input, snap)).await.unwrap();
    assert_eq!(r.inputs[0].stop_reason, ProbeStopReason::KeyRequired);
    assert!(r.inputs[0].positions[0].map_validated);
    assert!(!r.inputs[0].tracks[0].sample_observed);
    assert_eq!(r.usage.resource_reads, 1);
    assert_eq!(r.usage.media_bytes, 0);
}
