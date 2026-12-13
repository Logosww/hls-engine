use super::*;

pub type EngineResult<T> = std::result::Result<T, EngineError>;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum EngineErrorKind {
    AuthenticationFailed,
    ResumeConflict,
    ResumeCorruption,
    ReplayRequired,
    InvalidSubtitle,
    SubtitleOutput,
    UnsupportedSubtitleProfile,
    MissingSubtitleMapping,
    InvalidOptions,
    UnknownInput,
    UnsupportedPlaylist,
    InputRewrite,
    RevisionRollback,
    GenerationMismatch,
    NeedsReconciliation,
    MissingSegment,
    QueueLimit,
    WouldBlock,
    Closed,
    PauseUnsupported,
    Resource,
    Media,
    TimelineAmbiguous,
    /// Strict rejected a recognized MPEG-TS AAC-LC timestamp overlap.
    AacTimestampOverlap,
    AacTimestampRepairLimitExceeded,
    MissingRandomAccess,
    MissingTailDuration,
    ConfigurationChanged,
    BudgetExceeded,
    SkewTimeout,
    Output,
    Cancelled,
    TimeOverflow,
    EmptyInput,
}
/// Structured causes retain their typed diagnostics and redacted Display policy.
#[non_exhaustive]
pub enum EngineCause<'a> {
    Resource(&'a ResourceError),
    Sample(&'a crate::crypto::sample::SampleError),
    Media(&'a Error),
}
impl std::fmt::Debug for EngineCause<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Resource(e) => f.debug_tuple("Resource").field(e).finish(),
            Self::Sample(e) => f.debug_tuple("Sample").field(e).finish(),
            Self::Media(_) => f.write_str("Media([REDACTED])"),
        }
    }
}
/// Redacted diagnostics. Inspect typed causes explicitly; they are never formatted here.
pub struct EngineError {
    pub(super) kind: EngineErrorKind,
    pub(super) store: Option<(StoreStage, StoreError)>,
    pub(super) slot: Option<SegmentSlot>,
    pub(super) resource: Option<Box<ResourceError>>,
    pub(super) sample: Option<Box<crate::crypto::sample::SampleError>>,
    pub(super) cause: Option<Box<Error>>,
    pub(super) aac: Option<Box<AacTimestampRepairError>>,
    pub(super) aac_overlap: Option<Box<AacTimestampOverlapError>>,
    pub(super) completed: Vec<EngineOutputReport>,
}
impl EngineError {
    /// Redacted host failure. A Completed commit failure follows successful sealing.
    pub fn store_error(&self) -> Option<(StoreStage, StoreError)> {
        self.store
    }
    /// Diagnostic for `AacTimestampOverlap`; absent on unrelated timeline errors.
    pub fn aac_overlap_error(&self) -> Option<&AacTimestampOverlapError> {
        self.aac_overlap.as_deref()
    }
    pub fn aac_timestamp_error(&self) -> Option<&AacTimestampRepairError> {
        self.aac.as_deref()
    }
    /// Report a host sink acquisition or write failure without exposing it in Display.
    pub fn output(cause: crate::Error) -> Self {
        output_error(cause)
    }
    pub fn completed_outputs(&self) -> &[EngineOutputReport] {
        &self.completed
    }
    pub fn kind(&self) -> EngineErrorKind {
        self.kind
    }
    pub fn slot(&self) -> Option<&SegmentSlot> {
        self.slot
            .as_ref()
            .or_else(|| self.resource().map(|r| r.slot()))
    }
    pub fn resource(&self) -> Option<&crate::crypto::key::KeyResource> {
        self.resource
            .as_ref()
            .and_then(|e| e.resource())
            .or_else(|| self.sample.as_ref().map(|e| e.resource()))
    }
    pub fn input_id(&self) -> Option<&InputId> {
        self.slot().map(|s| s.input_id())
    }
    pub fn generation(&self) -> Option<u64> {
        self.slot().map(|s| s.generation())
    }
    pub fn epoch(&self) -> Option<u64> {
        self.slot().map(|s| s.epoch())
    }
    /// Track ID in the encoded input resource, when supplied by sample decryption.
    pub fn source_track_id(&self) -> Option<u32> {
        self.sample.as_ref().and_then(|e| e.track_id())
    }
    pub fn sample_index(&self) -> Option<usize> {
        self.sample.as_ref().and_then(|e| e.sample_index())
    }
    pub fn cause(&self) -> Option<EngineCause<'_>> {
        self.resource
            .as_deref()
            .map(EngineCause::Resource)
            .or_else(|| self.sample.as_deref().map(EngineCause::Sample))
            .or_else(|| self.cause.as_deref().map(EngineCause::Media))
    }
    pub fn resource_error(&self) -> Option<&ResourceError> {
        self.resource.as_deref()
    }
    pub fn sample_error(&self) -> Option<&crate::crypto::sample::SampleError> {
        self.sample.as_deref()
    }
    pub fn raw_cause(&self) -> Option<&Error> {
        self.cause.as_deref()
    }
}
impl std::fmt::Debug for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineError")
            .field("kind", &self.kind)
            .field("store", &self.store)
            .field("slot", &self.slot)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "continuous session {:?}", self.kind)
    }
}
impl std::error::Error for EngineError {}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EngineState {
    Preparing,
    Running,
    Paused,
    Draining,
    Finalizing,
    Completed,
    Failed,
    Cancelled,
}
impl EngineState {
    pub(super) fn terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EngineEndReason {
    Eof,
    Stop,
    DurationLimit,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineMode {
    Vod,
    Open,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingSegmentPolicy {
    Fail,
    Skip,
    Split,
}
/// Host-provided timer, including a JS Promise on WASM. No core timer is required.
#[cfg(not(target_arch = "wasm32"))]
pub trait EngineWait: Send + Sync {
    fn wait(&self, duration: std::time::Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}
#[cfg(target_arch = "wasm32")]
pub trait EngineWait {
    fn wait(&self, duration: std::time::Duration) -> Pin<Box<dyn Future<Output = ()> + '_>>;
}
#[cfg(not(target_arch = "wasm32"))]
pub type EngineEventCallback = dyn Fn(EngineEvent) + Send + Sync;
#[cfg(target_arch = "wasm32")]
pub type EngineEventCallback = dyn Fn(EngineEvent);

/// All limits are per operation. Caller snapshots, output collectors and classic
/// finalization indexes are separate costs, not a process RSS guarantee.
#[derive(Debug, Clone)]
pub struct EngineLimits {
    pub(super) download_bytes: u64,
    pub(super) descriptors: usize,
    pub(super) metadata: usize,
    pub(super) history: usize,
    pub(super) samples: usize,
    pub(super) sample_bytes: usize,
    pub(super) probe: usize,
    pub(super) skew: MediaTime,
}
impl Default for EngineLimits {
    fn default() -> Self {
        Self {
            download_bytes: 64 * 1024 * 1024,
            descriptors: 128,
            metadata: 4 * 1024 * 1024,
            history: 128,
            samples: 65_536,
            sample_bytes: 64 * 1024 * 1024,
            probe: 2,
            skew: MediaTime {
                ticks: 30,
                timescale: 1,
            },
        }
    }
}
impl EngineLimits {
    /// Initial reservation budget across pending and ready media downloads.
    pub fn download_buffer_bytes(&self) -> u64 {
        self.download_bytes
    }
    pub fn with_download_buffer_bytes(mut self, bytes: u64) -> Self {
        self.download_bytes = bytes;
        self
    }

    pub fn queued_descriptors(&self) -> usize {
        self.descriptors
    }
    pub fn queued_metadata_bytes(&self) -> usize {
        self.metadata
    }
    pub fn history_entries(&self) -> usize {
        self.history
    }
    pub fn samples(&self) -> usize {
        self.samples
    }
    pub fn sample_bytes(&self) -> usize {
        self.sample_bytes
    }
    pub fn probe_segments(&self) -> usize {
        self.probe
    }
    pub fn max_skew(&self) -> MediaTime {
        self.skew
    }

    pub fn with_queue(mut self, descriptors: usize, metadata_bytes: usize) -> Self {
        self.descriptors = descriptors;
        self.metadata = metadata_bytes;
        self
    }
    pub fn with_history(mut self, entries: usize) -> Self {
        self.history = entries;
        self
    }
    pub fn with_samples(mut self, samples: usize, bytes: usize) -> Self {
        self.samples = samples;
        self.sample_bytes = bytes;
        self
    }
    pub fn with_probe_segments(mut self, segments: usize) -> Self {
        self.probe = segments;
        self
    }
    pub fn with_max_skew(mut self, skew: MediaTime) -> Self {
        self.skew = skew;
        self
    }
}
#[derive(Clone)]
pub struct EngineOptions {
    pub(super) download_concurrency: usize,
    pub(super) aac: AacTimestampPolicy,
    pub(super) mode: EngineMode,
    pub(super) limits: EngineLimits,
    pub(super) resources: ResourceOptions,
    pub(super) missing: MissingSegmentPolicy,
    pub(super) gaps: GapPolicy,
    pub(super) changes: TimelineChangePolicy,
    pub(super) tail: TailDurationPolicy,
    pub(super) duration: Option<MediaTime>,
    pub(super) range: Option<PresentationRange>,
    pub(super) anchors: Vec<EngineAnchor>,
    pub(super) waiter: Option<Arc<dyn EngineWait>>,
    pub(super) timeout: std::time::Duration,
    pub(super) event: Option<Arc<EngineEventCallback>>,
}
impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            download_concurrency: 4,
            aac: AacTimestampPolicy::Strict,
            mode: EngineMode::Open,
            limits: EngineLimits::default(),
            resources: ResourceOptions::default(),
            missing: MissingSegmentPolicy::Fail,
            gaps: GapPolicy::Preserve,
            changes: TimelineChangePolicy::Fail,
            tail: TailDurationPolicy::RequireEvidence,
            duration: None,
            range: None,
            anchors: vec![],
            waiter: None,
            timeout: std::time::Duration::from_secs(30),
            event: None,
        }
    }
}
impl EngineOptions {
    /// Initial admission limit for in-flight plus ready media downloads.
    /// Defaults to four. The download byte budget can reduce effective concurrency.
    pub fn with_download_concurrency(mut self, concurrency: usize) -> Self {
        self.download_concurrency = concurrency;
        self
    }
    pub fn download_concurrency(&self) -> usize {
        self.download_concurrency
    }

