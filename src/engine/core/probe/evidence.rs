use super::*;
use crate::codecs::{aac, bit_reader::BitReader, hevc};

// A TS PES containing only an AUD or parameter sets is not a picture. The
// fMP4 demuxer has already normalized and checked four-byte NAL lengths.
fn picture(packet: &EncodedPacket) -> bool {
    let vcl = |nal: &[u8]| match packet.kind {
        StreamKind::Avc => nal.len() > 1 && matches!(nal[0] & 31, 1..=5),
        StreamKind::Hevc => nal.len() > 2 && ((nal[0] >> 1) & 63) <= 31,
        StreamKind::Aac => false,
    };
    if !packet.is_length_prefixed {
        return avc::nal_units_annex_b(&packet.data)
            .iter()
            .any(|n| vcl(n.data));
    }
    let mut bytes = packet.data.as_slice();
    while let Some((prefix, rest)) = bytes.split_first_chunk::<4>() {
        let length = u32::from_be_bytes(*prefix) as usize;
        let (nal, tail) = rest.split_at(length);
        if vcl(nal) {
            return true;
        }
        bytes = tail;
    }
    false
}

// Prefer the actual ASC over the MP4 AudioSampleEntry's legacy stereo fields.
fn audio_config(asc: &[u8]) -> crate::Result<(u32, u8)> {
    let mut bits = BitReader::new(asc);
    if bits.read_bits(5)? != 2 {
        return Err(Error::unsupported("non-LC AAC"));
    }
    let index = bits.read_bits(4)?;
    let rate = if index == 15 {
        bits.read_bits(24)?
    } else {
        *aac::SAMPLE_RATES
            .get(index as usize)
            .ok_or_else(|| Error::bitstream("invalid AAC rate"))?
    };
    let channels = match bits.read_bits(4)? {
        n @ 1..=6 => n as u8,
        7 => 8,
        _ => return Err(Error::unsupported("unsupported AAC channel layout")),
    };
    if rate == 0 {
        return Err(Error::bitstream("zero AAC rate"));
    }
    Ok((rate, channels))
}

impl Lane {
    pub(super) fn container(&mut self, container: InputContainer) -> Step<()> {
        if self.report.container.is_some_and(|old| old != container) {
            return Err(Stop::ConfigurationChanged.into());
        }
        self.report.container = Some(container);
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        mut data: DemuxOutput,
        container: InputContainer,
        op: &Operation<'_>,
    ) -> Step<()> {
        self.container(container)?;
        let slot = &self.report.positions.last().unwrap().slot;
        let error = |kind| ProbeError::new(kind, ProbeStage::Demux, Some(slot));
        let parse = |e| -> Halt {
            match e {
                Error::Unsupported(_) => Stop::UnsupportedMedia.into(),
                _ => error(EngineErrorKind::Media).into(),
            }
        };
        let (samples, _) = op.session.sample_limits();
        let mut bytes = self.map.as_ref().map_or(0, |m| m.bytes().len());
        if data.packets.len() > op.limits.max_samples.min(samples)
            || bytes > op.limits.max_sample_bytes
        {
            return Err(error(EngineErrorKind::BudgetExceeded).into());
        }
        let mut video = false;
        let mut audio = false;
        for packet in &data.packets {
            if op.token.is_some_and(CancelToken::is_cancelled) {
                return Err(error(EngineErrorKind::Cancelled).into());
            }
            bytes = bytes
                .checked_add(packet.data.len())
                .filter(|n| *n <= op.limits.max_sample_bytes)
                .ok_or_else(|| error(EngineErrorKind::BudgetExceeded))?;
            match packet.kind {
                StreamKind::Aac => audio |= !packet.data.is_empty(),
                _ if !video => video = picture(packet),
                _ => {}
            }
        }
        if let Some(old) = self.config.as_ref().and_then(|c| c.video_kind) {
            if data.video_kind.is_some_and(|new| new != old) {
                return Err(Stop::ConfigurationChanged.into());
            }
            data.video_kind = Some(old);
        }
        merge_probe_config(&mut self.config, &mut data).map_err(|_| Stop::ConfigurationChanged)?;
        let from_map = container == InputContainer::FragmentedMp4;
        let prior = |kind| {
            self.report
                .tracks
                .iter()
                .any(|t| t.kind == kind && t.sample_observed)
        };
        let mut tracks = Vec::new();
        if data.saw_video {
            let codec = match data.video_kind {
                Some(StreamKind::Avc) => Some(InputCodec::Avc),
                Some(StreamKind::Hevc) => Some(InputCodec::Hevc),
                _ => None,
            };
            let info = match (codec, data.sps.as_deref()) {
                (Some(InputCodec::Avc), Some(sps)) => {
                    let s = avc::parse_sps(sps).map_err(parse)?;
                    Some((s.width, s.height, sps[1], sps[3]))
                }
                (Some(InputCodec::Hevc), Some(sps)) => {
                    let s = hevc::parse_sps(sps).map_err(parse)?;
                    Some((
                        s.width,
                        s.height,
                        s.general_profile_idc,
                        s.general_level_idc,
                    ))
                }
                _ => None,
            };
            let complete = info.is_some()
                && data.pps.as_ref().is_some_and(|p| !p.is_empty())
                && (codec != Some(InputCodec::Hevc) || data.vps.is_some());
            tracks.push(ProbeTrack {
                id: 1,
                kind: TrackType::Video,
                selected: self.report.role == ProbeRole::Primary,
                codec,
                configuration_complete: complete,
                configuration_from_map: from_map,
                sample_observed: video || prior(TrackType::Video),
                width: info.map(|s| s.0),
                height: info.map(|s| s.1),
                profile: info.map(|s| s.2),
                level: info.map(|s| s.3),
                sample_rate: None,
                channel_count: None,
                timescale: data.video_timescale.or(Some(90_000)),
            });
        }
        if data.saw_audio {
            let info = data
                .audio_specific_config
                .as_deref()
                .map(audio_config)
                .transpose()
                .map_err(parse)?;
            tracks.push(ProbeTrack {
                id: 2,
                kind: TrackType::Audio,
                selected: self.report.role == ProbeRole::Audio
                    || self.embedded == EmbeddedAudio::Keep,
                codec: info.map(|_| InputCodec::AacLc),
                configuration_complete: info.is_some(),
                configuration_from_map: from_map,
                sample_observed: audio || prior(TrackType::Audio),
                width: None,
                height: None,
                profile: info.map(|_| 2),
                level: None,
                sample_rate: info.map(|s| s.0),
                channel_count: info.map(|s| s.1),
                timescale: data.audio_timescale.or(Some(90_000)),
            });
        }
        self.report.tracks = tracks;
        Ok(())
    }
}
