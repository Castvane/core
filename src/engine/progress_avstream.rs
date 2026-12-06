use serde::{Deserialize, Serialize};

use super::{command::Redactor, progress_mapping::diagnostic_label};

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct AvStream {
    #[serde(flatten)]
    pub aggregate: AvTrack,
    pub aqueue: u64,
    pub looping: bool,
    pub looping_runtime: u64,
    pub duplicating: bool,
    pub gop: String,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<AvTrack>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio: Option<AvTrack>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct AvTrack {
    pub input: AvIo,
    pub output: AvIo,
    pub queue: u64,
    pub dup: u64,
    pub drop: u64,
    pub enc: u64,
    pub codec: String,
    pub profile: i32,
    pub level: i32,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub pix_fmt: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub width: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub height: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sample_fmt: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub sampling_hz: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub layout: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub channels: u64,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct AvIo {
    pub state: String,
    pub packet: u64,
    pub time: u64,
    pub size_kb: u64,
}

fn is_zero(number: &u64) -> bool {
    *number == 0
}

impl AvStream {
    pub(crate) fn track(&self, kind: &str) -> (&AvTrack, u64) {
        let track = match kind {
            "video" => self.video.as_ref(),
            "audio" => self.audio.as_ref(),
            _ => None,
        };
        track.map_or((&self.aggregate, self.aqueue), |track| (track, 0))
    }

    pub(super) fn parse(payload: &str, redactor: &Redactor) -> Option<(String, Self)> {
        #[derive(Deserialize)]
        struct Record {
            id: String,
            #[serde(flatten)]
            report: AvStream,
        }

        let Record { id, mut report } = serde_json::from_str(payload).ok()?;
        report.gop = diagnostic_label(&report.gop, redactor);
        report.mode = diagnostic_label(&report.mode, redactor);
        for track in std::iter::once(&mut report.aggregate)
            .chain(report.video.iter_mut())
            .chain(report.audio.iter_mut())
        {
            for io in [&mut track.input, &mut track.output] {
                if !matches!(io.state.as_str(), "idle" | "running") {
                    io.state.clear();
                }
            }
            for label in [
                &mut track.codec,
                &mut track.pix_fmt,
                &mut track.sample_fmt,
                &mut track.layout,
            ] {
                *label = diagnostic_label(label, redactor);
            }
        }
        Some((id, report))
    }
}