    pub fn with_aac_timestamp_policy(mut self, policy: AacTimestampPolicy) -> Self {
        self.aac = policy;
        self
    }
    pub fn aac_timestamp_policy(&self) -> AacTimestampPolicy {
        self.aac
    }
    pub fn mode(&self) -> EngineMode {
        self.mode
    }
    pub fn limits(&self) -> &EngineLimits {
        &self.limits
    }
    pub fn resources(&self) -> &ResourceOptions {
        &self.resources
    }
    pub fn missing_segments(&self) -> MissingSegmentPolicy {
        self.missing
    }
    pub fn gap_policy(&self) -> GapPolicy {
        self.gaps
    }
    pub fn change_policy(&self) -> TimelineChangePolicy {
        self.changes
    }
    pub fn tail_policy(&self) -> TailDurationPolicy {
        self.tail
    }
    pub fn duration_limit(&self) -> Option<MediaTime> {
        self.duration
    }
    pub fn range(&self) -> Option<PresentationRange> {
        self.range
    }
    pub fn anchors(&self) -> &[EngineAnchor] {
        &self.anchors
    }
    pub fn input_timeout(&self) -> std::time::Duration {
        self.timeout
    }

    /// Opt in to HLS draft-22 GCM (also requires `experimental-gcm`).
    pub fn with_experimental_gcm(mut self, enabled: bool) -> Self {
        self.resources = self.resources.with_experimental_gcm(enabled);
        self
    }

