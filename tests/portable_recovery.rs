#![cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
#[path = "../examples/portable_demo.rs"]
mod demo;
use demo::*;
use hls_engine::{capabilities::*, *};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};

async fn baseline(f: &Fixture) -> (Vec<u8>, EngineReport) {
    f.session(None, options(), "v1", true)
        .unwrap()
        .into_bytes(4 << 20, OutputFormat::FragmentedMp4)
        .await
        .unwrap()
}
fn tracks(r: &EngineReport) -> Vec<(u32, u32, u64, u64)> {
    r.tracks()
        .iter()
        .map(|t| (t.id().get(), t.timescale(), t.duration(), t.sample_count()))
        .collect()
}
async fn interrupted(f: &Fixture, point: &'static str, revision: u64) -> MemoryStore {
    let mut store = MemoryStore {
        fault: Some((point, revision)),
        ..Default::default()
    };
    let error = store.run(f).await.unwrap_err();
    assert!(error.store_error().is_some(), "{error:?}");
    assert!(store.fault.is_none());
    store
}
fn assert_bytes(store: &MemoryStore, expected: &[u8]) {
    assert!(store.sealed && store.checkpoint().is_completed());
    assert_eq!(store.data.as_deref().unwrap().len(), expected.len());
    assert!(store.data.as_deref().unwrap() == expected);
    let mut seq = 1;
    let mut init = 0;
    let mut data = expected;
    while !data.is_empty() {
        let n = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
        assert!(n >= 8);
        match &data[4..8] {
            b"moov" => init += 1,
            b"moof" => {
                assert_eq!(&data[12..16], b"mfhd");
                assert_eq!(u32::from_be_bytes(data[20..24].try_into().unwrap()), seq);
                seq += 1;
            }
            _ => {}
        }
        data = &data[n..];
    }
    assert_eq!(init, 1);
    assert_eq!(seq, store.checkpoint().next_sequence());
}
#[tokio::test]
async fn r01_r11_matrix_matches_uninterrupted_bytes_tracks_and_sequences() {
    for f in [
        Fixture::default(),
        Fixture {
            fmp4: true,
            ..Default::default()
        },
        Fixture {
            fmp4: true,
            encrypted: true,
            ..Default::default()
        },
        Fixture {
            embedded: true,
            ..Default::default()
        },
        Fixture {
            audio_only: true,
            ..Default::default()
        },
        Fixture {
            audio: true,
            ..Default::default()
        },
        Fixture {
            encrypted: true,
            ..Default::default()
        },
        Fixture {
            audio: true,
            encrypted: true,
            ..Default::default()
        },
    ] {
        let (expected, report) = baseline(&f).await;
        let mut store = interrupted(&f, "commit", 2).await;
        let bytes = store.archive.as_ref().unwrap();
        for needle in [
            b"private=token".as_slice(),
            b"https://",
            &[0x5a; 16],
            &VIDEO[0][300..380],
        ] {
            assert!(!bytes.windows(needle.len()).any(|w| w == needle));
        }
        assert!(EngineCheckpoint::from_bytes(bytes).is_err());
        assert!(
            PortableCheckpoint::from_bytes(include_bytes!(
                "fixtures/checkpoint/engine-schema2.bin"
            ))
            .is_err()
        );
        let restored = store.run(&f).await.unwrap();
        assert_bytes(&store, &expected);
        assert_eq!(tracks(&restored), tracks(&report));
    }
}
#[tokio::test]
async fn r02_r03_r06_crash_windows_short_io_and_repeated_interruption() {
    let f = Fixture::default();
    let (expected, _) = baseline(&f).await;
    for (point, r) in [
        ("committed", 1),
        ("create", 1),
        ("appended", 1),
        ("committed", 2),
        ("persist", 2),
        ("commit", 2),
        ("committed", 3),
        ("appended", 3),
        ("persist", 3),
        ("commit", 3),
        ("committed", 4),
        ("append", 4),
    ] {
        let mut store = MemoryStore {
            fault: Some((point, r)),
            chunk: Some(997),
            ..Default::default()
        };
        let e = store.run(&f).await.unwrap_err();
        if point == "append" {
            assert_eq!(
                e.store_error(),
                Some((StoreStage::Append, StoreError::Quota))
            );
        }
        assert_eq!(store.checkpoint().revision(), r);
        let tail = store.data.as_deref().unwrap_or_default().len() as u64
            > store.checkpoint().bytes_written();
        if tail {
            let archive = store.archive.clone();
            store.fault = Some(("truncated", r));
            assert!(store.run(&f).await.is_err());
            assert_eq!(store.archive, archive);
            assert_eq!(
                store.data.as_ref().unwrap().len() as u64,
                store.checkpoint().bytes_written()
            );
        }
        store.log.clear();
        store.run(&f).await.unwrap();
        assert!(!store.log.iter().any(|s| s.starts_with("truncate ")));
        assert_bytes(&store, &expected);
    }
    let mut store = MemoryStore {
        chunk: Some(0),
        ..Default::default()
    };
    assert_eq!(
        store.run(&f).await.unwrap_err().store_error(),
        Some((StoreStage::Append, StoreError::Io))
    );
    store.chunk = None;
    store.run(&f).await.unwrap();
    assert_bytes(&store, &expected);
}
async fn unchanged(store: &mut MemoryStore, session: EngineSession, kind: EngineErrorKind) {
    let before = (store.data.clone(), store.archive.clone(), store.sealed);
    store.log.clear();
    let error = session
        .write_recoverable_to_store(store, CheckpointDurability::Flush)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), kind, "{error:?}");
    assert!(!format!("{error:?}").contains("private"));
    assert!(before == (store.data.clone(), store.archive.clone(), store.sealed));
    assert!(
        store
            .log
            .iter()
            .all(|s| s.starts_with("inspect") || s.starts_with("read"))
    );
}
#[tokio::test]
async fn r04_r05_prefix_archive_identity_and_replay_fail_read_only() {
    let f = Fixture {
        encrypted: true,
        ..Default::default()
    };
    let original = interrupted(&f, "commit", 2).await;
    for case in [
        "short",
        "damaged",
        "archive",
        "sequence",
        "backend",
        "key",
        "missing",
        "changed",
        "no-feed",
        "precision",
        "revoked",
        "lost-lease",
    ] {
        let mut store = original.clone();
        let mut source = Fixture {
            encrypted: true,
            ..Default::default()
        };
        let mut version = "v1";
        let mut kind = EngineErrorKind::ResumeCorruption;
        let mut cp = store.archive.clone();
        match case {
            "short" => store.data.as_mut().unwrap().truncate(10),
            "damaged" => store.data.as_mut().unwrap()[88] ^= 1,
            "archive" => store.archive.as_mut().unwrap()[40] ^= 1,
            "sequence" => {
                let buf = store.archive.as_mut().unwrap();
                buf[120..124].copy_from_slice(&2u32.to_be_bytes());
                let end = buf.len() - 32;
                let sum = Sha256::digest(&buf[..end]);
                buf[end..].copy_from_slice(&sum);
                cp = store.archive.clone();
            }
            "backend" => {
                store.other = true;
                kind = EngineErrorKind::ResumeConflict;
            }
            "key" => {
                version = "v2";
                kind = EngineErrorKind::ResumeConflict;
            }
            "missing" => {
                source.missing = true;
                kind = EngineErrorKind::ReplayRequired;
            }
            "no-feed" => kind = EngineErrorKind::ReplayRequired,
            "changed" => {
                source.changed = true;
                kind = EngineErrorKind::ResumeConflict;
            }
            "precision" => {
                store.imprecise = true;
                kind = EngineErrorKind::InvalidOptions;
            }
            "lost-lease" => {
                store.revoke_after_read = true;
                kind = EngineErrorKind::ResumeConflict;
            }
            "revoked" => {
                store.revoked = true;
                kind = EngineErrorKind::ResumeConflict;
            }
            _ => unreachable!(),
        }
        let session = source
            .session(cp.as_deref(), options(), version, case != "no-feed")
            .unwrap();
        unchanged(&mut store, session, kind).await;
    }
    let changed = Fixture {
        audio: true,
        ..Default::default()
    };
    assert_eq!(
        changed
            .session(original.archive.as_deref(), options(), "v1", true)
            .err()
            .unwrap()
            .kind(),
        EngineErrorKind::ResumeConflict
    );
    let mut valid = original;
    valid.run(&f).await.unwrap();
    assert_bytes(&valid, &baseline(&f).await.0);
}
#[tokio::test]
async fn r07_sealing_and_ack_loss_are_offline_and_idempotent() {
    let f = Fixture::default();
    for (point, r) in [
        ("committed", 6),
        ("seal", 6),
        ("sealed", 6),
        ("commit", 6),
        ("committed", 7),
    ] {
        let mut store = interrupted(&f, point, r).await;
        let before = store.data.clone();
        for _ in 0..2 {
            store.log.clear();
            let session = f
                .session(store.archive.as_deref(), options(), "offline", false)
                .unwrap();
            let report = session
                .write_recoverable_to_store(&mut store, CheckpointDurability::Flush)
                .await
                .unwrap();
            assert_eq!(report.media().inputs()[0].downloaded_bytes(), 0);
            assert!(store.checkpoint().is_completed() && store.sealed);
            assert!(store.data == before);
            assert!(
                !store
                    .log
                    .iter()
                    .any(|s| s.starts_with("append") || s.starts_with("truncate"))
            );
        }
        assert!(
            store
                .log
                .iter()
                .all(|s| s.starts_with("inspect") || s.starts_with("read"))
        );
        for corruption in 0..3 {
            let mut broken = store.clone();
            let data = broken.data.as_mut().unwrap();
            match corruption {
                0 => data.push(1),
                1 => data[900] ^= 1,
                _ => data.truncate(55),
            }
            let session = f
                .session(store.archive.as_deref(), options(), "offline", false)
                .unwrap();
            unchanged(&mut broken, session, EngineErrorKind::ResumeCorruption).await;
        }
    }
}
#[tokio::test]
async fn r08_r10_stale_writers_unsupported_targets_and_capabilities() {
    let f = Fixture::default();
    let mut store = interrupted(&f, "commit", 3).await;
    let old = store.archive.clone();
    store.run(&f).await.unwrap();
    let from = |archive: Option<&[u8]>, options| f.session(archive, options, "v1", true).unwrap();
    unchanged(
        &mut store,
        from(old.as_deref(), options()),
        EngineErrorKind::ResumeConflict,
    )
    .await;
    unchanged(
        &mut store,
        from(None, options()),
        EngineErrorKind::ResumeConflict,
    )
    .await;
    for o in [
        EngineOptions::default(),
        options().with_change_policy(TimelineChangePolicy::Split),
        options().with_duration_limit(MediaTime::new(1, 1).unwrap()),
    ] {
        unchanged(&mut store, from(None, o), EngineErrorKind::InvalidOptions).await;
    }
    let mut bytes = Vec::new();
    assert_eq!(
        from(old.as_deref(), options())
            .write_to(&mut bytes)
            .await
            .unwrap_err()
            .kind(),
        EngineErrorKind::InvalidOptions
    );
    assert!(bytes.is_empty());
    let query = |target| {
        CapabilityQuery::new(
            id("v"),
            InputCapability::new(
                InputContainer::TransportStream,
                InputEncryption::Aes128,
                vec![InputCodec::Avc],
            ),
            target,
            EmbeddedAudio::Keep,
        )
        .with_resume(true)
    };
    for target in [OutputTarget::Mp4Bytes, OutputTarget::FragmentedWriter] {
        assert!(!query_capability(&query(target)).supported());
    }
    let q = query(OutputTarget::RecoverableFragmentedStore);
    let d = query_capability(&q);
    assert!(
        d.supported()
            && d.requirements()
                .contains(&CapabilityRequirement::StableKeyVersion)
    );
    for q in [
        q.clone().with_source_mode(SourceMode::Live),
        q.clone().with_subtitles(true),
        q.with_range(RangeCapability::PresentationRange),
    ] {
        assert!(!query_capability(&q).supported());
    }
}
#[tokio::test]
async fn r12_serial_validation_resize_and_session_metrics() {
    let f = Fixture::default();
    let mut store = interrupted(&f, "commit", 3).await;
    let prefix = store.checkpoint().bytes_written() as usize;
    let expected = baseline(&f).await.0;
    let events = Arc::new(Mutex::new(vec![]));
    let log = events.clone();
    let handle = Arc::new(Mutex::new(None::<EngineHandle>));
    let live = handle.clone();
    let o = options()
        .with_download_concurrency(1)
        .with_limits(EngineLimits::default().with_download_buffer_bytes(1))
        .with_on_event(Arc::new(move |e| {
            if let EngineEvent::Committed { input, .. } = e {
                log.lock().unwrap().push(input.committed());
                live.lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .set_download_window(DownloadWindow::new(1, 1))
                    .unwrap();
            }
        }));
    let s = f.session(store.archive.as_deref(), o, "v1", true).unwrap();
    let h = s.handle();
    *handle.lock().unwrap() = Some(h.clone());
    store.observe = Some(h.clone());
    store.log.clear();
    let r = s
        .write_recoverable_to_store(&mut store, CheckpointDurability::Flush)
        .await
        .unwrap();
    assert_eq!(h.metrics().download_window().revision(), 2);
    assert_eq!(*events.lock().unwrap(), [2, 3]);
    let input = &r.media().inputs()[0];
    assert_eq!(
        input.committed_bytes(),
        (VIDEO[1].len() + VIDEO[2].len()) as u64
    );
    assert_eq!(input.downloaded_bytes(), input.committed_bytes());
    assert_eq!(store.log[3], format!("truncate r3 @{prefix}"));
    assert_bytes(&store, &expected);
}

