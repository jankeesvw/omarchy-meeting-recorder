//! Transcription backend powered by the local `superwhisper` CLI
//! (`superwhisper transcribe <file>`).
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

use crate::transcribe::{
    Abort, CANCELLED, Event, Events, Region, Segment, Speakers, WHISPER_RATE, emit, sample_to_ms,
};

/// Maximum chunk length sent to `superwhisper transcribe` at once (30 s).
const MAX_CHUNK_SAMPLES: usize = WHISPER_RATE * 30;
/// Search window around the target split point to find the quietest pause.
const SPLIT_SEARCH_SAMPLES: usize = WHISPER_RATE * 5;
const FRAME_SAMPLES: usize = WHISPER_RATE * 30 / 1000;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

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

pub(crate) fn transcribe_wav(bin: &str, wav_path: &Path) -> Result<String, String> {
    let output = Command::new(bin)
        .arg("transcribe")
        .arg(wav_path)
        .output()
        .map_err(|e| format!("could not run {bin} transcribe: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("{bin} transcribe exited with {}", output.status)
        } else {
            format!("{bin} transcribe failed: {stderr}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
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
        let wav_path = next_temp_wav();
        write_pcm16_wav(&wav_path, slice, WHISPER_RATE as u32)?;
        let res = transcribe_wav(&bin, &wav_path);
        let _ = std::fs::remove_file(&wav_path);
        let text = res?;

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

    Ok((segments, None))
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
}