    pub fn with_mode(mut self, mode: EngineMode) -> Self {
        self.mode = mode;
        self
    }
    pub fn with_limits(mut self, limits: EngineLimits) -> Self {
        self.limits = limits;
        self
    }
    pub fn with_resources(mut self, resources: ResourceOptions) -> Self {
        self.resources = resources;
        self
    }
    pub fn with_missing_segments(mut self, policy: MissingSegmentPolicy) -> Self {
        self.missing = policy;
        self
    }
    pub fn with_gap_policy(mut self, policy: GapPolicy) -> Self {
        self.gaps = policy;
        self
    }
    pub fn with_change_policy(mut self, policy: TimelineChangePolicy) -> Self {
        self.changes = policy;
        self
    }
    pub fn with_tail_policy(mut self, policy: TailDurationPolicy) -> Self {
        self.tail = policy;
        self
    }
    pub fn with_duration_limit(mut self, duration: MediaTime) -> Self {
        self.duration = Some(duration);
        self
    }
    pub fn with_range(mut self, range: PresentationRange) -> Self {
        self.range = Some(range);
        self
    }
    pub fn with_anchor(mut self, anchor: EngineAnchor) -> Self {
        self.anchors.push(anchor);
        self
    }
    pub fn with_waiter(
        mut self,
        waiter: Arc<dyn EngineWait>,
        timeout: std::time::Duration,
    ) -> Self {
        self.waiter = Some(waiter);
        self.timeout = timeout;
        self
    }
    pub fn with_on_event(mut self, event: Arc<EngineEventCallback>) -> Self {
        self.event = Some(event);
        self
    }
    pub(super) fn initial_window(&self) -> DownloadWindow {
        DownloadWindow::new(self.download_concurrency, self.limits.download_bytes)
    }
    pub(super) fn validate(&self, inputs: usize) -> EngineResult<()> {
        let b = &self.limits;
        self.initial_window().validate(&self.resources)?;
        if b.descriptors == 0
            || b.metadata == 0
            || b.history == 0
            || b.samples == 0
            || b.sample_bytes == 0
            || b.probe == 0
            || b.skew.ticks <= 0
            || b.skew.timescale == 0
            || self.timeout.is_zero()
            || self
                .duration
                .is_some_and(|v| v.ticks <= 0 || v.timescale == 0)
            || (inputs > 1 && self.waiter.is_none())
            || self
                .anchors
                .iter()
                .any(|a| a.source.timescale == 0 || a.presentation.timescale == 0)
            || matches!(self.tail, TailDurationPolicy::Explicit(v) if v.ticks <= 0 || v.timescale == 0)
        {
            return Err(fail(EngineErrorKind::InvalidOptions));
        }
        self.aac.limit()?;
        self.resources.validate().map_err(resource_error)
    }
}
/// Explicit cross-epoch time evidence, scoped to a source generation.
#[derive(Debug, Clone)]
pub struct EngineAnchor {
    pub(super) input: InputId,
    pub(super) generation: u64,
    pub(super) epoch: u64,
    pub(super) source: MediaTime,
    pub(super) presentation: MediaTime,
}
impl EngineAnchor {
    pub fn input_id(&self) -> &InputId {
        &self.input
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn source_time(&self) -> MediaTime {
        self.source
    }
    pub fn presentation_time(&self) -> MediaTime {
        self.presentation
    }

    pub fn new(
        input: InputId,
        generation: u64,
        epoch: u64,
        source: MediaTime,
        presentation: MediaTime,
    ) -> Self {
        Self {
            input,
            generation,
            epoch,
            source,
            presentation,
        }
    }
}
#[derive(Clone)]
pub struct EngineInput {
    pub(super) id: InputId,
    pub(super) source: Arc<dyn Source>,
}
impl EngineInput {
    pub fn input_id(&self) -> &InputId {
        &self.id
    }

