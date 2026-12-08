//! Transcription backend powered by the local `superwhisper` CLI
//! (`superwhisper transcribe <file>` + `superwhisper read`).
//!
//! Reuses the app's dual-track speech regions and speaker diarization so
//! speaker labels, clickable waveform timestamps, chapters, and live progress
//! all work identically to the built-in whisper.cpp backend, while delegating
//! speech-to-text to Superwhisper (Cloud when online, Cohere Transcribe when
//! offline, according to the user's Superwhisper settings).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::transcribe::{
    Abort, CANCELLED, Event, Events, Region, Segment, Speakers, WHISPER_RATE, emit, sample_to_ms,
};

/// Maximum chunk length sent to `superwhisper transcribe` at once (30 s).
const MAX_CHUNK_SAMPLES: usize = WHISPER_RATE * 30;
/// Search window around the target split point to find the quietest pause.
const SPLIT_SEARCH_SAMPLES: usize = WHISPER_RATE * 5;
const FRAME_SAMPLES: usize = WHISPER_RATE * 30 / 1000;
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const IDLE_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const CHUNK_TIMEOUT: Duration = Duration::from_secs(120);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Write mono f32 samples (-1.0..=1.0) as a standard 16-bit PCM WAV file.
pub(crate) fn write_pcm16_wav(
    path: &Path,
    samples: &[f32],
    sample_rate: u32,
) -> Result<(), String> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * 2;

    let file = File::create(path)
        .map_err(|e| format!("could not create temp wav {}: {e}", path.display()))?;
    let mut w = BufWriter::new(file);

    let write_err = |e: std::io::Error| format!("could not write temp wav {}: {e}", path.display());
    w.write_all(b"RIFF").map_err(write_err)?;
    w.write_all(&riff_size.to_le_bytes()).map_err(write_err)?;
    w.write_all(b"WAVE").map_err(write_err)?;
    w.write_all(b"fmt ").map_err(write_err)?;
    w.write_all(&16u32.to_le_bytes()).map_err(write_err)?; // PCM fmt chunk size
    w.write_all(&1u16.to_le_bytes()).map_err(write_err)?; // PCM format
    w.write_all(&1u16.to_le_bytes()).map_err(write_err)?; // mono
    w.write_all(&sample_rate.to_le_bytes()).map_err(write_err)?;
    w.write_all(&byte_rate.to_le_bytes()).map_err(write_err)?;
    w.write_all(&2u16.to_le_bytes()).map_err(write_err)?; // block align
    w.write_all(&16u16.to_le_bytes()).map_err(write_err)?; // bits per sample
    w.write_all(b"data").map_err(write_err)?;
    w.write_all(&data_bytes.to_le_bytes()).map_err(write_err)?;

    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let pcm = (clamped * i16::MAX as f32).round() as i16;
        w.write_all(&pcm.to_le_bytes()).map_err(write_err)?;
    }
    w.flush().map_err(write_err)?;
    Ok(())
}

/// Split regions longer than `MAX_CHUNK_SAMPLES` at the quietest 30 ms frame
/// near the chunk boundary so long turns still get crisp timestamps.
pub(crate) fn split_region(track: &[f32], region: Region) -> Vec<Region> {
    let mut out = Vec::new();
    let mut start = region.start;
    let mut onset = region.onset;
    let end = region.end.min(track.len());

    while end.saturating_sub(start) > MAX_CHUNK_SAMPLES {
        let target = start + MAX_CHUNK_SAMPLES;
        let lo = target.saturating_sub(SPLIT_SEARCH_SAMPLES).max(start + FRAME_SAMPLES);
        let hi = target.min(end.saturating_sub(FRAME_SAMPLES));
        let mut best_pos = target.min(end);
        let mut best_energy = f32::INFINITY;
        let mut pos = lo;
        while pos + FRAME_SAMPLES <= hi {
            let energy: f32 = track[pos..pos + FRAME_SAMPLES]
                .iter()
                .map(|s| s * s)
                .sum();
            if energy < best_energy {
                best_energy = energy;
                best_pos = pos + FRAME_SAMPLES / 2;
            }
            pos += FRAME_SAMPLES;
        }
        out.push(Region {
            start,
            onset: onset.max(start).min(best_pos),
            end: best_pos,
        });
        start = best_pos;
        onset = best_pos;
    }

    if end > start {
        out.push(Region {
            start,
            onset: onset.max(start).min(end),
            end,
        });
    }
    out
}

fn next_temp_wav() -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "omarchy-meeting-recorder-sw-{}-{n}.wav",
        std::process::id()
    ))
}

