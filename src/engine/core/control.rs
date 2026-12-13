use super::*;
use crate::playlist::reconcile::{Declarations, metadata_bytes};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

pub(super) struct LaneState {
    pub id: InputId,
    pub queue: VecDeque<SegmentDescriptor>,
    pub history: VecDeque<SegmentDescriptor>,
    pub generation: Option<u64>,
    pub revision: Option<u64>,
    pub media_sequence: Option<u64>,
    pub last: Option<u64>,
    pub outstanding: usize,
    pub ended: bool,
    pub restart: Option<u64>,
    pub progress: EngineInputProgress,
}
impl LaneState {
    pub fn new(id: InputId) -> Self {
        Self {
            progress: EngineInputProgress {
                bytes: SessionBytes::default(),
                input: id.clone(),
                discovered: 0,
                accepted: 0,
                downloaded: 0,
                decrypted: 0,
                committed: 0,
                watermark: None,
            },
            id,
            queue: VecDeque::new(),
            history: VecDeque::new(),
            generation: None,
            revision: None,
            media_sequence: None,
            last: None,
            outstanding: 0,
            ended: false,
            restart: None,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowActivity {
    Idle,
    Reading,
    Closed,
}

pub(super) struct State {
    pub lanes: Vec<LaneState>,
    pub global_history: bool,
    pub portable: bool,
    pub state: EngineState,
    pub reason: Option<EngineEndReason>,
    pub paused: bool,
    pub blocked: bool,
    pub checkpointing: bool,
    pub queued: usize,
    pub metadata: usize,
    pub peaks: EnginePeaks,
    pub window: DownloadWindow,
    pub window_revision: u64,
    pub window_activity: WindowActivity,
    pub downloads: EngineDownloadStats,
    pub bytes_written: u64,
    pub completed: VecDeque<EngineOutputReport>,
    // Publication wins cancellation, but a fallible checkpoint callback still
    // determines the terminal result. Do not expose Completed before it returns.
    pub published: bool,
}
impl State {
    fn window_status(&self) -> DownloadWindowStatus {
        let stats = self.downloads;
        DownloadWindowStatus {
            target: self.window,
            revision: self.window_revision,
            over_target: stats.in_flight + stats.ready > self.window.concurrency()
                || stats.reserved_bytes > self.window.buffer_bytes(),
        }
    }
}
pub(super) struct Shared {
    pub inner: std::sync::Mutex<State>,
    pub signal: Arc<Signal>,
    pub options: EngineOptions,
}
#[derive(Debug)]
pub(super) struct Signal {
    cancelled: AtomicBool,
    // One writer consumes this hint. The target and reservations remain
    // authoritative under Shared::inner, including after coalesced updates.
    pub refill: AtomicBool,
    pub changed: tokio::sync::watch::Sender<()>,
}
impl Signal {
    pub fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            refill: AtomicBool::new(false),
            changed: tokio::sync::watch::channel(()).0,
        }
    }
    pub fn wake(&self) {
        self.changed.send_replace(());
    }
    pub fn mark_cancelled(&self) {
        self.cancelled.store(true, AtomicOrdering::Release);
    }
}
impl CancelToken for Signal {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(AtomicOrdering::Acquire)
    }
    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let mut wake = self.changed.subscribe();
            while !self.is_cancelled() {
                if wake.changed().await.is_err() {
                    break;
                }
            }
        })
    }
}
/// A clonable admission/control endpoint; it never owns or closes a sink.
#[derive(Clone)]
pub(crate) struct ControlHandle {
    pub(super) shared: Arc<Shared>,
}
impl ControlHandle {
    pub fn state(&self) -> EngineState {
        self.shared.inner.lock().unwrap().state
    }
    pub fn set_download_window(
        &self,
        target: DownloadWindow,
    ) -> EngineResult<DownloadWindowStatus> {
        let mut state = self.shared.inner.lock().unwrap();
        if state.window_activity == WindowActivity::Closed
            || state.reason.is_some()
            || self.shared.signal.is_cancelled()
            || !matches!(
                state.state,
                EngineState::Preparing | EngineState::Running | EngineState::Paused
            )
        {
            return Err(fail(EngineErrorKind::Closed));
        }
        target.validate(&self.shared.options.resources)?;
        let old = state.window;
        if old == target {
            return Ok(state.window_status());
        }
        state.window_revision = state
            .window_revision
            .checked_add(1)
            .ok_or_else(|| fail(EngineErrorKind::TimeOverflow))?;
        state.window = target;
        let status = state.window_status();
        let grew =
            target.concurrency() > old.concurrency() || target.buffer_bytes() > old.buffer_bytes();
        let can_refill = grew
            && state.window_activity == WindowActivity::Reading
            && state.downloads.in_flight + state.downloads.ready < target.concurrency()
            && state.downloads.reserved_bytes < target.buffer_bytes();
        // Preserve a hint while paused. Resume supplies the wake in that case.
        let signal = &self.shared.signal;
        let requested = can_refill && !signal.refill.swap(true, AtomicOrdering::Release);
        let wake = requested && !state.paused && !state.blocked;
        drop(state);
        if wake {
            // SessionCore::wait subscribes before polling the load. Its existing
            // notification also covers a resize from inside Source::poll.
            signal.wake();
        }
        Ok(status)
    }
    pub fn metrics(&self) -> EngineMetrics {
        let state = self.shared.inner.lock().unwrap();
        EngineMetrics {
            inputs: state.lanes.iter().map(|l| l.progress.clone()).collect(),
            download_window: state.window_status(),
            downloads: state.downloads,
            bytes_written: state.bytes_written,
        }
    }
    pub fn progress(&self) -> Vec<EngineInputProgress> {
        self.metrics().inputs
    }
    pub fn accept_snapshot(
        &self,
        input: &InputId,
        snapshot: &PlaylistSnapshot,
    ) -> EngineResult<SnapshotAcceptance> {
        snapshot
            .validate_engine(self.shared.options.resources.experimental_gcm())
            .map_err(|_| fail(EngineErrorKind::UnsupportedPlaylist))?;
        if snapshot.context().input_id() != input {
            return Err(fail(EngineErrorKind::UnknownInput));
        }
        if self.shared.options.mode == EngineMode::Vod
            && (!snapshot.end_list()
                || snapshot.playlist_type() == Some(&crate::playlist::PlaylistType::Event))
        {
            return Err(fail(EngineErrorKind::UnsupportedPlaylist));
        }
        let mut state = self.shared.inner.lock().unwrap();
        if self.shared.signal.is_cancelled() {
            return Err(fail(EngineErrorKind::Cancelled));
        }
        if state.reason.is_some() || state.state.terminal() {
            return Err(fail(EngineErrorKind::Closed));
        }
        let index = state
            .lanes
            .iter()
            .position(|l| &l.id == input)
            .ok_or_else(|| fail(EngineErrorKind::UnknownInput))?;
        let lane = &state.lanes[index];
        let generation = snapshot.context().generation();
        let restarting = lane.restart == Some(generation);
        if restarting && lane.outstanding != 0 {
            return Err(fail(EngineErrorKind::WouldBlock));
        }
        if !restarting && lane.generation.is_some_and(|g| g != generation) {
            return Err(fail(EngineErrorKind::GenerationMismatch));
        }
        if lane.ended && !restarting {
            return Err(fail(EngineErrorKind::Closed));
        }
        let revision = snapshot.context().revision();
        if !restarting
            && (lane.revision.is_some_and(|r| revision < r)
                || lane
                    .media_sequence
                    .is_some_and(|s| snapshot.media_sequence() < s))
        {
            return Err(fail(EngineErrorKind::RevisionRollback));
        }
        let last = if restarting { None } else { lane.last };
        let limits = &self.shared.options.limits;
        let mut declarations = Declarations::default();
        let mut overlap = false;
        let mut added = Vec::new();
        let mut bytes = 0usize;
        let mut duplicates = 0usize;
        // Check all retained overlap before canonicalizing any new declarations.
        for segment in snapshot.segments() {
            if !restarting
                && let Some(old) = lane
                    .history
                    .iter()
                    .chain(lane.queue.iter())
                    .find(|s| s.slot().sequence() == segment.slot().sequence())
            {
                overlap = true;
                if !declarations.observe(segment, old) {
                    return Err(at(EngineErrorKind::InputRewrite, segment));
                }
            }
            if last.is_some_and(|n| segment.slot().sequence() <= n) {
                duplicates += 1;
                continue;
            }
            bytes = bytes
                .checked_add(metadata_bytes(segment))
                .ok_or_else(|| fail(EngineErrorKind::QueueLimit))?;
            if added.len() >= limits.descriptors || bytes > limits.metadata {
                return Err(fail(EngineErrorKind::QueueLimit));
            }
            added.push(segment.clone());
        }
        if lane.revision == Some(revision)
            && !restarting
            && (!added.is_empty() || lane.media_sequence != Some(snapshot.media_sequence()))
        {
            return Err(fail(EngineErrorKind::InputRewrite));
        }
        if let (Some(last), Some(first)) = (last, added.first()) {
            if last.checked_add(1) != Some(first.slot().sequence()) {
                // Missing unannounced slots have no reliable duration: caller must
                // submit a restart/anchor rather than inventing a time gap.
                return Err(at(EngineErrorKind::MissingSegment, first));
            }
            if !overlap && (!first.keys().is_clear() || first.map().is_some()) {
                return Err(at(EngineErrorKind::NeedsReconciliation, first));
            }
        }
        for segment in &mut added {
            declarations.apply(segment);
        }
        if state.blocked
            || state.checkpointing
            || state.paused
            || state.queued + added.len() > limits.descriptors
            || state.metadata + bytes > limits.metadata
        {
            return Err(fail(EngineErrorKind::WouldBlock));
        }
        let accepted = added.len();
        let lane = &mut state.lanes[index];
        if restarting {
            lane.history.clear();
            lane.last = None;
            lane.ended = false;
            lane.restart = None;
        }
        lane.generation = Some(generation);
        lane.revision = Some(revision);
        lane.media_sequence = Some(snapshot.media_sequence());
        lane.progress.discovered = lane
            .progress
            .discovered
            .checked_add(accepted as u64)
            .ok_or_else(|| fail(EngineErrorKind::TimeOverflow))?;
        lane.progress.accepted = lane.progress.discovered;
        for segment in added {
            lane.last = Some(segment.slot().sequence());
            lane.history.push_back(segment.clone());
            lane.queue.push_back(segment);
            lane.outstanding += 1;
        }
        // Both a count and a byte bound apply to retained authentication metadata.
        while lane.history.len() > limits.history
            || lane.history.iter().map(metadata_bytes).sum::<usize>() > limits.metadata
        {
            lane.history.pop_front();
        }
        lane.ended = snapshot.end_list();
        if state.global_history {
            while state.lanes.iter().map(|l| l.history.len()).sum::<usize>() > limits.history
                || state
                    .lanes
                    .iter()
                    .flat_map(|l| &l.history)
                    .map(metadata_bytes)
                    .sum::<usize>()
                    > limits.metadata
            {
                let lane = state
                    .lanes
                    .iter_mut()
                    .max_by_key(|l| l.history.len())
                    .unwrap();
                lane.history.pop_front();
            }
        }
        state.queued += accepted;
        state.metadata += bytes;
        state.peaks.queued = state.peaks.queued.max(state.queued);
        state.peaks.metadata = state.peaks.metadata.max(state.metadata);
        drop(state);
        self.shared.signal.wake();
        Ok(SnapshotAcceptance {
            accepted,
            duplicates,
        })
    }
    /// Retry an entire snapshot only when state changes, without a capacity race
    /// or busy loop when the available capacity is smaller than this update.
    pub async fn accept_when_ready(
        &self,
        input: &InputId,
        snapshot: &PlaylistSnapshot,
    ) -> EngineResult<SnapshotAcceptance> {
        let mut wake = self.shared.signal.changed.subscribe();
        loop {
            match self.accept_snapshot(input, snapshot) {
                Err(error) if error.kind() == EngineErrorKind::WouldBlock => {
                    let _ = wake.changed().await;
                }
                result => return result,
            }
        }
    }
    /// Wait for an admission opportunity, then retry the entire snapshot.
    /// The snapshot's exact incremental size is checked atomically by acceptance.
    pub async fn wait_capacity(&self) -> EngineResult<()> {
        let mut wake = self.shared.signal.changed.subscribe();
        loop {
            {
                let state = self.shared.inner.lock().unwrap();
                if self.shared.signal.is_cancelled() {
                    return Err(fail(EngineErrorKind::Cancelled));
                }
                if state.reason.is_some() || state.state.terminal() {
                    return Err(fail(EngineErrorKind::Closed));
                }
                if !state.blocked
                    && !state.checkpointing
                    && !state.paused
                    && state.queued < self.shared.options.limits.descriptors
                    && state.metadata < self.shared.options.limits.metadata
                {
                    return Ok(());
                }
            }
            let _ = wake.changed().await;
        }
    }
    /// End only one input. Already accepted descriptors are still drained.
    pub fn end_input(&self, input: &InputId) -> EngineResult<()> {
        let mut state = self.shared.inner.lock().unwrap();
        if state.state.terminal() || state.reason.is_some() {
            return Err(fail(EngineErrorKind::Closed));
        }
        let lane = state
            .lanes
            .iter_mut()
            .find(|l| &l.id == input)
            .ok_or_else(|| fail(EngineErrorKind::UnknownInput))?;
        lane.ended = true;
        lane.restart = None;
        drop(state);
        self.shared.signal.wake();
        Ok(())
    }
    /// Seal the old generation. New-generation acceptance waits for its committed drain.
    pub fn restart(&self, input: &InputId, generation: u64) -> EngineResult<()> {
        let mut state = self.shared.inner.lock().unwrap();
        if state.state.terminal() || state.reason.is_some() || state.portable {
            return Err(fail(EngineErrorKind::Closed));
        }
        let lane = state
            .lanes
            .iter_mut()
            .find(|l| &l.id == input)
            .ok_or_else(|| fail(EngineErrorKind::UnknownInput))?;
        if lane.generation.is_none_or(|old| generation <= old) {
            return Err(fail(EngineErrorKind::GenerationMismatch));
        }
        lane.restart = Some(generation);
        lane.ended = true;
        drop(state);
        self.shared.signal.wake();
        Ok(())
    }
    pub fn stop(&self) {
        self.drain(EngineEndReason::Stop);
    }
    pub(super) fn drain(&self, reason: EngineEndReason) {
        let mut state = self.shared.inner.lock().unwrap();
        if !state.state.terminal() && !state.published && state.reason.is_none() {
            state.reason = Some(reason);
            state.paused = false;
            state.state = EngineState::Draining;
            for lane in &mut state.lanes {
                lane.ended = true;
                lane.restart = None;
            }
        }
        drop(state);
        self.shared.signal.wake();
    }
    pub fn cancel(&self) {
        let state = self.shared.inner.lock().unwrap();
        if !state.state.terminal() && !state.published {
            self.shared.signal.mark_cancelled();
        }
        drop(state);
        self.shared.signal.wake();
    }
    pub fn pause(&self) -> EngineResult<()> {
        if self.shared.options.mode != EngineMode::Vod {
            return Err(fail(EngineErrorKind::PauseUnsupported));
        }
        let mut state = self.shared.inner.lock().unwrap();
        if state.state.terminal() || state.reason.is_some() {
            return Err(fail(EngineErrorKind::Closed));
        }
        state.paused = true;
        drop(state);
        self.shared.signal.wake();
        Ok(())
    }
    pub fn resume(&self) -> EngineResult<()> {
        let mut state = self.shared.inner.lock().unwrap();
        if state.state.terminal() || state.reason.is_some() {
            return Err(fail(EngineErrorKind::Closed));
        }
        state.paused = false;
        drop(state);
        self.shared.signal.wake();
        Ok(())
    }
    pub async fn wait_paused(&self) -> EngineResult<()> {
        let mut wake = self.shared.signal.changed.subscribe();
        loop {
            match self.state() {
                EngineState::Paused => return Ok(()),
                s if s.terminal() || s == EngineState::Draining => {
                    return Err(fail(EngineErrorKind::Closed));
                }
                _ => {}
            }
            if self.shared.signal.is_cancelled() {
                return Err(fail(EngineErrorKind::Cancelled));
            }
            let _ = wake.changed().await;
        }
    }
}
