//! Standalone inspection of selected, immutable snapshots.
use super::*;
use crate::{
    TrackType,
    capabilities::{
        CapabilityDimension, InputCodec, InputContainer, InputEncryption, InputProtectionScheme,
    },
    crypto::{
        key::*,
        sample::{SampleErrorKind, demux_selected},
    },
    playlist::{EncryptionMethod, KeyContext, PlaylistRejection},
};
use std::sync::Mutex;
mod evidence;
mod model;
use ProbeStopReason as Stop;
pub use model::*;

struct NoKeys;
impl KeyClock for NoKeys {
    fn now(&self) -> u64 {
        0
    }
}
impl KeyProvider for NoKeys {
    fn resolve(&self, _: KeyRequest) -> KeyFuture<KeyResolution> {
        Box::pin(async { KeyResolution::Unavailable })
    }
}

fn invalid() -> ProbeError {
    ProbeError::new(
        EngineErrorKind::InvalidOptions,
        ProbeStage::Validation,
        None,
    )
}
fn cancelled() -> ProbeError {
    ProbeError::new(EngineErrorKind::Cancelled, ProbeStage::Validation, None)
}
impl ProbeRequest {
    fn validate(&self) -> ProbeResult<()> {
        let l = self.limits;
        let n = u32::try_from(self.inputs.len()).map_err(|_| invalid())?;
        if l.max_segments_per_input == 0
            || l.max_descriptors_per_input == 0
            || l.max_resource_reads == 0
            || l.max_total_bytes == 0
            || l.max_samples == 0
            || l.max_sample_bytes == 0
            || n.checked_mul(l.max_descriptors_per_input).is_none()
            || n.checked_mul(l.max_segments_per_input).is_none()
            || self.options.validate().is_err()
            || usize::try_from(self.options.max_waiting_bytes()).is_err()
        {
            return Err(invalid());
        }
        let mut ids = std::collections::HashSet::new();
        for (input, snapshot) in &self.inputs {
            if &input.id != snapshot.context().input_id() || !ids.insert(&input.id) {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

/// Inspect selected inputs in order, one media segment per unfinished input per
/// round. This future owns its resources and spawns no tasks. Dropping it drops
/// outstanding reads and key waiters. No download session or output is created.
pub async fn probe(mut request: ProbeRequest) -> ProbeResult<ProbeReport> {
    let token = request.cancel.take();
    let token = token.as_deref();
    if token.is_some_and(CancelToken::is_cancelled) {
        return Err(cancelled());
    }
    request.validate()?;
    let report = run(request, token).await?;
    if token.is_some_and(CancelToken::is_cancelled) {
        return Err(cancelled());
    }
    Ok(report)
}

// Keep the active stage and slot even when the host never supplies a result.
async fn wait<T>(
    token: Option<&dyn CancelToken>,
    stage: ProbeStage,
    slot: &SegmentSlot,
    work: impl Future<Output = T>,
) -> ProbeResult<T> {
    let Some(token) = token else {
        return Ok(work.await);
    };
    let cancelled = || ProbeError::new(EngineErrorKind::Cancelled, stage, Some(slot));
    tokio::select! {
        biased;
        _ = token.cancelled() => Err(cancelled()),
        value = work => if token.is_cancelled() {Err(cancelled())} else {Ok(value)},
    }
}

struct Operation<'a> {
    session: ResourceSession,
    authorized: bool,
    gcm: bool,
    token: Option<&'a dyn CancelToken>,
    limits: ProbeLimits,
    usage: ProbeUsage,
}
struct Lane {
    input: EngineInput,
    snapshot: PlaylistSnapshot,
    embedded: EmbeddedAudio,
    map: Option<EncodedResource>,
    config: Option<DemuxOutput>,
    report: ProbeInputReport,
    done: bool,
}

async fn run(request: ProbeRequest, token: Option<&dyn CancelToken>) -> ProbeResult<ProbeReport> {
    let authorized = request.keys.is_some();
    let keys = match request.keys {
        Some(keys) => keys,
        None => KeySession::new(
            "probe",
            "clear",
            Arc::new(NoKeys),
            Arc::new(NoKeys),
            KeySessionOptions::default(),
        )
        .map_err(|_| invalid())?,
    };
    let mut op = Operation {
        authorized,
        token,
        limits: request.limits,
        usage: ProbeUsage::default(),
        gcm: request.options.experimental_gcm(),
        session: ResourceSession::new(keys, request.options).map_err(|_| invalid())?,
    };
    let mut lanes: Vec<_> = request
        .inputs
        .into_iter()
        .enumerate()
        .map(|(i, (input, snapshot))| {
            let report = ProbeInputReport {
                input_id: input.id.clone(),
                role: if i == 0 {
                    ProbeRole::Primary
                } else {
                    ProbeRole::Audio
                },
                status: ProbeStatus::Partial,
                stop_reason: Stop::SnapshotExhausted,
                container: None,
                tracks: vec![],
                positions: vec![],
                usage: ProbeUsage::default(),
                issue: None,
            };
            Lane {
                input,
                snapshot,
                embedded: request.embedded,
                map: None,
                config: None,
                report,
                done: false,
            }
        })
        .collect();
    while lanes.iter().any(|l| !l.done) {
        for lane in lanes.iter_mut().filter(|l| !l.done) {
            match lane.step(&mut op).await {
                Ok(()) => {}
                Err(Halt::Stop(reason)) => lane.finish(reason),
                Err(Halt::Error(e)) => return Err(e),
            }
        }
    }
    let inputs: Vec<_> = lanes.into_iter().map(|l| l.report).collect();
    let status = if inputs.iter().any(|i| i.status == ProbeStatus::Unsupported) {
        ProbeStatus::Unsupported
    } else if inputs.iter().all(|i| i.status == ProbeStatus::Complete) {
        ProbeStatus::Complete
    } else {
        ProbeStatus::Partial
    };
    Ok(ProbeReport {
        inputs,
        status,
        usage: op.usage,
    })
}

enum Halt {
    Stop(Stop),
    Error(ProbeError),
}
impl From<Stop> for Halt {
    fn from(r: Stop) -> Self {
        Self::Stop(r)
    }
}
impl From<ProbeError> for Halt {
    fn from(e: ProbeError) -> Self {
        Self::Error(e)
    }
}
type Step<T> = std::result::Result<T, Halt>;

impl Operation<'_> {
    fn check(&self) -> Step<()> {
        if self.token.is_some_and(CancelToken::is_cancelled) {
            return Err(cancelled().into());
        }
        if self.usage.resource_reads == self.limits.max_resource_reads {
            return Err(Stop::ReadLimit.into());
        }
        if self.remaining() == 0 {
            return Err(Stop::ByteLimit.into());
        }
        Ok(())
    }
    fn remaining(&self) -> u64 {
        self.limits.max_total_bytes - self.usage.media_bytes - self.usage.map_bytes
    }
    async fn read(
        &mut self,
        lane: &mut Lane,
        request: &ResourceRequest,
        map: bool,
    ) -> Step<Option<EncodedResource>> {
        self.check()?;
        if !self.authorized && !request.resource().keys().is_clear() {
            return Err(Stop::KeyRequired.into());
        }
        let slot = request.segment().slot();
        let stage = if map {
            ProbeStage::Map
        } else {
            ProbeStage::Media
        };
        self.session.meter = Some(Mutex::new(ReadMeter {
            remaining: self.remaining(),
            ..Default::default()
        }));
        let source = lane.input.source.clone();
        let result = wait(self.token, stage, slot, async {
            if map {
                self.session
                    .read_encoded_map(source, request.clone(), &mut lane.map)
                    .await
                    .map(|_| None)
            } else {
                self.session
                    .read_encoded(source, request.clone())
                    .await
                    .map(Some)
            }
        })
        .await?;
        let meter = self.session.meter.take().unwrap().into_inner().unwrap();
        for usage in [&mut self.usage, &mut lane.report.usage] {
            usage.resource_reads += u32::from(meter.attempted);
            if map {
                usage.map_bytes += meter.delivered;
            } else {
                usage.media_bytes += meter.delivered;
            }
        }
        if meter.limited {
            return Err(Stop::ByteLimit.into());
        }
        result.map_err(|e| {
            if e.kind() == ResourceErrorKind::MediaValidation
                && matches!(e.raw_cause(), Some(Error::Unsupported(_)))
            {
                return Stop::UnsupportedMedia.into();
            }
            let kind = match e.kind() {
                ResourceErrorKind::Cancelled => EngineErrorKind::Cancelled,
                ResourceErrorKind::AuthenticationFailed => EngineErrorKind::AuthenticationFailed,
                ResourceErrorKind::MediaValidation => EngineErrorKind::Media,
                _ => EngineErrorKind::Resource,
            };
            let mut error = ProbeError::new(kind, stage, Some(slot)).with_key(e.key_error());
            error.resource = Some(e.kind());
            error.into()
        })
    }
}

fn encryption(keys: &KeyContext) -> InputEncryption {
    match keys.candidates().first().map(|k| k.method()) {
        None => InputEncryption::Clear,
        Some(EncryptionMethod::Aes128) => InputEncryption::Aes128,
        Some(EncryptionMethod::Aes256Gcm) => InputEncryption::Aes256Gcm,
        Some(EncryptionMethod::SampleAes) => InputEncryption::SampleAes,
        Some(EncryptionMethod::SampleAesCtr) => InputEncryption::SampleAesCtr,
        _ => InputEncryption::Other,
    }
}

impl Lane {
    fn finish(&mut self, reason: Stop) {
        self.done = true;
        self.map = None;
        self.config = None;
        let report = &mut self.report;
        report.stop_reason = reason;
        report.status = match reason {
            Stop::EvidenceReady => ProbeStatus::Complete,
            Stop::UnsupportedPlaylist | Stop::UnsupportedEncryption | Stop::UnsupportedMedia => {
                ProbeStatus::Unsupported
            }
            _ => ProbeStatus::Partial,
        };
        if reason != Stop::EvidenceReady {
            let dimension = match reason {
                Stop::UnsupportedEncryption | Stop::KeyRequired => CapabilityDimension::Encryption,
                Stop::UnsupportedPlaylist => CapabilityDimension::SourceMode,
                Stop::EpochBoundary => CapabilityDimension::Timeline,
                Stop::ConfigurationChanged | Stop::UnsupportedMedia => CapabilityDimension::Codec,
                _ if report.container.is_none() => CapabilityDimension::Container,
                _ => CapabilityDimension::TrackSelection,
            };
            report.issue = Some(ProbeIssue {
                input_id: report.input_id.clone(),
                reason,
                dimension,
                slot: report.positions.last().map(|p| p.slot.clone()),
            });
        }
    }

    fn next(&mut self, op: &mut Operation<'_>) -> Step<SegmentDescriptor> {
        loop {
            op.check()?;
            let usage = &mut self.report.usage;
            if usage.segments_attempted == op.limits.max_segments_per_input {
                return Err(Stop::SegmentLimit.into());
            }
            if usage.descriptors_examined == op.limits.max_descriptors_per_input {
                return Err(Stop::DescriptorLimit.into());
            }
            let d = self
                .snapshot
                .segments()
                .get(usage.descriptors_examined as usize)
                .ok_or(Stop::SnapshotExhausted)?;
            usage.descriptors_examined += 1;
            op.usage.descriptors_examined += 1;
            let boundary = self.config.is_some()
                && self
                    .report
                    .positions
                    .last()
                    .is_some_and(|p| p.slot.epoch() != d.slot().epoch());
            self.report.positions.push(ProbePosition {
                slot: d.slot().clone(),
                gap: d.gap(),
                map_encryption: d.map().map(|m| encryption(m.keys())),
                media_encryption: encryption(d.keys()),
                map_validated: false,
                media_validated: false,
                protection: None,
            });
            if boundary {
                return Err(Stop::EpochBoundary.into());
            }
            if d.gap() {
                continue;
            }
            self.snapshot
                .validate_descriptors(std::slice::from_ref(d), true, true, op.gcm)
                .map_err(|r| match r {
                    PlaylistRejection::UnknownEncryption
                    | PlaylistRejection::ConflictingKeyMethods
                    | PlaylistRejection::MissingMapIv => Stop::UnsupportedEncryption,
                    _ => Stop::UnsupportedPlaylist,
                })?;
            usage.segments_attempted += 1;
            op.usage.segments_attempted += 1;
            return Ok(d.clone());
        }
    }

    async fn step(&mut self, op: &mut Operation<'_>) -> Step<()> {
        let d = self.next(op)?;
        let make = |map| ResourceRequest::from_descriptor(d.clone(), map).map_err(|_| invalid());
        if d.map().is_some() {
            let request = make(true)?;
            let before = self.report.usage.map_bytes;
            op.read(self, &request, true).await?;
            self.report.positions.last_mut().unwrap().map_validated = true;
            if before != self.report.usage.map_bytes {
                let data = crate::isobmff::probe_init(self.map.as_ref().unwrap().bytes()).map_err(
                    |_| ProbeError::new(EngineErrorKind::Media, ProbeStage::Map, Some(d.slot())),
                )?;
                self.observe(data, InputContainer::FragmentedMp4, op)?;
            }
        } else {
            self.map = None;
        }
        let request = make(false)?.with_packed(true);
        let media = op.read(self, &request, false).await?.unwrap();
        let container = if self.map.is_some() {
            InputContainer::FragmentedMp4
        } else if media.bytes().starts_with(b"ID3") {
            InputContainer::PackedAac
        } else {
            InputContainer::TransportStream
        };
        self.container(container)?;
        let check = || {
            if op.token.is_some_and(CancelToken::is_cancelled) {
                Err(Error::Cancelled)
            } else {
                Ok(())
            }
        };
        let data = wait(
            op.token,
            ProbeStage::Demux,
            d.slot(),
            demux_selected(
                &op.session,
                &request,
                self.map.as_ref().map(EncodedResource::bytes),
                media.bytes(),
                &check,
                crate::crypto::sample::DemuxMode::Probe,
            ),
        )
        .await?
        .map_err(|e| -> Halt {
            let kind = match e.kind() {
                SampleErrorKind::Unsupported => return Stop::UnsupportedMedia.into(),
                SampleErrorKind::Cancelled => EngineErrorKind::Cancelled,
                SampleErrorKind::BudgetExceeded => EngineErrorKind::BudgetExceeded,
                _ => EngineErrorKind::Media,
            };
            let mut error =
                ProbeError::new(kind, ProbeStage::Demux, Some(d.slot())).with_key(e.key_error());
            error.sample = Some(e.kind());
            error.into()
        })?;
        if data.configuration_changed {
            return Err(Stop::ConfigurationChanged.into());
        }
        let position = self.report.positions.last_mut().unwrap();
        position.media_validated = true;
        position.protection = data.protection;
        self.observe(data, container, op)?;
        let mut selected = self.report.tracks.iter().filter(|t| t.selected).peekable();
        if selected.peek().is_some()
            && selected.all(|t| t.configuration_complete && t.sample_observed)
        {
            return Err(Stop::EvidenceReady.into());
        }
        Ok(())
    }
}
