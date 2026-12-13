//! Output diagnostics use decimal strings for every wide integer; not a checkpoint.
use super::*;
use serde::{Serialize, Serializer, ser::SerializeStruct};
macro_rules! fields {
    ($self:ident,$serializer:ident,$name:literal,$($key:literal=>$value:expr),+ $(,)?) => {{
        let mut map=$serializer.serialize_struct($name,[$($key),+].len())?;
        $(map.serialize_field($key,&$value)?;)+
        map.end()
    }};
}
// The portable bridge uses a JSON number representable by wasm32 for slots.
// Byte budgets and revisions retain the full u64 range as decimal strings.
impl Serialize for DownloadWindow {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let concurrency = u32::try_from(self.concurrency()).map_err(serde::ser::Error::custom)?;
        fields!(self,s,"DownloadWindow","concurrency"=>concurrency,"buffer_bytes"=>self.buffer_bytes().to_string())
    }
}
impl<'de> serde::Deserialize<'de> for DownloadWindow {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Target {
            concurrency: u32,
            buffer_bytes: String,
        }
        let target = Target::deserialize(d)?;
        if !target.buffer_bytes.bytes().all(|b| b.is_ascii_digit()) {
            return Err(serde::de::Error::custom("expected decimal buffer_bytes"));
        }
        let bytes = target
            .buffer_bytes
            .parse::<u64>()
            .map_err(serde::de::Error::custom)?;
        Ok(Self::new(target.concurrency as usize, bytes))
    }
}
impl Serialize for DownloadWindowStatus {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let concurrency = u32::try_from(self.concurrency()).map_err(serde::ser::Error::custom)?;
        fields!(self,s,"DownloadWindowStatus","revision"=>self.revision().to_string(),
            "concurrency"=>concurrency,"buffer_bytes"=>self.buffer_bytes().to_string(),
            "over_target"=>self.over_target())
    }
}
impl Serialize for EngineMetrics {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"EngineMetrics","scope"=>self.scope(),"inputs"=>self.inputs,
            "download_window"=>self.download_window,"downloads"=>self.downloads,"bytes_written"=>self.bytes_written.to_string())
    }
}
impl Serialize for EngineDownloadStats {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"EngineDownloadStats","in_flight"=>self.in_flight,"ready"=>self.ready,
            "reserved_bytes"=>self.reserved_bytes.to_string(),"buffered_bytes"=>self.buffered_bytes.to_string(),
            "peak_buffered_bytes"=>self.peak_buffered_bytes.to_string())
    }
}
impl Serialize for EngineInputProgress {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"EngineInputProgress","input_id"=>self.input,"total"=>Option::<String>::None,
            "discovered"=>self.discovered.to_string(),"accepted"=>self.accepted.to_string(),"downloaded"=>self.downloaded.to_string(),
            "downloaded_bytes"=>self.downloaded_bytes().to_string(),"committed_bytes"=>self.committed_bytes().to_string(),
            "map_bytes"=>self.map_bytes().to_string(),
            "decrypted"=>self.decrypted.to_string(),"committed"=>self.committed.to_string(),"committed_slot"=>self.watermark)
    }
}
impl Serialize for EngineMapping {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"EngineMapping","input_id"=>self.input,"generation"=>self.generation.to_string(),"epoch"=>self.epoch.to_string(),
            "track_id"=>self.track,"source_start"=>self.source,"presentation_start"=>self.presentation,"output_index"=>self.output.to_string(),"output_start"=>self.output_start,"configuration_id"=>self.configuration,"program_date_time"=>self.pdt)
    }
}
impl Serialize for EngineOutputReport {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Track {
            codec: String,
            timescale: u32,
            duration: String,
            sample_count: String,
        }
        let tracks: Vec<_> = self
            .media
            .tracks
            .iter()
            .map(|t| Track {
                codec: format!("{:?}", t.codec),
                timescale: t.timescale,
                duration: t.duration.to_string(),
                sample_count: t.sample_count.to_string(),
            })
            .collect();
        fields!(self,s,"EngineOutputReport","index"=>self.index.to_string(),"collected_bytes"=>self.collected_bytes.to_string(),"classic_index_samples"=>self.classic_index_samples.to_string(),"bytes_written"=>self.media.bytes_written.to_string(),
            "duration"=>self.media.duration.to_string(),"duration_timescale"=>self.media.duration_timescale,"segment_count"=>self.media.segment_count.to_string(),"tracks"=>tracks)
    }
}
impl Serialize for EnginePeaks {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"EnginePeaks","queued_descriptors"=>self.queued.to_string(),"queued_metadata_bytes"=>self.metadata.to_string(),
            "samples"=>self.samples.to_string(),"sample_bytes"=>self.sample_bytes.to_string())
    }
}
impl Serialize for EngineMediaReport {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = s.serialize_struct(
            "EngineMediaReport",
            13 + usize::from(self.aac_repairs.is_some()),
        )?;
        map.serialize_field("schema_version", &1u32)?;
        map.serialize_field("end_reason", &format!("{:?}", self.reason))?;
        map.serialize_field("inputs", &self.inputs)?;
        map.serialize_field("bytes_written", &self.bytes.to_string())?;
        map.serialize_field("duration", &self.duration)?;
        map.serialize_field("requested_range", &self.requested)?;
        map.serialize_field("actual_range", &self.actual)?;
        map.serialize_field("gap_count", &self.gaps.to_string())?;
        map.serialize_field("outputs", &self.outputs)?;
        map.serialize_field("mappings", &self.mappings)?;
        map.serialize_field("history_truncated", &self.truncated)?;
        map.serialize_field("downloads", &self.downloads)?;
        map.serialize_field("peaks", &self.peaks)?;
        if let Some(repairs) = &self.aac_repairs {
            map.serialize_field("aac_repairs", repairs)?;
        }
        map.end()
    }
}

