/// The kind of an output MP4 track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize),
    serde(rename_all = "snake_case")
)]
pub enum TrackType {
    Video,
    Audio,
}

/// A codec carried by an output track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// H.264 / AVC.
    Avc,
    /// AAC (currently AAC-LC only).
    Aac,
    /// H.265 / HEVC.
    Hevc,
}

/// Metadata describing one track of the produced MP4.
///
/// Returned as part of a [`TransmuxReport`]. `duration` is expressed in
/// `timescale` units and covers the normalized decode/presentation end, including
/// the final sample duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub track_type: TrackType,
    pub codec: Codec,
    pub timescale: u32,
    pub duration: u64,
    pub sample_count: usize,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub sample_rate: Option<u32>,
    pub channel_count: Option<u8>,
}

/// Summary of a completed HLS → MP4 transmux.
///
/// `duration` uses the units of `duration_timescale` (milliseconds unless noted
/// otherwise). All output modes populate per-track metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransmuxReport {
    /// Number of HLS media segments processed.
    pub segment_count: usize,
    /// Per-track metadata, including committed history after recovery.
    pub tracks: Vec<TrackInfo>,
    /// Total duration in `duration_timescale` units.
    pub duration: u64,
    /// Timescale of `duration` (milliseconds for this crate).
    pub duration_timescale: u32,
    /// Bytes written to the output file.
    pub bytes_written: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamKind {
    Avc,
    Aac,
    Hevc,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PacketTiming {
    pub edit_offset: i128,
    pub timescale: u32,
    pub dts: i128,
    pub pts: i128,
    pub duration: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct EncodedPacket {
    pub kind: StreamKind,
    pub timing: Option<PacketTiming>,
    pub data: Vec<u8>,
    pub pts_90k: i128,
    pub dts_90k: u64,
    pub duration: u64,
    pub is_key: bool,
    pub is_length_prefixed: bool,
}

/// Unified demux output shared by the MPEG-TS and ISOBMFF demuxers.
#[derive(Debug, Clone, Default)]
pub(crate) struct DemuxOutput {
    // Transient input evidence. These fields are not part of recovery state.
    pub configuration_changed: bool,
    pub video_kind: Option<StreamKind>,
    pub protection: Option<crate::capabilities::InputProtectionScheme>,
    pub resource_digest: Option<[u8; 32]>,
    pub map_digest: Option<[u8; 32]>,
    pub packed_anchor: Option<u64>,
    pub packets: Vec<EncodedPacket>,
    pub video_timescale: Option<u32>,
    pub audio_timescale: Option<u32>,
    pub saw_video: bool,
    pub saw_audio: bool,
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub audio_specific_config: Option<Vec<u8>>,
    pub sample_rate: Option<u32>,
    pub channel_count: Option<u8>,
}

use crate::state_codec::{state_enum, state_struct};
state_enum!(TrackType { 0 => Video, 1 => Audio });
state_enum!(Codec { 0 => Avc, 1 => Aac, 2 => Hevc });
state_enum!(StreamKind { 0 => Avc, 1 => Aac, 2 => Hevc });
state_struct!(TrackInfo {
    track_type,
    codec,
    timescale,
    duration,
    sample_count,
    width,
    height,
    sample_rate,
    channel_count
});
state_struct!(TransmuxReport {
    segment_count,
    tracks,
    duration,
    duration_timescale,
    bytes_written
});
state_struct!(PacketTiming {
    edit_offset,
    timescale,
    dts,
    pts,
    duration
});

impl crate::state_codec::StateCodec for DemuxOutput {
    fn put(&self, out: &mut Vec<u8>) {
        self.resource_digest.put(out);
        self.map_digest.put(out);
        self.packed_anchor.put(out);
        self.video_timescale.put(out);
        self.audio_timescale.put(out);
        self.saw_video.put(out);
        self.saw_audio.put(out);
        self.vps.put(out);
        self.sps.put(out);
        self.pps.put(out);
        self.width.put(out);
        self.height.put(out);
        self.audio_specific_config.put(out);
        self.sample_rate.put(out);
        self.channel_count.put(out);
    }
    fn get(r: &mut crate::state_codec::Reader<'_>) -> crate::state_codec::DecodeResult<Self> {
        use crate::state_codec::StateCodec;
        Ok(Self {
            configuration_changed: false,
            video_kind: None,
            protection: None,
            resource_digest: StateCodec::get(r)?,
            map_digest: StateCodec::get(r)?,
            packets: vec![],
            packed_anchor: StateCodec::get(r)?,
            video_timescale: StateCodec::get(r)?,
            audio_timescale: StateCodec::get(r)?,
            saw_video: StateCodec::get(r)?,
            saw_audio: StateCodec::get(r)?,
            vps: StateCodec::get(r)?,
            sps: StateCodec::get(r)?,
            pps: StateCodec::get(r)?,
            width: StateCodec::get(r)?,
            height: StateCodec::get(r)?,
            audio_specific_config: StateCodec::get(r)?,
            sample_rate: StateCodec::get(r)?,
            channel_count: StateCodec::get(r)?,
        })
    }
}
