use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use regex::Regex;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::{
    Progress, Runtime,
    command::Redactor,
    model::{StreamFormat, StreamProgress},
    progress_mapping::{FilterMapping, diagnostic_label},
    unix_now,
};

const LOG_LINE_BYTES: usize = 2048;
const JSON_LINE_BYTES: usize = 32 * 1024;
const STREAMS_PER_DIRECTION: usize = 32;
const TEE_DESTINATIONS: usize = 16;

pub fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
pub struct Heartbeat(pub Option<Instant>);

pub async fn collect(
    stdout: impl AsyncRead + Unpin,
    state: Arc<Mutex<Runtime>>,
    heartbeat: Arc<Mutex<Heartbeat>>,
) {
    let mut progress = Progress::default();
    lines(stdout, LOG_LINE_BYTES, |line| {
        let Some((key, value)) = line.split_once('=') else {
            return;
        };
        let value = value.trim();
        let number = |suffix: &str| {
            value
                .strip_suffix(suffix)
                .unwrap_or(value)
                .parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .unwrap_or(0.0)
        };
        match key {
            "frame" => progress.frame = value.parse().unwrap_or(0),
            "fps" => progress.fps = number(""),
            "stream_0_0_q" => progress.quality = number(""),
            "total_size" => progress.bytes = value.parse().unwrap_or(0),
            "out_time_us" => progress.seconds = number("") / 1_000_000.0,
            "bitrate" => progress.bitrate = number("kbits/s"),
            "speed" => progress.speed = number("x"),
            "drop_frames" => progress.drop = value.parse().unwrap_or(0),
            "dup_frames" => progress.dup = value.parse().unwrap_or(0),
            "progress" => {
                let mut state = lock(&state);
                // An FFmpeg build emitting both forms keeps the richer stderr record.
                if state.progress.inputs.is_empty() && state.progress.outputs.is_empty() {
                    publish(&mut state, &heartbeat, progress.clone());
                }
            }
            _ => {}
        }
    })
    .await;
}

#[derive(Deserialize)]
struct JsonProgress<'a> {
    #[serde(default)]
    inputs: Vec<StreamProgress>,
    #[serde(default)]
    outputs: Vec<StreamProgress>,
    frame: u64,
    #[serde(default)]
    packet: u64,
    #[serde(default)]
    q: f64,
    #[serde(default)]
    size_bytes: u64,
    time: &'a str,
    #[serde(default)]
    speed: f64,
    #[serde(default)]
    dup: u64,
    #[serde(default)]
    drop: u64,
}

fn json_clock(value: &str) -> Option<f64> {
    let (negative, value) = value
        .strip_prefix('-')
        .map_or((false, value), |v| (true, v));
    let (hours, rest) = value.split_once('h')?;
    let (minutes, seconds) = rest.split_once('m')?;
    let hours = hours.parse::<u32>().ok()?;
    let minutes = minutes.parse::<u32>().ok()?;
    let seconds = seconds.strip_suffix('s')?.parse::<f64>().ok()?;
    if minutes >= 60 || !(0.0..60.0).contains(&seconds) {
        return None;
    }
    let seconds = f64::from(hours) * 3600.0 + f64::from(minutes) * 60.0 + seconds;
    Some(if negative { -seconds } else { seconds })
}

fn extended_progress(payload: &str) -> Option<Progress> {
    let mut report: JsonProgress<'_> = serde_json::from_str(payload).ok()?;
    report.inputs.truncate(STREAMS_PER_DIRECTION);
    report.outputs.truncate(STREAMS_PER_DIRECTION);
    for stream in report.inputs.iter_mut().chain(&mut report.outputs) {
        stream.tee.truncate(TEE_DESTINATIONS);
        for tee in &mut stream.tee {
            if !matches!(tee.state.as_str(), "running" | "failed") {
                tee.state.clear();
            }
            if !matches!(tee.fifo_state.as_str(), "running" | "restarting" | "failed") {
                tee.fifo_state.clear();
            }
        }
    }
    let seconds = json_clock(report.time).unwrap_or_default();
    let bitrate = (report.size_bytes as f64 * 0.008) / seconds;
    let bitrate = if seconds > 0.0 && bitrate.is_finite() {
        bitrate
    } else {
        0.0
    };
    Some(Progress {
        frame: report.frame,
        packet: report.packet,
        fps: report
            .outputs
            .first()
            .map_or(0.0, |stream| stream.framerate.avg),
        quality: report.q,
        bytes: report.size_bytes,
        seconds,
        bitrate,
        speed: report.speed,
        drop: report.drop,
        dup: report.dup,
        inputs: report.inputs,
        outputs: report.outputs,
        ..Progress::default()
    })
}

fn publish(state: &mut Runtime, heartbeat: &Mutex<Heartbeat>, mut progress: Progress) {
    let advanced = progress.frame > state.progress.frame
        || progress.seconds > state.progress.seconds
        || progress.packet > state.progress.packet;
    if advanced {
        lock(heartbeat).0 = Some(Instant::now());
    }
    progress.started = state.progress.started || advanced;
    progress.input_labels = std::mem::take(&mut state.progress.input_labels);
    progress.output_labels = std::mem::take(&mut state.progress.output_labels);
    progress.input_formats = std::mem::take(&mut state.progress.input_formats);
    progress.output_formats = std::mem::take(&mut state.progress.output_formats);
    progress.mapping = std::mem::take(&mut state.progress.mapping);
    progress.avstream = std::mem::take(&mut state.progress.avstream);
    for output in progress
        .outputs
        .iter_mut()
        .filter(|output| output.tee.is_empty())
    {
        // The trailer can omit tee state after closing the destinations.
        // Keep the last sample with the same stream identity for the run report.
        if let Some(previous) = state
            .progress
            .outputs
            .iter_mut()
            .find(|previous| (previous.index, previous.stream) == (output.index, output.stream))
        {
            output.tee = std::mem::take(&mut previous.tee);
        }
    }
    state.progress = progress;
}