// A virtual, zero-padded last mdat exercises actual SHA-256 and offset arithmetic
// across 2^32 without allocating the object. This fixture only tests storage I/O.
struct Sparse {
    base: MemoryStore,
    length: u64,
    reads: usize,
    cursor: u64,
    peak: usize,
}
impl RecoveryStore for Sparse {
    fn inspect(&mut self, limit: usize) -> StoreFuture<'_, StoreStatus> {
        Box::pin(async move {
            let mut status = self.base.inspect(limit).await?;
            status.length = Some(self.length);
            Ok(status)
        })
    }
    fn read_at<'a>(&'a mut self, pos: u64, bytes: &'a mut [u8]) -> StoreFuture<'a, usize> {
        Box::pin(async move {
            assert_eq!(self.cursor, pos);
            assert!(bytes.len() <= 256 * 1024);
            self.peak = self.peak.max(bytes.len());
            self.reads += 1;
            self.cursor += bytes.len() as u64;
            bytes.fill(0);
            let data = self.base.data.as_ref().unwrap();
            if pos < data.len() as u64 {
                let rest = &data[pos as usize..];
                let n = bytes.len().min(rest.len());
                bytes[..n].copy_from_slice(&rest[..n]);
            }
            Ok(bytes.len())
        })
    }
    fn truncate(&mut self, n: u64) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            assert!(n < self.length);
            assert_eq!(n, self.cursor);
            self.length = n;
            Err(StoreError::Uncertain)
        })
    }
    fn create(&mut self) -> StoreFuture<'_, ()> {
        unreachable!()
    }
    fn append<'a>(&'a mut self, _: u64, _: &'a [u8]) -> StoreFuture<'a, usize> {
        unreachable!()
    }
    fn persist(&mut self, _: u64, _: CheckpointDurability) -> StoreFuture<'_, ()> {
        unreachable!()
    }
    fn commit_checkpoint<'a>(
        &'a mut self,
        _: u64,
        _: &'a PortableCheckpoint,
    ) -> StoreFuture<'a, ()> {
        unreachable!()
    }
    fn seal<'a>(&'a mut self, _: &'a PortableCheckpoint) -> StoreFuture<'a, ()> {
        unreachable!()
    }
}
async fn sparse_prefix(size: u64, tail: u64) {
    let f = Fixture::default();
    let mut base = interrupted(&f, "committed", 3).await;
    let old = base.checkpoint().bytes_written();
    let data = base.data.as_mut().unwrap();
    let mdat = data.windows(4).position(|w| w == b"mdat").unwrap() - 4;
    data[mdat..mdat + 4].copy_from_slice(&u32::try_from(size - mdat as u64).unwrap().to_be_bytes());
    let mut hash = Sha256::new();
    hash.update(&data);
    let block = vec![0; 256 << 10];
    let mut left = size - old;
    while left > 0 {
        let n = left.min(block.len() as u64);
        hash.update(&block[..n as usize]);
        left -= n;
    }
    drop(block);
    let cp = base.archive.as_mut().unwrap();
    // v1 fixed header, followed by the engine's adjacent total and part counters.
    cp[80..112].copy_from_slice(&hash.finalize());
    cp[112..120].copy_from_slice(&size.to_be_bytes());
    let totals = old.to_be_bytes().repeat(2);
    let offset = cp.windows(16).position(|w| w == totals).unwrap();
    cp[offset..offset + 16].copy_from_slice(&size.to_be_bytes().repeat(2));
    let end = cp.len() - 32;
    let sum = Sha256::digest(&cp[..end]);
    cp[end..].copy_from_slice(&sum);
    let mut store = Sparse {
        base,
        length: size + tail,
        reads: 0,
        cursor: 0,
        peak: 0,
    };
    let session = f
        .session(store.base.archive.as_deref(), options(), "v1", true)
        .unwrap();
    let start = std::time::Instant::now();
    let e = session
        .write_recoverable_to_store(&mut store, CheckpointDurability::Flush)
        .await
        .unwrap_err();
    assert_eq!(
        e.store_error(),
        Some((StoreStage::Truncate, StoreError::Uncertain)),
        "{e:?}"
    );
    assert_eq!(store.length, size);
    assert_eq!(store.cursor, size);
    assert_eq!(store.reads as u64, size.div_ceil(256 << 10));
    println!(
        "verified {size} bytes in {:?}, {} reads, peak read {} bytes, archive {} bytes",
        start.elapsed(),
        store.reads,
        store.peak,
        store.base.archive.unwrap().len()
    );
}
#[tokio::test]
async fn r03_eight_mib_committed_ten_mib_present() {
    sparse_prefix(8 << 20, 2 << 20).await;
}
#[tokio::test]
#[ignore = "streams four GiB twice, run in release mode"]
async fn r09_sparse_above_four_gib() {
    sparse_prefix((1u64 << 32) + 100, 2 << 20).await;
}