    pub fn new(id: InputId, source: Arc<dyn Source>) -> Self {
        Self { id, source }
    }
}
pub(crate) struct CoreInputs {
    pub(super) inputs: Vec<EngineInput>,
}

/// Deliberately excluded from the checkpoint codec.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SessionBytes {
    pub downloaded: u64,
    pub committed: u64,
    pub map: u64,
}

/// Session-wide admission target for raw media. Validated when applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadWindow {
    concurrency: usize,
    buffer_bytes: u64,
}
impl DownloadWindow {
    pub const fn new(concurrency: usize, buffer_bytes: u64) -> Self {
        Self {
            concurrency,
            buffer_bytes,
        }
    }
    pub fn concurrency(&self) -> usize {
        self.concurrency
    }
    pub fn buffer_bytes(&self) -> u64 {
        self.buffer_bytes
    }
    pub(super) fn validate(self, resources: &ResourceOptions) -> EngineResult<()> {
        if self.concurrency == 0
            || self.buffer_bytes == 0
            || (self.concurrency > 1 && self.buffer_bytes < resources.max_resource_bytes())
        {
            return Err(fail(EngineErrorKind::InvalidOptions));
        }
        Ok(())
    }
}

/// Target and actual excess at the instant of an update or metrics query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadWindowStatus {
    pub(super) target: DownloadWindow,
    pub(super) revision: u64,
    pub(super) over_target: bool,
}
impl DownloadWindowStatus {
    pub fn target(&self) -> DownloadWindow {
        self.target
    }
    pub fn concurrency(&self) -> usize {
        self.target.concurrency()
    }
    pub fn buffer_bytes(&self) -> u64 {
        self.target.buffer_bytes()
    }
    /// Starts at zero in every session. Only a changed target advances it.
    pub fn revision(&self) -> u64 {
        self.revision
    }
    /// True only when occupancy exceeds either target. Equality is allowed.
    pub fn over_target(&self) -> bool {
        self.over_target
    }
}