fn stream_formats(payload: &str, redactor: &Redactor) -> Option<Vec<StreamFormat>> {
    let mut formats: Vec<StreamFormat> = serde_json::from_str(payload).ok()?;
    formats.truncate(STREAMS_PER_DIRECTION);
    for stream in &mut formats {
        stream.tee.truncate(TEE_DESTINATIONS);
        for destination in &mut stream.tee {
            destination.id = diagnostic_label(&destination.id, redactor);
            destination.format = diagnostic_label(&destination.format, redactor);
        }
        for value in [
            &mut stream.format,
            &mut stream.kind,
            &mut stream.codec,
            &mut stream.coder,
            &mut stream.pix_fmt,
            &mut stream.sample_fmt,
            &mut stream.layout,
        ] {
            if value.len() > 64
                || !value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric()
                        || matches!(byte, b' ' | b'+' | b'-' | b'_' | b'.' | b'(' | b')' | b',')
                })
            {
                value.clear();
            }
        }
    }
    Some(formats)
}

pub async fn collect_logs(
    stderr: impl AsyncRead + Unpin,
    state: Arc<Mutex<Runtime>>,
    heartbeat: Arc<Mutex<Heartbeat>>,
    redactor: Arc<Redactor>,
    inputs: Vec<String>,
    patterns: Vec<Regex>,
    limit: usize,
) {
    lines(stderr, JSON_LINE_BYTES, |line| {
        if let Some(payload) = line
            .strip_prefix("[info] ")
            .unwrap_or(line)
            .strip_prefix("avstream.progress:")
        {
            if let Some((id, report)) =
                super::progress_avstream::AvStream::parse(payload, &redactor)
            {
                let mut state = lock(&state);
                for (index, input) in inputs.iter().take(STREAMS_PER_DIRECTION).enumerate() {
                    if input == &id {
                        state.progress.avstream.insert(index, report.clone());
                    }
                }
            }
            return;
        }
        if let Some(payload) = line.strip_prefix("ffmpeg.progress:") {
            if let Some(progress) = extended_progress(payload) {
                publish(&mut lock(&state), &heartbeat, progress);
            }
            return;
        }
        if let Some(payload) = line.strip_prefix("ffmpeg.mapping:") {
            if let Some(mapping) = FilterMapping::parse(payload, &redactor) {
                lock(&state).progress.mapping = mapping;
            }
            return;
        }
        for (prefix, input) in [("ffmpeg.inputs:", true), ("ffmpeg.outputs:", false)] {
            if let Some(payload) = line.strip_prefix(prefix) {
                if let Some(formats) = stream_formats(payload, &redactor) {
                    let mut state = lock(&state);
                    let destination = if input {
                        &mut state.progress.input_formats
                    } else {
                        &mut state.progress.output_formats
                    };
                    for format in formats {
                        if let Some(existing) = destination
                            .iter_mut()
                            .find(|old| (old.index, old.stream) == (format.index, format.stream))
                        {
                            *existing = format;
                        } else if destination.len() < STREAMS_PER_DIRECTION {
                            destination.push(format);
                        }
                    }
                }
                return;
            }
        }
        // Raw filter arguments and HLS URLs stay out of process reports.
        if limit == 0 || line.len() > LOG_LINE_BYTES || line.starts_with("hls.streammap:") {
            return;
        }
        let line = redactor.clean(line);
        let mut state = lock(&state);
        while state.active.log.len() >= limit || state.log_bytes + line.len() > 128 * 1024 {
            let Some(removed) = state.active.log.pop_front() else {
                break;
            };
            state.log_bytes = state.log_bytes.saturating_sub(removed[1].len());
        }
        state.log_bytes += line.len();
        let active = &mut state.active;
        for regex in &patterns {
            if regex.is_match(&line) {
                let count = active.lines.entry(regex.as_str().to_owned()).or_default();
                *count = count.saturating_add(1);
                if active.matches.len() < 32 && !active.matches.contains(&line) {
                    active.matches.push(line.clone());
                }
            }
        }
        active.log.push_back([unix_now().to_string(), line]);
    })
    .await;
}

async fn lines(
    mut reader: impl AsyncRead + Unpin,
    max_bytes: usize,
    mut consume: impl FnMut(&str),
) {
    let mut buffer = [0; 8192];
    let mut line = Vec::with_capacity(LOG_LINE_BYTES);
    let mut truncated = false;
    while let Ok(read) = reader.read(&mut buffer).await {
        if read == 0 {
            break;
        }
        for &byte in &buffer[..read] {
            if matches!(byte, b'\n' | b'\r') {
                if !truncated && !line.is_empty() {
                    consume(&String::from_utf8_lossy(&line));
                }
                line.clear();
                truncated = false;
            } else if line.len() < max_bytes {
                line.push(byte);
            } else {
                truncated = true;
            }
        }
    }
    if !truncated && !line.is_empty() {
        consume(&String::from_utf8_lossy(&line));
    }
}