impl Serialize for TrackMetadata {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"TrackMetadata","language"=>self.language(),"name"=>self.name(),"default"=>self.is_default())
    }
}
impl Serialize for OutputTrackInfo {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"OutputTrackInfo","track_id"=>self.id().get(),"output_index"=>self.output_index().to_string(),"input_id"=>self.input_id(),"kind"=>format!("{:?}",self.kind()),"codec"=>format!("{:?}",self.codec()),"metadata"=>self.metadata(),"timescale"=>self.timescale(),"duration"=>self.duration().to_string(),"sample_count"=>self.sample_count().to_string())
    }
}
impl Serialize for SubtitleCueReport {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"SubtitleCueReport","track_id"=>self.track_id().get(),"identifier"=>self.identifier(),"disposition"=>format!("{:?}",self.disposition()),"output_index"=>self.output_index().to_string(),"start"=>self.start(),"end"=>self.end())
    }
}
impl Serialize for EngineReport {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        fields!(self,s,"EngineReport","schema_version"=>1u32,"configuration_id"=>self.configuration_id(),"media"=>self.media(),"tracks"=>self.tracks(),"track_history_truncated"=>self.track_history_truncated(),"subtitle_reports"=>self.subtitle_reports(),"subtitle_history_truncated"=>self.subtitle_history_truncated())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_bytes_are_lossless_and_excluded_from_checkpoints() {
        use crate::state_codec::{Reader, StateCodec};
        let mut input = LaneState::new(InputId::new("primary").unwrap()).progress;
        let mut original = vec![];
        input.put(&mut original);
        let wide = (1u64 << 53) + 1;
        input.bytes = SessionBytes {
            downloaded: u64::MAX,
            committed: wide,
            map: wide,
        };
        let mut encoded = vec![];
        input.put(&mut encoded);
        assert_eq!(original, encoded);
        let restored = EngineInputProgress::get(&mut Reader(&encoded)).unwrap();
        assert_eq!(
            (
                restored.downloaded_bytes(),
                restored.committed_bytes(),
                restored.map_bytes()
            ),
            (0, 0, 0)
        );
        let metrics = EngineMetrics {
            inputs: vec![input],
            download_window: DownloadWindowStatus {
                revision: wide,
                target: DownloadWindow::new(4, u64::MAX),
                over_target: false,
            },
            downloads: EngineDownloadStats {
                peak_buffered_bytes: wide,
                ..Default::default()
            },
            bytes_written: wide,
        };
        let value = serde_json::to_value(metrics).unwrap();
        assert_eq!(value["inputs"][0]["downloaded_bytes"], u64::MAX.to_string());
        assert_eq!(value["inputs"][0]["committed_bytes"], wide.to_string());
        assert_eq!(value["inputs"][0]["map_bytes"], wide.to_string());
        assert_eq!(value["downloads"]["peak_buffered_bytes"], wide.to_string());
        assert_eq!(value["bytes_written"], wide.to_string());
        assert_eq!(
            value["download_window"],
            serde_json::json!({
                "revision": wide.to_string(), "concurrency": 4,
                "buffer_bytes": u64::MAX.to_string(), "over_target": false
            })
        );
    }

    #[test]
    fn portable_window_rejects_truncation() {
        let target = DownloadWindow::new(u32::MAX as usize, u64::MAX);
        let value = serde_json::to_value(target).unwrap();
        assert_eq!(
            serde_json::from_value::<DownloadWindow>(value).unwrap(),
            target
        );
        for text in [
            r#"{"concurrency":4294967296,"buffer_bytes":"1"}"#,
            r#"{"concurrency":1.5,"buffer_bytes":"1"}"#,
            r#"{"concurrency":1,"buffer_bytes":"18446744073709551616"}"#,
            r#"{"concurrency":1,"buffer_bytes":9007199254740993}"#,
            r#"{"concurrency":1,"buffer_bytes":"+1"}"#,
        ] {
            assert!(serde_json::from_str::<DownloadWindow>(text).is_err());
        }
        #[cfg(target_pointer_width = "64")]
        assert!(serde_json::to_value(DownloadWindow::new(usize::MAX, 1)).is_err());
    }
}
