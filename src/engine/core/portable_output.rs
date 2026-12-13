use super::*;
use StoreStage as Stage;
use sha2::{Digest, Sha256};

const BLOCK: usize = 256 * 1024;
fn bad() -> EngineError {
    fail(EngineErrorKind::ResumeCorruption)
}
fn conflict() -> EngineError {
    fail(EngineErrorKind::ResumeConflict)
}

// Scan the exact subset emitted by FragmentedMp4Muxer. Keep at most the
// top-level box header and the fixed first child (mfhd) across block edges.
struct Boundaries {
    next: usize,
    sequence: u32,
    header: [u8; 24],
    used: usize,
    skip: u64,
}
impl Boundaries {
    fn consume(&mut self, mut bytes: &[u8]) -> EngineResult<()> {
        const BOXES: [&[u8; 4]; 5] = [b"ftyp", b"moov", b"styp", b"moof", b"mdat"];
        while !bytes.is_empty() {
            if self.skip > 0 {
                let n = self.skip.min(bytes.len() as u64);
                self.skip -= n;
                bytes = &bytes[n as usize..];
                continue;
            }
            let needed = if self.next == 3 { 24 } else { 8 };
            let n = (needed - self.used).min(bytes.len());
            self.header[self.used..self.used + n].copy_from_slice(&bytes[..n]);
            self.used += n;
            bytes = &bytes[n..];
            if self.used != needed {
                continue;
            }
            let h = &self.header;
            let size = u32::from_be_bytes(h[..4].try_into().unwrap());
            if &h[4..8] != BOXES[self.next] || size < needed as u32 {
                return Err(bad());
            }
            if self.next == 3 {
                if &h[8..20] != b"\0\0\0\x10mfhd\0\0\0\0"
                    || h[20..24] != self.sequence.to_be_bytes()
                {
                    return Err(bad());
                }
                self.sequence = self.sequence.checked_add(1).ok_or_else(bad)?;
            }
            self.skip = u64::from(size) - needed as u64;
            self.used = 0;
            self.next = if self.next == 4 { 2 } else { self.next + 1 };
        }
        Ok(())
    }
}

async fn prefix(
    store: &mut dyn RecoveryStore,
    session: &SessionCore,
    engine: &Engine,
    cp: &EngineCheckpoint,
) -> EngineResult<Sha256> {
    let mut hash = Sha256::new();
    if cp.bytes == 0 {
        return Ok(hash);
    }
    let init = FragmentedMp4Muxer::new(engine.tracks.clone())
        .write_header_with_offsets(&engine.offsets)
        .map_err(|_| bad())?;
    if cp.bytes < init.len() as u64 {
        return Err(bad());
    }
    let mut scan = Boundaries {
        next: 0,
        sequence: 1,
        header: [0; 24],
        used: 0,
        skip: 0,
    };
    let mut block = vec![0; BLOCK];
    let mut pos = 0;
    while pos < cp.bytes {
        session.check()?;
        let requested = (cp.bytes - pos).min(BLOCK as u64) as usize;
        let n = store
            .read_at(pos, &mut block[..requested])
            .await
            .map_err(|e| e.at(Stage::Read))?;
        if n == 0 || n > requested {
            return Err(StoreError::Corruption.at(Stage::Read));
        }
        if pos < init.len() as u64 {
            let rest = &init[pos as usize..];
            let count = n.min(rest.len());
            if block[..count] != rest[..count] {
                return Err(bad());
            }
        }
        scan.consume(&block[..n])?;
        hash.update(&block[..n]);
        pos += n as u64;
    }
    if scan.next != 2
        || scan.skip != 0
        || scan.used != 0
        || scan.sequence != cp.sequence
        || <[u8; 32]>::from(hash.clone().finalize()) != cp.prefix
    {
        return Err(bad());
    }
    Ok(hash)
}