fn binary_name() -> String {
    std::env::var("OMARCHY_MEETING_SUPERWHISPER_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "superwhisper".to_owned())
}

#[derive(Debug, PartialEq, Eq)]
enum StartResponse {
    AsyncSession(u64),
    ImmediateText(String),
}

#[derive(Debug, PartialEq, Eq)]
enum ReadPoll {
    Pending,
    Superseded(u64),
    Done {
        text: String,
        language: Option<String>,
    },
}

fn non_empty_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_start_response(stdout: &str) -> Result<StartResponse, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(StartResponse::ImmediateText(String::new()));
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return Ok(StartResponse::ImmediateText(trimmed.to_owned()));
    };
    if val.get("ok").and_then(Value::as_bool) == Some(false) {
        let detail = non_empty_str(&val, "error").unwrap_or_else(|| trimmed.to_owned());
        return Err(format!("superwhisper transcribe rejected request: {detail}"));
    }
    if let Some(id) = val.get("session_id").and_then(Value::as_u64) {
        return Ok(StartResponse::AsyncSession(id));
    }
    if let Some(err) = non_empty_str(&val, "error") {
        return Err(format!("superwhisper transcribe failed: {err}"));
    }
    Ok(StartResponse::ImmediateText(trimmed.to_owned()))
}

fn parse_read_response(stdout: &str, expected_session_id: u64) -> Result<ReadPoll, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(ReadPoll::Pending);
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("invalid JSON from superwhisper read: {e}"))?;
    let Some(session_id) = val.get("session_id").and_then(Value::as_u64) else {
        return Ok(ReadPoll::Pending);
    };
    if session_id < expected_session_id {
        return Ok(ReadPoll::Pending);
    }
    if session_id > expected_session_id {
        return Ok(ReadPoll::Superseded(session_id));
    }
    if let Some(err) = non_empty_str(&val, "error") {
        return Err(format!("superwhisper transcription failed: {err}"));
    }
    let text = ["prepared", "vocabulary_corrected", "raw", "text", "inserted_text"]
        .into_iter()
        .find_map(|k| non_empty_str(&val, k))
        .unwrap_or_default();
    let language = non_empty_str(&val, "language");
    Ok(ReadPoll::Done { text, language })
}

fn format_cmd_failure(bin: &str, subcmd: &str, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = match (stderr.is_empty(), stdout.is_empty()) {
        (false, false) => format!("{stderr} ({stdout})"),
        (false, true) => stderr,
        (true, false) => stdout,
        (true, true) => format!("exited with {}", output.status),
    };
    format!("{bin} {subcmd} failed: {detail}")
}

