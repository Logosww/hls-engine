use super::*;
use std::task::{Context, Poll};

#[derive(Debug, Clone)]
pub struct EngineOutputRequest {
    index: u64,
    tracks: Vec<crate::TrackInfo>,
    all_tracks: Vec<OutputTrackInfo>,
}
impl EngineOutputRequest {
    /// Includes subtitle tracks and stable IDs for the new multi-track entry.
    pub fn all_tracks(&self) -> &[OutputTrackInfo] {
        &self.all_tracks
    }
    pub fn index(&self) -> u64 {
        self.index
    }
    pub fn tracks(&self) -> &[crate::TrackInfo] {
        &self.tracks
    }
}
/// Acquire a lease. The core flushes but never closes or aborts a borrowed sink.
pub trait EngineWriterProvider {
    type Writer: AsyncWrite + Unpin;
    fn acquire<'a>(
        &'a mut self,
        request: EngineOutputRequest,
    ) -> Pin<Box<dyn Future<Output = EngineResult<Self::Writer>> + 'a>>;
}
#[cfg(not(target_arch = "wasm32"))]
pub trait EngineFileProvider {
    fn acquire<'a>(
        &'a mut self,
        request: EngineOutputRequest,
    ) -> Pin<Box<dyn Future<Output = EngineResult<std::path::PathBuf>> + 'a>>;
}
// Recovery stores acknowledge whole boundaries asynchronously and never
// implement AsyncWrite. Keep borrowed writer ownership and flush semantics here.
trait BoundaryWriter {
    async fn append_boundary(&mut self, session: &SessionCore, bytes: &[u8]) -> EngineResult<()>;
    async fn flush_boundary(&mut self) -> EngineResult<()>;
}
impl<W: AsyncWrite + Unpin> BoundaryWriter for W {
    async fn append_boundary(&mut self, _: &SessionCore, bytes: &[u8]) -> EngineResult<()> {
        self.write_all(bytes)
            .await
            .map_err(|e| output_error(e.into()))?;
        self.flush_boundary().await
    }
    async fn flush_boundary(&mut self) -> EngineResult<()> {
        self.flush().await.map_err(|e| output_error(e.into()))
    }
}
trait Target {
    fn portable(&self) -> bool {
        false
    }
    fn prefix_bytes(&self) -> u64 {
        0
    }
    fn recoverable(&self) -> bool {
        false
    }
    fn begin<'a>(
        &'a mut self,
        _session: &'a SessionCore,
        _engine: &'a Engine,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
        Box::pin(async { Ok(()) })
    }
    fn checkpoint<'a>(
        &'a mut self,
        _writer: &'a mut Self::Writer,
        _session: &'a SessionCore,
        _engine: &'a Engine,
        _sequence: u32,
        _sealing: bool,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
        Box::pin(async { Ok(()) })
    }
    type Writer: BoundaryWriter;
    fn acquire<'a>(
        &'a mut self,
        request: EngineOutputRequest,
    ) -> Pin<Box<dyn Future<Output = EngineResult<Self::Writer>> + 'a>>;
    fn finish<'a>(
        &'a mut self,
        writer: &'a mut Self::Writer,
        report: &'a mut EngineOutputReport,
        _final_output: bool,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>>;
}
struct Borrowed<'a, P>(&'a mut P);
impl<P: EngineWriterProvider> Target for Borrowed<'_, P> {
    type Writer = P::Writer;
    fn acquire<'a>(
        &'a mut self,
        request: EngineOutputRequest,
    ) -> Pin<Box<dyn Future<Output = EngineResult<Self::Writer>> + 'a>> {
        self.0.acquire(request)
    }
    fn finish<'a>(
        &'a mut self,
        _: &'a mut Self::Writer,
        _: &'a mut EngineOutputReport,
        _final_output: bool,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
        Box::pin(async { Ok(()) })
    }
}
struct One<'a, W>(Option<&'a mut W>);
impl<'w, W: AsyncWrite + Unpin> EngineWriterProvider for One<'w, W> {
    type Writer = &'w mut W;
    fn acquire<'a>(
        &'a mut self,
        _: EngineOutputRequest,
    ) -> Pin<Box<dyn Future<Output = EngineResult<Self::Writer>> + 'a>> {
        Box::pin(async {
            self.0
                .take()
                .ok_or_else(|| fail(EngineErrorKind::ConfigurationChanged))
        })
    }
}
impl SessionCore {
    pub async fn write_to<W: AsyncWrite + Unpin>(
        self,
        writer: &mut W,
    ) -> EngineResult<EngineMediaReport> {
        if self.options.changes == TimelineChangePolicy::Split
            || self.options.missing == MissingSegmentPolicy::Split
        {
            return self.finish(Err(fail(EngineErrorKind::InvalidOptions)));
        }
        self.write_to_outputs(&mut One(Some(writer))).await
    }
    pub async fn write_to_outputs<P: EngineWriterProvider>(
        self,
        provider: &mut P,
    ) -> EngineResult<EngineMediaReport> {
        let result = self.run(&mut Borrowed(provider)).await;
        self.finish(result)
    }
    /// Capacity bounds the collected output bytes. Demux/mux copies and classic
    /// sample metadata have additional, separately documented costs.
    pub async fn into_bytes(
        self,
        capacity: usize,
        format: OutputFormat,
    ) -> EngineResult<(Vec<u8>, EngineMediaReport)> {
        if capacity == 0
            || format == OutputFormat::StreamingMp4
            || self.options.changes == TimelineChangePolicy::Split
            || self.options.missing == MissingSegmentPolicy::Split
        {
            return self.finish(Err(fail(EngineErrorKind::InvalidOptions)));
        }
        let mut target = MemoryTarget {
            writer: Some(MemoryWriter {
                bytes: Vec::new(),
                capacity,
            }),
            format,
            result: None,
            signal: self.shared.signal.clone(),
        };
        let result = self
            .run(&mut target)
            .await
            .map(|report| (target.result.take().unwrap_or_default(), report));
        self.finish(result)
    }
    async fn write<W: BoundaryWriter>(&self, writer: &mut W, bytes: &[u8]) -> EngineResult<()> {
        self.blocked(true);
        let result = self.wait(writer.append_boundary(self, bytes)).await;
        self.blocked(false);
        result
    }
    fn account_write(&self, engine: &mut Engine, len: usize, prefix: u64) -> EngineResult<()> {
        let added = (len as u64)
            .checked_add(prefix)
            .ok_or_else(|| fail(EngineErrorKind::TimeOverflow))?;
        engine.bytes = engine
            .bytes
            .checked_add(added)
            .ok_or_else(|| fail(EngineErrorKind::TimeOverflow))?;
        // The current part is always bounded by the checked total.
        engine.part_bytes += added;
        self.shared.inner.lock().unwrap().bytes_written = engine.bytes;
        Ok(())
    }
    async fn complete_output<T: Target>(
        &self,
        target: &mut T,
        writer: &mut T::Writer,
        engine: &mut Engine,
    ) -> EngineResult<()> {
        self.wait(writer.flush_boundary()).await?;
        let mut report = engine.output_report();
        self.wait(target.finish(writer, &mut report, true)).await?;
        engine.bytes = engine
            .bytes
            .checked_sub(engine.part_bytes)
            .and_then(|b| b.checked_add(report.media.bytes_written))
            .ok_or_else(|| fail(EngineErrorKind::TimeOverflow))?;
        self.record_output(&report, engine.bytes);
        engine.outputs.push_back(report.clone());
        engine.retain_history(self);
        self.emit(EngineEvent::Output(report))
    }
    fn record_output(&self, report: &EngineOutputReport, total: u64) {
        let mut state = self.shared.inner.lock().unwrap();
        state.bytes_written = total;
        state.completed.push_back(report.clone());
        while state.completed.len() > self.options.limits.history {
            state.completed.pop_front();
        }
    }
    async fn run<T: Target>(&self, target: &mut T) -> EngineResult<EngineMediaReport> {
        if (target.recoverable() && self.subtitle_sink.is_some() && !self.durable_subtitles())
            || (self.durable_subtitles() && !target.recoverable())
            || self.multi.as_ref().is_some_and(|s| {
                s.lock()
                    .unwrap()
                    .subtitles
                    .iter()
                    .any(|s| !s.config.embedded)
            }) && self.subtitle_sink.is_none()
        {
            return Err(fail(EngineErrorKind::InvalidOptions));
        }
        if self.recovery.is_some() && !target.recoverable() {
            return Err(fail(EngineErrorKind::InvalidOptions));
        }
        self.emit(EngineEvent::State(EngineState::Preparing))?;
        self.pause_boundary().await?;
        let prepared = if let Some(checkpoint) = &self.recovery {
            Engine::restore(self, &checkpoint.state).await
        } else {
            Engine::prepare(self).await.map(|engine| (engine, vec![]))
        };
        let (mut engine, staged) = match prepared {
            Ok(engine) => engine,
            Err(error) if error.kind() == EngineErrorKind::EmptyInput && !target.portable() => {
                let reason = {
                    let state = self.shared.inner.lock().unwrap();
                    if state.lanes.iter().any(|l| l.progress.accepted > 0) {
                        return Err(error);
                    }
                    state.reason.unwrap_or(EngineEndReason::Eof)
                };
                if self
                    .multi
                    .as_ref()
                    .is_some_and(|s| s.lock().unwrap().subtitle_usage().0 > 0)
                {
                    return Err(fail(EngineErrorKind::MissingSubtitleMapping));
                }
                self.finish_subtitle_sink().await?;
                let state = self.shared.inner.lock().unwrap();
                return Ok(EngineMediaReport {
                    aac_repairs: self.options.aac.enabled().then(Vec::new),
                    reason,
                    inputs: state.lanes.iter().map(|l| l.progress.clone()).collect(),
                    bytes: 0,
                    duration: zero(),
                    requested: self.options.range,
                    actual: None,
                    gaps: 0,
                    outputs: vec![],
                    mappings: vec![],
                    truncated: false,
                    peaks: state.peaks.clone(),
                    downloads: state.downloads,
                });
            }
            Err(error) => return Err(error),
        };
        // Cross-check checkpoint metadata before acquire is allowed to truncate
        // an uncommitted tail. A valid envelope alone cannot establish this.
        if let Some(checkpoint) = &self.recovery
            && (engine.output != checkpoint.output || engine.part_bytes != checkpoint.bytes)
        {
            return Err(fail(EngineErrorKind::ResumeCorruption));
        }
        if self.options.range.is_some() && self.recovery.is_none() {
            engine.seek(self).await?;
        }
        let request = |engine: &Engine| EngineOutputRequest {
            index: engine.output,
            all_tracks: self
                .multi
                .as_ref()
                .map(|s| {
                    s.lock()
                        .unwrap()
                        .tracks
                        .iter()
                        .filter(|t| t.output == engine.output)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default(),
            tracks: engine
                .tracks
                .iter()
                .map(|t| track_report(t, 0, 0))
                .collect(),
        };
        let (tracks, offsets) = engine.mux_tracks(self);
        self.wait(target.begin(self, &engine)).await?;
        let mut writer = self.wait(target.acquire(request(&engine))).await?;
        if self.recovery.is_some() {
            // Acquisition verified the output prefix and any sidecars. Publish all
            // re-admitted inputs atomically, without counting validation reads.
            let mut state = self.shared.inner.lock().unwrap();
            state.bytes_written = engine.bytes;
            for (lane, bytes) in state.lanes.iter_mut().zip(staged) {
                lane.progress.bytes = bytes;
            }
        }
        let mut mux = if let Some(checkpoint) = &self.recovery
            && checkpoint.bytes != 0
        {
            FragmentedMp4Muxer::new_with_sequence(tracks, checkpoint.sequence)
        } else {
            let mux = FragmentedMp4Muxer::new(tracks);
            let header = mux
                .write_header_with_offsets(&offsets)
                .map_err(output_error)?;
            self.write(&mut writer, &header).await?;
            self.account_write(&mut engine, header.len(), target.prefix_bytes())?;
            if target.portable() {
                self.wait(target.checkpoint(
                    &mut writer,
                    self,
                    &engine,
                    mux.next_sequence(),
                    false,
                ))
                .await?;
            }
            mux
        };
        let terminal = self.recovery.as_ref().is_some_and(|c| c.finalizing);
        while let Some((input, mut batch)) = if terminal {
            None
        } else {
            engine.next(self).await?
        } {
            if batch.descriptor.gap() {
                self.write(&mut writer, &[]).await?;
                engine.gaps += 1;
                self.emit(EngineEvent::Gap {
                    slot: batch.descriptor.slot().clone(),
                    duration: batch
                        .descriptor
                        .duration()
                        .media_time()
                        .map_err(media_error)?,
                    presentation_start: batch.shift,
                })?;
                self.commit(input, &batch.descriptor, batch.raw_len, engine.bytes)?;
                self.wait(target.checkpoint(
                    &mut writer,
                    self,
                    &engine,
                    mux.next_sequence(),
                    false,
                ))
                .await?;
                continue;
            }
            if batch.changed {
                if target.recoverable() {
                    // Persist replay and publication intent before publishing the old
                    // child. Then persist the next lease before creating its file.
                    engine.replay_front(input, batch);
                    self.wait(target.checkpoint(
                        &mut writer,
                        self,
                        &engine,
                        mux.next_sequence(),
                        true,
                    ))
                    .await?;
                    let mut old = engine.output_report();
                    self.wait(target.finish(&mut writer, &mut old, false))
                        .await?;
                    engine.bytes = engine
                        .bytes
                        .checked_sub(engine.part_bytes)
                        .and_then(|n| n.checked_add(old.media.bytes_written))
                        .ok_or_else(|| fail(EngineErrorKind::TimeOverflow))?;
                    self.record_output(&old, engine.bytes);
                    engine.outputs.push_back(old.clone());
                    engine.retain_history(self);
                    self.emit(EngineEvent::Output(old))?;
                    batch = engine.take_front(input);
                    engine.split(self, input, batch)?;
                    let (tracks, offsets) = engine.mux_tracks(self);
                    self.wait(target.checkpoint(&mut writer, self, &engine, 1, false))
                        .await?;
                    writer = self.wait(target.acquire(request(&engine))).await?;
                    mux = FragmentedMp4Muxer::new(tracks);
                    let header = mux
                        .write_header_with_offsets(&offsets)
                        .map_err(output_error)?;
                    self.write(&mut writer, &header).await?;
                    self.account_write(&mut engine, header.len(), target.prefix_bytes())?;
                    continue;
                }
                let previous = engine.output_report();
                engine.split(self, input, batch)?;
                let (tracks, offsets) = engine.mux_tracks(self);
                let next = self.wait(target.acquire(request(&engine))).await?;
                // Finish the old output only after acquisition of the new lease.
                let previous_bytes = previous.media.bytes_written;
                let mut old = previous;
                self.wait(writer.flush_boundary()).await?;
                self.wait(target.finish(&mut writer, &mut old, false))
                    .await?;
                engine.bytes = engine
                    .bytes
                    .checked_sub(previous_bytes)
                    .and_then(|b| b.checked_add(old.media.bytes_written))
                    .ok_or_else(|| fail(EngineErrorKind::TimeOverflow))?;
                self.record_output(&old, engine.bytes);
                engine.outputs.push_back(old.clone());
                engine.retain_history(self);
                self.emit(EngineEvent::Output(old))?;
                writer = next;
                mux = FragmentedMp4Muxer::new(tracks);
                let header = mux
                    .write_header_with_offsets(&offsets)
                    .map_err(output_error)?;
                self.write(&mut writer, &header).await?;
                self.account_write(&mut engine, header.len(), target.prefix_bytes())?;
                continue;
            }
            let mapping_count = engine.mappings.len();
            let mut grouped = engine.samples(self, input, &mut batch)?;
            engine.append_subtitles(self, input, &batch, &mut grouped)?;
            let fragment = if grouped.iter().any(|s| !s.is_empty()) {
                mux.write_fragment(&grouped).map_err(output_error)?
            } else {
                Vec::new()
            };
            drop(grouped);
            self.write(&mut writer, &fragment).await?;
            self.account_write(&mut engine, fragment.len(), 0)?;
            engine.segments += 1;
            for mapping in engine.mappings.iter().skip(mapping_count) {
                self.emit(EngineEvent::Mapping(mapping.clone()))?;
            }
            engine.retain_history(self);
            engine.budget(self)?;
            self.commit_subtitles().await?;
            self.commit(input, &batch.descriptor, batch.raw_len, engine.bytes)?;
            self.wait(target.checkpoint(&mut writer, self, &engine, mux.next_sequence(), false))
                .await?;
            if self
                .options
                .duration
                .is_some_and(|d| cmp(engine.duration, d).is_ok_and(|v| !v.is_lt()))
            {
                self.handle().drain(EngineEndReason::DurationLimit);
            }
        }
        engine.downloads.clear();
        self.handle().drain(EngineEndReason::Eof);
        if let Some(shared) = &self.multi {
            let (subtitles, end) = shared.lock().unwrap().drain_subtitles(
                engine.origin,
                engine.output,
                self.options.range,
                &self.options.limits,
            )?;
            if subtitles.iter().any(|s| !s.is_empty()) {
                let mut grouped = vec![vec![]; engine.tracks.len()];
                grouped.extend(subtitles);
                let fragment = mux.write_fragment(&grouped).map_err(output_error)?;
                self.write(&mut writer, &fragment).await?;
                self.account_write(&mut engine, fragment.len(), 0)?;
            }
            engine.duration = max(engine.duration, end)?;
        }
        self.commit_subtitles().await?;
        self.finish_subtitle_sink().await?;
        self.state(EngineState::Finalizing)?;
        if !(terminal && target.portable()) {
            self.wait(target.checkpoint(&mut writer, self, &engine, mux.next_sequence(), false))
                .await?;
        }
        // Validate fallible timeline arithmetic before a native publication boundary.
        let _ = engine.report(self)?;
        self.complete_output(target, &mut writer, &mut engine)
            .await?;
        engine.report(self)
    }
}

struct MemoryWriter {
    bytes: Vec<u8>,
    capacity: usize,
}
impl AsyncWrite for MemoryWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        if bytes.len() > self.capacity - self.bytes.len() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "continuous output capacity exceeded",
            )));
        }
        self.bytes.extend_from_slice(bytes);
        Poll::Ready(Ok(bytes.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::Error::other("caller owns shutdown")))
    }
}
struct MemoryTarget {
    writer: Option<MemoryWriter>,
    format: OutputFormat,
    result: Option<Vec<u8>>,
    signal: Arc<Signal>,
}
impl Target for MemoryTarget {
    type Writer = MemoryWriter;
    fn acquire<'a>(
        &'a mut self,
        _: EngineOutputRequest,
    ) -> Pin<Box<dyn Future<Output = EngineResult<Self::Writer>> + 'a>> {
        Box::pin(async {
            self.writer
                .take()
                .ok_or_else(|| fail(EngineErrorKind::InvalidOptions))
        })
    }
    fn finish<'a>(
        &'a mut self,
        writer: &'a mut Self::Writer,
        report: &'a mut EngineOutputReport,
        _final_output: bool,
    ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
        Box::pin(async move {
            report.collected_bytes = writer.bytes.len() as u64;
            if self.format == OutputFormat::Mp4 {
                report.classic_index_samples = report
                    .media
                    .tracks
                    .iter()
                    .map(|t| t.sample_count as u64)
                    .sum();
                let check = || {
                    if self.signal.is_cancelled() {
                        Err(Error::Cancelled)
                    } else {
                        Ok(())
                    }
                };
                let (bytes, tracks, samples) =
                    crate::isobmff::classic_bytes(&writer.bytes, &check).map_err(output_error)?;
                report.classic_index_samples = samples as u64;
                if bytes.len() > writer.capacity {
                    return Err(fail(EngineErrorKind::BudgetExceeded));
                }
                writer.bytes = bytes;
                report.media.tracks = tracks;
                report.media.bytes_written = writer.bytes.len() as u64;
            }
            self.result = Some(std::mem::take(&mut writer.bytes));
            Ok(())
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::*;
    struct Lease {
        file: Option<tokio::fs::File>,
        temp: TemporaryFile,
        target: std::path::PathBuf,
    }
    impl AsyncWrite for Lease {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(self.file.as_mut().expect("active output file")).poll_write(cx, bytes)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(self.file.as_mut().expect("active output file")).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(self.file.as_mut().expect("active output file")).poll_shutdown(cx)
        }
    }
    struct Files<'a, P> {
        provider: &'a mut P,
        options: FileOutputOptions,
        shared: Arc<Shared>,
    }
    impl<P: EngineFileProvider> Target for Files<'_, P> {
        fn prefix_bytes(&self) -> u64 {
            if self.options.format != OutputFormat::FragmentedMp4
                && self.options.finalization == FileFinalizationStrategy::InPlace
            {
                u64::from(self.options.header_reserve)
            } else {
                0
            }
        }
        type Writer = Lease;
        fn acquire<'a>(
            &'a mut self,
            request: EngineOutputRequest,
        ) -> Pin<Box<dyn Future<Output = EngineResult<Self::Writer>> + 'a>> {
            Box::pin(async move {
                let reserve = self.prefix_bytes();
                if reserve > 0 && reserve < 8 {
                    return Err(fail(EngineErrorKind::InvalidOptions));
                }
                let target = self.provider.acquire(request).await?;
                // Do not overwrite an earlier split or an existing consumer file.
                if tokio::fs::try_exists(&target)
                    .await
                    .map_err(|e| output_error(e.into()))?
                {
                    return Err(fail(EngineErrorKind::Output));
                }
                let (temp, mut file) = temporary_file(&target).map_err(output_error)?;
                if reserve > 0 {
                    use std::io::{Seek, SeekFrom, Write};
                    file.write_all(&(reserve as u32).to_be_bytes())
                        .map_err(|e| output_error(e.into()))?;
                    file.write_all(b"free")
                        .map_err(|e| output_error(e.into()))?;
                    file.set_len(reserve).map_err(|e| output_error(e.into()))?;
                    file.seek(SeekFrom::Start(reserve))
                        .map_err(|e| output_error(e.into()))?;
                }
                Ok(Lease {
                    file: Some(tokio::fs::File::from_std(file)),
                    temp,
                    target,
                })
            })
        }
        fn finish<'a>(
            &'a mut self,
            writer: &'a mut Self::Writer,
            report: &'a mut EngineOutputReport,
            _final_output: bool,
        ) -> Pin<Box<dyn Future<Output = EngineResult<()>> + 'a>> {
            Box::pin(async move {
                writer
                    .file
                    .as_mut()
                    .expect("active output file")
                    .flush()
                    .await
                    .map_err(|e| output_error(e.into()))?;
                // Release the original file before removing/replacing its temporary
                // pathname (required for cleanup on Windows).
                drop(writer.file.take());
                if self.options.format != OutputFormat::FragmentedMp4 {
                    report.classic_index_samples = report
                        .media
                        .tracks
                        .iter()
                        .map(|t| t.sample_count as u64)
                        .sum();
                    // The worker owns cleanup even if the awaiting future is dropped.
                    let source_temp = std::mem::replace(
                        &mut writer.temp,
                        TemporaryFile(std::path::PathBuf::new()),
                    );
                    let strategy = self.options.finalization;
                    let reserve = self.prefix_bytes();
                    let destination = writer.target.clone();
                    let signal = self.shared.signal.clone();
                    let (temp, bytes, tracks, sample_count) =
                        tokio::task::spawn_blocking(move || -> EngineResult<_> {
                            let check = || {
                                if signal.is_cancelled() {
                                    Err(Error::Cancelled)
                                } else {
                                    Ok(())
                                }
                            };
                            check().map_err(media_error)?;
                            let mut input = std::fs::OpenOptions::new()
                                .read(true)
                                .write(strategy == FileFinalizationStrategy::InPlace)
                                .open(&source_temp.0)
                                .map_err(|e| output_error(e.into()))?;
                            let size = input.metadata().map_err(|e| output_error(e.into()))?.len();
                            let scan = crate::isobmff::scan_file(
                                &mut crate::mp4::ReservedReader::new(&mut input, reserve),
                                size.checked_sub(reserve)
                                    .ok_or_else(|| fail(EngineErrorKind::Output))?,
                                true,
                                false,
                                &check,
                            )
                            .map_err(media_error)?;
                            let sample_count = scan.sample_counts.iter().sum::<usize>();
                            let tracks =
                                crate::isobmff::file_tracks(&scan.init).map_err(media_error)?;
                            let mux = Mp4Muxer::from_fragments(tracks, scan.samples);
                            let (temp, bytes, reports) = match strategy {
                                FileFinalizationStrategy::InPlace => {
                                    let (bytes, reports) = mux
                                        .finalize_in_place(
                                            &mut input, &scan.init, size, reserve, &check,
                                        )
                                        .map_err(output_error)?;
                                    drop(input);
                                    (source_temp, bytes, reports)
                                }
                                FileFinalizationStrategy::Copy => {
                                    let (temp, mut output) =
                                        temporary_file(&destination).map_err(output_error)?;
                                    let (bytes, reports) = mux
                                        .write_file(&mut input, &mut output, &check)
                                        .map_err(output_error)?;
                                    std::io::Write::flush(&mut output)
                                        .map_err(|e| output_error(e.into()))?;
                                    (temp, bytes, reports)
                                }
                            };
                            check().map_err(media_error)?;
                            Ok((temp, bytes, reports, sample_count))
                        })
                        .await
                        .map_err(|_| fail(EngineErrorKind::Output))??;
                    writer.temp = temp;
                    report.media.bytes_written = bytes;
                    report.media.tracks = tracks;
                    report.classic_index_samples = sample_count as u64;
                }
                // Cancellation and final publication share one linearization lock.
                let mut state = self.shared.inner.lock().unwrap();
                if self.shared.signal.is_cancelled() {
                    return Err(fail(EngineErrorKind::Cancelled));
                }
                // A no-clobber publication boundary also prevents repeated split paths.
                std::fs::hard_link(&writer.temp.0, &writer.target)
                    .map_err(|e| output_error(e.into()))?;
                if _final_output {
                    state.state = EngineState::Completed;
                }
                Ok(())
            })
        }
    }
    impl SessionCore {
        pub async fn write_to_file(
            self,
            path: impl AsRef<Path>,
            options: FileOutputOptions,
        ) -> EngineResult<EngineMediaReport> {
            struct OnePath(Option<std::path::PathBuf>);
            impl EngineFileProvider for OnePath {
                fn acquire<'a>(
                    &'a mut self,
                    _: EngineOutputRequest,
                ) -> Pin<Box<dyn Future<Output = EngineResult<std::path::PathBuf>> + 'a>>
                {
                    Box::pin(async {
                        self.0
                            .take()
                            .ok_or_else(|| fail(EngineErrorKind::InvalidOptions))
                    })
                }
            }
            if self.options.changes == TimelineChangePolicy::Split
                || self.options.missing == MissingSegmentPolicy::Split
            {
                return self.finish(Err(fail(EngineErrorKind::InvalidOptions)));
            }
            self.write_to_files(&mut OnePath(Some(path.as_ref().to_path_buf())), options)
                .await
        }
        pub async fn write_to_files<P: EngineFileProvider>(
            self,
            provider: &mut P,
            options: FileOutputOptions,
        ) -> EngineResult<EngineMediaReport> {
            let result = self
                .run(&mut Files {
                    provider,
                    options,
                    shared: self.shared.clone(),
                })
                .await;
            self.finish(result)
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "recovery_output.rs"]
mod recovery_output;

#[path = "portable_output.rs"]
mod portable_output;