#[tokio::test]
async fn r08_cancel_or_drop_preserves_last_checkpoint() {
    use std::task::Poll;
    let f = Fixture::default();
    for cancel in [false, true] {
        let mut store = MemoryStore {
            stall: true,
            ..Default::default()
        };
        let s = f.session(None, options(), "v1", true).unwrap();
        let h = s.handle();
        {
            let mut writing =
                Box::pin(s.write_recoverable_to_store(&mut store, CheckpointDurability::Flush));
            assert!(matches!(futures_util::poll!(&mut writing), Poll::Pending));
            if cancel {
                h.cancel();
                assert_eq!(
                    writing.await.unwrap_err().kind(),
                    EngineErrorKind::Cancelled
                );
            }
        }
        assert_eq!(h.state(), EngineState::Cancelled);
        assert_eq!(store.checkpoint().revision(), 1);
        assert_eq!(store.data.as_deref(), Some([].as_slice()));
        store.stall = false;
        store.run(&f).await.unwrap();
        assert_bytes(&store, &baseline(&f).await.0);
    }
}

#[tokio::test]
async fn r10_durability_and_budget_rejection_preserve_media() {
    let f = Fixture::default();
    let mut store = MemoryStore::default();
    let s = f.session(None, options(), "v1", true).unwrap();
    let e = s
        .write_recoverable_to_store(&mut store, CheckpointDurability::SyncAll)
        .await
        .unwrap_err();
    assert_eq!(
        e.store_error(),
        Some((StoreStage::Inspect, StoreError::Unsupported))
    );
    assert!(store.archive.is_none() && store.data.is_none());
    let o = options().with_limits(EngineLimits::default().with_queue(10, 4096));
    let session = f.session(None, o, "v1", true).unwrap();
    unchanged(&mut store, session, EngineErrorKind::BudgetExceeded).await;
    let mut store = interrupted(&f, "commit", 2).await;
    let o = options().with_limits(EngineLimits::default().with_samples(1, 1024));
    let s = f.session(store.archive.as_deref(), o, "v1", true).unwrap();
    unchanged(&mut store, s, EngineErrorKind::BudgetExceeded).await;
}

#[cfg(feature = "serde")]
#[tokio::test]
async fn r09_json_retains_wide_integer_bytes() {
    let mut bytes = interrupted(&Fixture::default(), "commit", 2)
        .await
        .archive
        .unwrap();
    let wide = (1u64 << 53) + 1;
    bytes[8..16].copy_from_slice(&wide.to_be_bytes());
    bytes[112..120].copy_from_slice(&wide.to_be_bytes());
    let end = bytes.len() - 32;
    let sum = Sha256::digest(&bytes[..end]);
    bytes[end..].copy_from_slice(&sum);
    let cp = PortableCheckpoint::from_bytes(&bytes).unwrap();
    let json = serde_json::to_vec(&cp).unwrap();
    let result: PortableCheckpoint = serde_json::from_slice(&json).unwrap();
    assert_eq!((result.revision(), result.bytes_written()), (wide, wide));
    assert_eq!(result.to_bytes(), bytes);
}