struct StoreWriter<'a> {
    lease: &'a mut dyn RecoveryStore,
    shared: Arc<Shared>,
    identity: StoreIdentity,
    durability: CheckpointDurability,
    bytes: u64,
    hash: Sha256,
    latest: Option<PortableCheckpoint>,
}
impl BoundaryWriter for StoreWriter<'_> {
    async fn append_boundary(
        &mut self,
        session: &SessionCore,
        mut bytes: &[u8],
    ) -> EngineResult<()> {
        self.bytes.checked_add(bytes.len() as u64).ok_or_else(bad)?;
        while !bytes.is_empty() {
            session.check()?;
            let chunk = &bytes[..bytes.len().min(BLOCK)];
            let n = self
                .lease
                .append(self.bytes, chunk)
                .await
                .map_err(|e| e.at(Stage::Append))?;
            if n == 0 || n > chunk.len() {
                return Err(StoreError::Io.at(Stage::Append));
            }
            self.hash.update(&chunk[..n]);
            self.bytes += n as u64;
            bytes = &bytes[n..];
        }
        Ok(())
    }
    async fn flush_boundary(&mut self) -> EngineResult<()> {
        Ok(())
    } // persist is the checkpoint barrier
}
impl StoreWriter<'_> {
    async fn commit(&mut self, cp: PortableCheckpoint, stage: Stage) -> EngineResult<()> {
        if self.shared.signal.is_cancelled() {
            return Err(fail(EngineErrorKind::Cancelled));
        }
        self.lease
            .commit_checkpoint(cp.revision() - 1, &cp)
            .await
            .map_err(|e| e.at(stage))?;
        self.latest = Some(cp);
        Ok(())
    }
    async fn snapshot(
        &mut self,
        session: &SessionCore,
        engine: &Engine,
        sequence: u32,
    ) -> EngineResult<()> {
        if engine.bytes != self.bytes || engine.part_bytes != self.bytes || engine.output != 0 {
            return Err(bad());
        }
        let revision = self
            .latest
            .as_ref()
            .map_or(0, PortableCheckpoint::revision)
            .checked_add(1)
            .ok_or_else(bad)?;
        let finalizing = session.shared.inner.lock().unwrap().state == EngineState::Finalizing;
        let configuration = session
            .multi
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .configuration;
        let cp = PortableCheckpoint {
            revision,
            inner: EngineCheckpoint {
                aac_repair: false,
                configuration,
                prefix: self.hash.clone().finalize().into(),
                bytes: self.bytes,
                sequence,
                output: 0,
                state: engine.save(session)?,
                destination: self.identity.0,
                finalizing,
                completed: false,
                classic: false,
                publication: None,
                sealed: false,
                outputs: vec![],
                synced: self.durability == CheckpointDurability::SyncAll,
                sidecars: None,
            },
        };
        cp.check_budget(session.options.limits.metadata)?;
        if self.bytes == 0 {
            return self.commit(cp, Stage::Intent).await;
        }
        session.check()?;
        self.lease
            .persist(self.bytes, self.durability)
            .await
            .map_err(|e| e.at(Stage::Persist))?;
        self.commit(
            cp,
            if finalizing {
                Stage::Finalizing
            } else {
                Stage::Checkpoint
            },
        )
        .await
    }
}
struct StoreTarget<'a> {
    status: StoreStatus,
    writer: Option<StoreWriter<'a>>,
}
impl<'s> Target for StoreTarget<'s> {
    type Writer = StoreWriter<'s>;
    fn portable(&self) -> bool {
        true
    }
    fn recoverable(&self) -> bool {
        true
    }
    fn begin<'a>(
        &'a mut self,
        session: &'a SessionCore,
        engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
        Box::pin(async move {
            let writer = self.writer.as_mut().unwrap();
            let audio_tracks = engine
                .tracks
                .iter()
                .filter(|t| OutputTrackCodec::of(t) == OutputTrackCodec::AacLc)
                .count();
            if engine.tracks.is_empty()
                || audio_tracks > 1
                || engine
                    .tracks
                    .iter()
                    .any(|t| OutputTrackCodec::of(t) == OutputTrackCodec::Hevc)
            {
                return Err(fail(EngineErrorKind::UnsupportedPlaylist));
            }
            if let Some(cp) = &session.recovery {
                if engine.bytes != cp.bytes
                    || !engine.outputs.is_empty()
                    || (cp.sequence - 1) as u64 != engine.segments as u64
                {
                    return Err(bad());
                }
                writer.hash = prefix(writer.lease, session, engine, cp).await?;
                writer.bytes = cp.bytes;
                session.check()?;
                if inspect(writer.lease, session).await? != self.status {
                    return Err(conflict());
                }
                if self.status.length.is_some_and(|n| n > cp.bytes) {
                    session.check()?;
                    writer
                        .lease
                        .truncate(cp.bytes)
                        .await
                        .map_err(|e| e.at(Stage::Truncate))?;
                }
            } else {
                writer.snapshot(session, engine, 1).await?;
            }
            self.status.archive = None;
            if self.status.length.is_none() {
                session.check()?;
                writer
                    .lease
                    .create()
                    .await
                    .map_err(|e| e.at(Stage::Create))?;
            }
            Ok(())
        })
    }
    fn acquire<'a>(
        &'a mut self,
        _: EngineOutputRequest,
    ) -> Pin<Box<dyn Future<Output = EngineResult<Self::Writer>> + 'a>> {
        Box::pin(async { self.writer.take().ok_or_else(conflict) })
    }
    fn checkpoint<'a>(
        &'a mut self,
        writer: &'a mut Self::Writer,
        session: &'a SessionCore,
        engine: &'a Engine,
        sequence: u32,
        sealing: bool,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
        Box::pin(async move {
            if sealing {
                return Err(conflict());
            }
            writer.snapshot(session, engine, sequence).await
        })
    }
    fn finish<'a>(
        &'a mut self,
        writer: &'a mut Self::Writer,
        _: &'a mut EngineOutputReport,
        final_output: bool,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
        Box::pin(async move {
            let mut cp = writer.latest.take().ok_or_else(bad)?;
            if !final_output || !cp.is_finalizing() || writer.bytes != cp.bytes_written() {
                return Err(bad());
            }
            if !cp.is_completed() {
                writer
                    .lease
                    .seal(&cp)
                    .await
                    .map_err(|e| e.at(Stage::Seal))?;
                cp.inner.completed = true;
                cp.revision = cp.revision.checked_add(1).ok_or_else(bad)?;
                writer.commit(cp, Stage::Completed).await?;
            }
            let mut state = writer.shared.inner.lock().unwrap();
            if writer.shared.signal.is_cancelled() {
                return Err(fail(EngineErrorKind::Cancelled));
            }
            state.published = true;
            Ok(())
        })
    }
}
async fn inspect(
    store: &mut dyn RecoveryStore,
    session: &SessionCore,
) -> EngineResult<StoreStatus> {
    let limit = session
        .options
        .limits
        .metadata
        .min(recovery::MAX_CHECKPOINT_BYTES);
    let status = store
        .inspect(limit)
        .await
        .map_err(|e| e.at(Stage::Inspect))?;
    if status.archive.as_ref().is_some_and(|a| a.len() > limit) {
        return Err(fail(EngineErrorKind::BudgetExceeded));
    }
    Ok(status)
}
impl SessionCore {
    fn validate_portable(&self) -> EngineResult<()> {
        let o = &self.options;
        if (self.recovery.is_some() && self.portable_revision.is_none())
            || o.mode != EngineMode::Vod
            || o.aac.enabled()
            || o.range.is_some()
            || o.duration.is_some()
            || o.missing != MissingSegmentPolicy::Fail
            || o.changes != TimelineChangePolicy::Fail
            || o.resources.experimental_gcm()
            || self.sources.len() > 2
            || self.subtitle_sink.is_some()
            || !self
                .multi
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .subtitles
                .is_empty()
        {
            return Err(fail(EngineErrorKind::InvalidOptions));
        }
        let mut state = self.shared.inner.lock().unwrap();
        // Freeze the submitted VOD selection for the whole operation. The window
        // setter remains independent and can be called during serial replay.
        state.portable = true;
        if self.recovery.as_ref().is_some_and(|cp| cp.finalizing) {
            return Ok(());
        }
        for lane in &state.lanes {
            if !lane.ended
                || lane.generation.is_none()
                || lane.restart.is_some()
                || lane.queue.is_empty()
            {
                return Err(fail(EngineErrorKind::ReplayRequired));
            }
            let supported = |keys: &crate::playlist::KeyContext| {
                keys.candidates()
                    .iter()
                    .all(|key| matches!(key.method(), crate::playlist::EncryptionMethod::Aes128))
            };
            for d in &lane.queue {
                if d.gap() {
                    return Err(at(EngineErrorKind::MissingSegment, d));
                }
                if d.range().is_some()
                    || !supported(d.keys())
                    || d.map()
                        .is_some_and(|m| m.range().is_some() || !supported(m.keys()))
                {
                    return Err(at(EngineErrorKind::UnsupportedPlaylist, d));
                }
            }
        }
        Ok(())
    }
    async fn store_run(
        &mut self,
        store: &mut dyn RecoveryStore,
        durability: CheckpointDurability,
    ) -> EngineResult<EngineMediaReport> {
        self.validate_portable()?;
        let status = self.wait(inspect(store, self)).await?;
        if !status.exclusive
            || !status.readable
            || !status.truncatable
            || !status.atomic_checkpoints
            || !status.exact_u64
            || (durability == CheckpointDurability::SyncAll && status.durability != durability)
        {
            return Err(StoreError::Unsupported.at(Stage::Inspect));
        }
        let latest = if let Some(cp) = &self.recovery {
            let archive = status.archive.as_deref().ok_or_else(conflict)?;
            let latest = PortableCheckpoint::from_bytes(archive)?;
            if latest.revision() != self.portable_revision.unwrap()
                || cp.destination != status.identity.0
                || cp.durability() != durability
                || latest.inner != *cp
                || (status.sealed && !cp.finalizing)
                || (cp.completed && !status.sealed)
            {
                return Err(conflict());
            }
            if status.length.unwrap_or(0) < cp.bytes
                || (cp.finalizing && status.length != Some(cp.bytes))
            {
                return Err(bad());
            }
            Some(latest)
        } else {
            if status.archive.is_some() || status.length.is_some() || status.sealed {
                return Err(conflict());
            }
            None
        };
        self.portable_revision.get_or_insert(0);
        self.resources.enable_portable_recovery();
        let writer = StoreWriter {
            lease: store,
            shared: self.shared.clone(),
            identity: status.identity,
            durability,
            bytes: 0,
            hash: Sha256::new(),
            latest,
        };
        self.run(&mut StoreTarget {
            status,
            writer: Some(writer),
        })
        .await
    }
    pub(crate) async fn recoverable_store(
        mut self,
        store: &mut dyn RecoveryStore,
        durability: CheckpointDurability,
    ) -> EngineResult<EngineMediaReport> {
        let result = self.store_run(store, durability).await;
        self.finish(result)
    }
}
