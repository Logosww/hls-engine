use super::*;
use crate::crypto::key::{KeyError, KeyErrorKind, ProviderFailureKind};
use crate::crypto::sample::SampleErrorKind;

/// Cumulative logical reads across all inputs. Descriptor and segment limits
/// apply separately to each selected snapshot.
#[derive(Debug, Clone, Copy)]
pub struct ProbeLimits {
    pub max_segments_per_input: u32,
    pub max_descriptors_per_input: u32,
    pub max_resource_reads: u32,
    pub max_total_bytes: u64,
    pub max_samples: usize,
    pub max_sample_bytes: usize,
}
impl Default for ProbeLimits {
    fn default() -> Self {
        let engine = EngineLimits::default();
        Self {
            max_segments_per_input: engine.probe_segments() as u32,
            max_descriptors_per_input: 32,
            max_resource_reads: 8,
            max_total_bytes: 32 * 1024 * 1024,
            max_samples: engine.samples(),
            max_sample_bytes: engine.sample_bytes(),
        }
    }
}

/// A frozen selection. The first input is primary. Additional inputs require audio.
#[doc = include_str!("../../../../docs/probe.md")]
pub struct ProbeRequest {
    pub(super) inputs: Vec<(EngineInput, PlaylistSnapshot)>,
    pub(super) embedded: EmbeddedAudio,
    pub(super) limits: ProbeLimits,
    pub(super) options: ResourceOptions,
    pub(super) keys: Option<KeySession>,
    pub(super) cancel: Option<Arc<dyn CancelToken>>,
}
impl ProbeRequest {
    /// Keep primary audio by default, including when adding external audio.
    pub fn new(primary: EngineInput, snapshot: PlaylistSnapshot) -> Self {
        Self {
            inputs: vec![(primary, snapshot)],
            embedded: EmbeddedAudio::Keep,
            limits: ProbeLimits::default(),
            options: ResourceOptions::default(),
            keys: None,
            cancel: None,
        }
    }
    pub fn with_audio(mut self, input: EngineInput, snapshot: PlaylistSnapshot) -> Self {
        self.inputs.push((input, snapshot));
        self
    }
    pub fn with_embedded_audio(mut self, embedded: EmbeddedAudio) -> Self {
        self.embedded = embedded;
        self
    }
    pub fn with_limits(mut self, limits: ProbeLimits) -> Self {
        self.limits = limits;
        self
    }
    pub fn with_resource_options(mut self, options: ResourceOptions) -> Self {
        self.options = options;
        self
    }
    /// Authorize key resolution for this operation by transferring a fresh session.
    pub fn with_key_session(mut self, keys: KeySession) -> Self {
        self.keys = Some(keys);
        self
    }
    pub fn with_cancel_token(mut self, token: Arc<dyn CancelToken>) -> Self {
        self.cancel = Some(token);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum ProbeRole {
    Primary,
    Audio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum ProbeStatus {
    Complete,
    Partial,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
#[non_exhaustive]
pub enum ProbeStopReason {
    EvidenceReady,
    SegmentLimit,
    DescriptorLimit,
    ReadLimit,
    ByteLimit,
    SnapshotExhausted,
    KeyRequired,
    EpochBoundary,
    ConfigurationChanged,
    UnsupportedPlaylist,
    UnsupportedEncryption,
    UnsupportedMedia,
}

#[cfg(feature = "serde")]
fn decimal<S: serde::Serializer>(value: &u64, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.collect_str(value)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ProbeUsage {
    pub descriptors_examined: u32,
    pub segments_attempted: u32,
    pub resource_reads: u32,
    #[cfg_attr(feature = "serde", serde(serialize_with = "decimal"))]
    pub media_bytes: u64,
    #[cfg_attr(feature = "serde", serde(serialize_with = "decimal"))]
    pub map_bytes: u64,
}

/// One examined descriptor. Validation flags include reused MAPs. A scheme
/// is reported only for sample protection actually processed in this segment.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ProbePosition {
    pub slot: SegmentSlot,
    pub gap: bool,
    pub map_encryption: Option<InputEncryption>,
    pub media_encryption: InputEncryption,
    pub map_validated: bool,
    pub media_validated: bool,
    pub protection: Option<InputProtectionScheme>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ProbeTrack {
    /// Stable logical ID within this input. Not an MP4 track ID or TS PID.
    pub id: u32,
    pub kind: TrackType,
    pub selected: bool,
    pub codec: Option<InputCodec>,
    pub configuration_complete: bool,
    pub configuration_from_map: bool,
    pub sample_observed: bool,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub sample_rate: Option<u32>,
    pub channel_count: Option<u8>,
    pub timescale: Option<u32>,
    /// Numeric video profile_idc or AAC audio object type.
    pub profile: Option<u8>,
    pub level: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ProbeIssue {
    pub input_id: InputId,
    pub reason: ProbeStopReason,
    pub dimension: CapabilityDimension,
    pub slot: Option<SegmentSlot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ProbeInputReport {
    pub input_id: InputId,
    pub role: ProbeRole,
    pub status: ProbeStatus,
    pub stop_reason: ProbeStopReason,
    pub container: Option<InputContainer>,
    pub tracks: Vec<ProbeTrack>,
    pub positions: Vec<ProbePosition>,
    pub usage: ProbeUsage,
    pub issue: Option<ProbeIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ProbeReport {
    pub status: ProbeStatus,
    pub usage: ProbeUsage,
    pub inputs: Vec<ProbeInputReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum ProbeStage {
    Validation,
    Map,
    Media,
    Demux,
}

/// Safe to forward to a host bridge. Never retains request locations, key
/// material, provider messages, or media bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct ProbeError {
    pub kind: EngineErrorKind,
    pub stage: ProbeStage,
    pub slot: Option<SegmentSlot>,
    pub resource: Option<ResourceErrorKind>,
    pub sample: Option<SampleErrorKind>,
    pub key: Option<KeyErrorKind>,
    pub provider: Option<ProviderFailureKind>,
}
impl ProbeError {
    pub fn kind(&self) -> EngineErrorKind {
        self.kind
    }
    pub(super) fn new(
        kind: EngineErrorKind,
        stage: ProbeStage,
        slot: Option<&SegmentSlot>,
    ) -> Self {
        Self {
            kind,
            stage,
            slot: slot.cloned(),
            resource: None,
            sample: None,
            key: None,
            provider: None,
        }
    }
    pub(super) fn with_key(mut self, key: Option<&KeyError>) -> Self {
        self.key = key.map(KeyError::kind);
        self.provider = key.and_then(KeyError::provider_failure).map(|f| f.kind());
        self
    }
}
impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "probe {:?} {:?}", self.stage, self.kind)
    }
}
impl std::error::Error for ProbeError {}
pub type ProbeResult<T> = std::result::Result<T, ProbeError>;