/// Shared speculative media window across all inputs. Serial reads bypass it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EngineDownloadStats {
    pub(super) in_flight: usize,
    pub(super) ready: usize,
    pub(super) reserved_bytes: u64,
    pub(super) buffered_bytes: u64,
    pub(super) peak_buffered_bytes: u64,
}
impl EngineDownloadStats {
    /// Occupied slots awaiting completion, including futures waiting for a poll.
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }
    /// Unconsumed results, including errors awaiting ordered delivery.
    pub fn ready(&self) -> usize {
        self.ready
    }
    /// Range lengths or resource limits reserved by all occupied slots.
    pub fn reserved_bytes(&self) -> u64 {
        self.reserved_bytes
    }
    /// Raw data held by successful ready slots.
    pub fn buffered_bytes(&self) -> u64 {
        self.buffered_bytes
    }
    /// Maximum buffered bytes observed at any transition in this session.
    pub fn peak_buffered_bytes(&self) -> u64 {
        self.peak_buffered_bytes
    }
}

/// Owned snapshot from one instant. Input byte counters saturate at u64::MAX.
#[derive(Debug, Clone)]
pub struct EngineMetrics {
    pub(super) download_window: DownloadWindowStatus,
    pub(super) inputs: Vec<EngineInputProgress>,
    pub(super) downloads: EngineDownloadStats,
    pub(super) bytes_written: u64,
}
impl EngineMetrics {
    /// Applies to input bytes and download peaks. Segment counts and output may resume.
    pub fn scope(&self) -> &'static str {
        "session"
    }
    pub fn inputs(&self) -> &[EngineInputProgress] {
        &self.inputs
    }
    pub fn download_window(&self) -> &DownloadWindowStatus {
        &self.download_window
    }
    pub fn downloads(&self) -> &EngineDownloadStats {
        &self.downloads
    }
    /// Absolute engine output count. Classic finalization can revise this value.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }
}