fn wait_until_idle(bin: &str, abort: &Abort) -> Result<(), String> {
    let deadline = Instant::now() + IDLE_WAIT_TIMEOUT;
    loop {
        if abort.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let Ok(output) = Command::new(bin).arg("status").output() else {
            return Ok(());
        };
        if !output.status.success() {
            return Ok(());
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let Ok(val) = serde_json::from_str::<Value>(stdout.trim()) else {
            return Ok(());
        };
        match val.get("phase").and_then(Value::as_str) {
            None | Some("idle") => return Ok(()),
            Some(phase) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "{bin} stayed busy (phase: {phase}) for {}s",
                        IDLE_WAIT_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        }
    }
}

pub(crate) fn transcribe_wav(
    bin: &str,
    wav_path: &Path,
    abort: &Abort,
) -> Result<(String, Option<String>), String> {
    wait_until_idle(bin, abort)?;

    let output = Command::new(bin)
        .arg("transcribe")
        .arg(wav_path)
        .output()
        .map_err(|e| format!("could not run {bin} transcribe: {e}"))?;
    if !output.status.success() {
        return Err(format_cmd_failure(bin, "transcribe", &output));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let session_id = match parse_start_response(&stdout)? {
        StartResponse::ImmediateText(text) => return Ok((text, None)),
        StartResponse::AsyncSession(id) => id,
    };

    let deadline = Instant::now() + CHUNK_TIMEOUT;
    loop {
        if abort.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let read_out = Command::new(bin)
            .arg("read")
            .output()
            .map_err(|e| format!("could not run {bin} read: {e}"))?;
        if read_out.status.success() {
            let read_stdout = String::from_utf8_lossy(&read_out.stdout);
            match parse_read_response(&read_stdout, session_id)? {
                ReadPoll::Done { text, language } => return Ok((text, language)),
                ReadPoll::Superseded(other) => {
                    return Err(format!(
                        "{bin} session {session_id} was superseded by session {other}"
                    ));
                }
                ReadPoll::Pending => {}
            }
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for {bin} session {session_id} after {}s",
                CHUNK_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Transcribe all speech regions of one track through `superwhisper transcribe`.
pub(crate) fn side_pass(
    track: &[f32],
    regions: &[Region],
    speakers: &Speakers,
    progress_range: (f64, f64),
    events: &Events,
    abort: &Abort,
) -> Result<(Vec<Segment>, Option<String>), String> {
    let bin = binary_name();
    let chunks: Vec<Region> = regions
        .iter()
        .copied()
        .flat_map(|r| split_region(track, r))
        .collect();
    let total_samples: usize = chunks
        .iter()
        .map(|r| r.end.saturating_sub(r.start))
        .sum::<usize>()
        .max(1);

    emit(
        events,
        Event::Stage("Transcribing with Superwhisper…".into()),
    );

    let mut segments = Vec::new();
    let mut detected_language: Option<String> = None;
    let mut done_samples = 0usize;
    let (p0, p1) = progress_range;

    for chunk in chunks {
        if abort.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        let end = chunk.end.min(track.len());
        if end <= chunk.start {
            continue;
        }
        let slice = &track[chunk.start..end];
        let wav_guard = TempFileGuard(next_temp_wav());
        write_pcm16_wav(&wav_guard.0, slice, WHISPER_RATE as u32)?;
        let (text, lang) = transcribe_wav(&bin, &wav_guard.0, abort)?;
        drop(wav_guard);

        if detected_language.is_none() && lang.is_some() {
            detected_language = lang;
        }

        done_samples += end - chunk.start;
        let frac = (done_samples as f64 / total_samples as f64).clamp(0.0, 1.0);
        emit(events, Event::Progress(p0 + (p1 - p0) * frac));

        if text.is_empty() {
            continue;
        }
        let start_ms = sample_to_ms(chunk.onset);
        let end_ms = sample_to_ms(end);
        let speaker = speakers.speaker(start_ms, end_ms);
        emit(events, Event::Segment(format!("{speaker}: {text}")));
        segments.push(Segment {
            start_ms,
            end_ms,
            speaker,
            text,
        });
    }

    Ok((segments, detected_language))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_valid_pcm16_wav_header_and_samples() {
        let wav = next_temp_wav();
        write_pcm16_wav(&wav, &[0.0, 1.0, -1.0, 0.5], 16_000).unwrap();
        let bytes = std::fs::read(&wav).unwrap();
        let _ = std::fs::remove_file(&wav);

        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(&bytes[12..16], b"fmt ");
        assert_eq!(&bytes[36..40], b"data");
        assert_eq!(bytes.len(), 44 + 8);
        let s0 = i16::from_le_bytes([bytes[44], bytes[45]]);
        let s1 = i16::from_le_bytes([bytes[46], bytes[47]]);
        let s2 = i16::from_le_bytes([bytes[48], bytes[49]]);
        assert_eq!(s0, 0);
        assert_eq!(s1, i16::MAX);
        assert_eq!(s2, -i16::MAX);
    }

    #[test]
    fn splits_long_region_at_quietest_pause() {
        let mut track = vec![0.5f32; WHISPER_RATE * 45];
        // Insert a silent pause right at 28 seconds.
        let pause_start = WHISPER_RATE * 28;
        for s in &mut track[pause_start..pause_start + FRAME_SAMPLES * 2] {
            *s = 0.0;
        }
        let region = Region {
            start: 0,
            onset: 0,
            end: track.len(),
        };
        let parts = split_region(&track, region);
        assert_eq!(parts.len(), 2);
        assert!(parts[0].end >= pause_start && parts[0].end <= pause_start + FRAME_SAMPLES * 2);
        assert_eq!(parts[1].start, parts[0].end);
        assert_eq!(parts[1].end, track.len());
    }

    #[test]
    fn parses_async_start_response_and_errors() {
        assert_eq!(
            parse_start_response(r#"{"ok":true,"session_id":76}"#).unwrap(),
            StartResponse::AsyncSession(76)
        );
        assert_eq!(
            parse_start_response("plain transcript").unwrap(),
            StartResponse::ImmediateText("plain transcript".into())
        );
        let err = parse_start_response(r#"{"ok":false,"error":"busy"}"#).unwrap_err();
        assert!(err.contains("busy"));
    }

    #[test]
    fn parses_read_response_prefers_prepared_and_handles_silence_and_errors() {
        assert_eq!(
            parse_read_response(r#"{"session_id":75,"prepared":"old"}"#, 76).unwrap(),
            ReadPoll::Pending
        );
        assert_eq!(
            parse_read_response(r#"{"session_id":78,"prepared":"newer"}"#, 76).unwrap(),
            ReadPoll::Superseded(78)
        );
        assert_eq!(
            parse_read_response(
                r#"{"session_id":76,"prepared":"Hello World.","text":"hello world.","language":"en"}"#,
                76
            )
            .unwrap(),
            ReadPoll::Done {
                text: "Hello World.".into(),
                language: Some("en".into()),
            }
        );
        assert_eq!(
            parse_read_response(
                r#"{"session_id":77,"raw":"","text":"","warning":"No speech detected"}"#,
                77
            )
            .unwrap(),
            ReadPoll::Done {
                text: String::new(),
                language: None,
            }
        );
        let err = parse_read_response(
            r#"{"session_id":76,"error":"Cannot read cloud audio"}"#,
            76,
        )
        .unwrap_err();
        assert!(err.contains("Cannot read cloud audio"));
    }
}