#[derive(Debug, Clone)]
pub struct EngineInputProgress {
    pub(super) bytes: SessionBytes,
    pub(super) input: InputId,
    pub(super) discovered: u64,
    pub(super) accepted: u64,
    pub(super) downloaded: u64,
    pub(super) decrypted: u64,
    pub(super) committed: u64,
    pub(super) watermark: Option<SegmentSlot>,
}
impl EngineInputProgress {
    pub fn input_id(&self) -> &InputId {
        &self.input
    }
    pub fn total(&self) -> Option<u64> {
        None
    }
    pub fn discovered(&self) -> u64 {
        self.discovered
    }
    pub fn accepted(&self) -> u64 {
        self.accepted
    }
    pub fn downloaded(&self) -> u64 {
        self.downloaded
    }
    pub fn decrypted(&self) -> u64 {
        self.decrypted
    }
    pub fn committed(&self) -> u64 {
        self.committed
    }
    /// Validated media consumed in order this session, measured before decryption.
    pub fn downloaded_bytes(&self) -> u64 {
        self.bytes.downloaded
    }
    /// Original media bytes logically committed this session, excluding MAPs.
    pub fn committed_bytes(&self) -> u64 {
        self.bytes.committed
    }
    /// Raw initialization bytes loaded this session, excluding MAP cache hits.
    pub fn map_bytes(&self) -> u64 {
        self.bytes.map
    }
    pub fn committed_slot(&self) -> Option<&SegmentSlot> {
        self.watermark.as_ref()
    }
}
#[derive(Debug, Clone)]
pub struct EngineMapping {
    pub(super) input: InputId,
    pub(super) generation: u64,
    pub(super) epoch: u64,
    pub(super) track: u32,
    pub(super) source: MediaTime,
    pub(super) presentation: MediaTime,
    pub(super) output: u64,
    pub(super) output_start: MediaTime,
    pub(super) configuration: [u8; 32],
    pub(super) pdt: Option<String>,
}
impl EngineMapping {
    pub fn output_start(&self) -> MediaTime {
        self.output_start
    }
    pub fn configuration_id(&self) -> &[u8; 32] {
        &self.configuration
    }
    pub fn program_date_time(&self) -> Option<&str> {
        self.pdt.as_deref()
    }
    pub fn map_time(&self, source: MediaTime) -> EngineResult<MediaTime> {
        add(sub(source, self.source)?, self.presentation)
    }
    pub fn input_id(&self) -> &InputId {
        &self.input
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
    pub fn track_id(&self) -> u32 {
        self.track
    }
    pub fn source_start(&self) -> MediaTime {
        self.source
    }
    pub fn presentation_start(&self) -> MediaTime {
        self.presentation
    }
    pub fn output_index(&self) -> u64 {
        self.output
    }
}
#[derive(Debug, Clone)]
pub struct EngineOutputReport {
    pub(super) index: u64,
    pub(super) media: TransmuxReport,
    pub(super) collected_bytes: u64,
    pub(super) classic_index_samples: u64,
}
impl EngineOutputReport {
    /// Bytes retained by the memory collector before optional classic conversion.
    pub fn collected_bytes(&self) -> u64 {
        self.collected_bytes
    }
    /// Number of sample index entries built by classic finalization.
    pub fn classic_index_samples(&self) -> u64 {
        self.classic_index_samples
    }
    pub fn index(&self) -> u64 {
        self.index
    }
    pub fn media(&self) -> &TransmuxReport {
        &self.media
    }
}
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum EngineEvent {
    AacTimestampRepaired {
        slot: SegmentSlot,
        corrected_frames: u64,
        max_shift: MediaTime,
    },
    State(EngineState),
    Mapping(EngineMapping),
    Gap {
        slot: SegmentSlot,
        duration: MediaTime,
        presentation_start: MediaTime,
    },
    Committed {
        input: EngineInputProgress,
        bytes: u64,
    },
    Output(EngineOutputReport),
}
#[derive(Debug, Clone, Default)]
pub struct EnginePeaks {
    pub(super) queued: usize,
    pub(super) metadata: usize,
    pub(super) samples: usize,
    pub(super) sample_bytes: usize,
}
impl EnginePeaks {
    pub fn queued_descriptors(&self) -> usize {
        self.queued
    }
    pub fn queued_metadata_bytes(&self) -> usize {
        self.metadata
    }
    pub fn samples(&self) -> usize {
        self.samples
    }
    pub fn sample_bytes(&self) -> usize {
        self.sample_bytes
    }
}
#[derive(Debug, Clone)]
pub struct EngineMediaReport {
    pub(super) downloads: EngineDownloadStats,
    pub(super) aac_repairs: Option<Vec<AacRepairSummary>>,
    pub(super) reason: EngineEndReason,
    pub(super) inputs: Vec<EngineInputProgress>,
    pub(super) bytes: u64,
    pub(super) duration: MediaTime,
    pub(super) requested: Option<PresentationRange>,
    pub(super) actual: Option<PresentationRange>,
    pub(super) gaps: u64,
    pub(super) outputs: Vec<EngineOutputReport>,
    pub(super) mappings: Vec<EngineMapping>,
    pub(super) truncated: bool,
    pub(super) peaks: EnginePeaks,
}
impl EngineMediaReport {
    /// Drained download window with the session high-water mark.
    pub fn download_stats(&self) -> &EngineDownloadStats {
        &self.downloads
    }
    pub fn aac_repairs(&self) -> Option<&[AacRepairSummary]> {
        self.aac_repairs.as_deref()
    }
    pub fn requested_range(&self) -> Option<PresentationRange> {
        self.requested
    }
    pub fn actual_range(&self) -> Option<PresentationRange> {
        self.actual
    }
    pub fn end_reason(&self) -> EngineEndReason {
        self.reason
    }
    pub fn inputs(&self) -> &[EngineInputProgress] {
        &self.inputs
    }
    pub fn bytes_written(&self) -> u64 {
        self.bytes
    }
    pub fn duration(&self) -> MediaTime {
        self.duration
    }
    pub fn gap_count(&self) -> u64 {
        self.gaps
    }
    pub fn outputs(&self) -> &[EngineOutputReport] {
        &self.outputs
    }
    pub fn mappings(&self) -> &[EngineMapping] {
        &self.mappings
    }
    pub fn history_truncated(&self) -> bool {
        self.truncated
    }
    pub fn peaks(&self) -> &EnginePeaks {
        &self.peaks
    }
}
#[derive(Debug, Clone, Copy)]
pub struct SnapshotAcceptance {
    pub(super) accepted: usize,
    pub(super) duplicates: usize,
}
impl SnapshotAcceptance {
    pub fn accepted(&self) -> usize {
        self.accepted
    }
    pub fn duplicates(&self) -> usize {
        self.duplicates
    }
}

use crate::state_codec::{state_enum, state_struct};
state_enum!(EngineEndReason { 0 => Eof, 1 => Stop, 2 => DurationLimit });
state_struct!(EngineInputProgress {
    input,
    discovered,
    accepted,
    downloaded,
    decrypted,
    committed,
    watermark
}, default: bytes);
state_struct!(EngineOutputReport {
    index,
    collected_bytes,
    classic_index_samples,
    media
});
state_struct!(EngineMapping {
    input,
    generation,
    epoch,
    track,
    source,
    presentation,
    output,
    output_start,
    configuration,
    pdt
});
state_struct!(EnginePeaks {
    queued,
    metadata,
    samples,
    sample_bytes
});
