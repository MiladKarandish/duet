//! Generated audio used for checking the setup (sync test tone).
//!
//! Sounds are synthesised in memory and written as plain 16-bit stereo WAV
//! files, so Duet needs no bundled assets or extra dependencies to play them.

use std::f64::consts::PI;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BITS_PER_SAMPLE: u16 = 16;

/// A short, identical beep repeated four times. Every listener receives the
/// same train through their own path; whichever headset plays early can be
/// delayed until all four ticks land together.
const TONE_DURATION_S: f64 = 3.0;
const TICK_STARTS_S: [f64; 4] = [0.10, 0.85, 1.60, 2.35];
const TICK_LEN_S: f64 = 0.045;
const FADE_S: f64 = 0.003;
const TONE_HZ: f64 = 1_000.0;
const AMPLITUDE: f64 = 0.5;

fn fade_envelope(t: f64, len: f64) -> f64 {
    if t < FADE_S {
        t / FADE_S
    } else if t > len - FADE_S {
        ((len - t) / FADE_S).max(0.0)
    } else {
        1.0
    }
}

/// Flash-&-click calibration click track: one clean click every
/// [`CALIBRATION_INTERVAL_MS`] after a short lead-in so the playback stream
/// has settled. Long enough for up to four people to adjust their delays.
pub const CALIBRATION_LEAD_IN_MS: u32 = 1_200;
pub const CALIBRATION_INTERVAL_MS: u32 = 1_200;
pub const CALIBRATION_CLICK_COUNT: u32 = 45;
pub const CALIBRATION_TRACK_DURATION_MS: u32 = 55_500;
const CALIBRATION_CLICK_LEN_S: f64 = 0.030;
const CALIBRATION_CLICK_HZ: f64 = 1_000.0;
const CALIBRATION_AMPLITUDE: f64 = 0.25;

/// Mono samples for the sync test tone.
pub fn test_tone_mono() -> Vec<i16> {
    let total = (SAMPLE_RATE as f64 * TONE_DURATION_S) as usize;
    let mut samples = vec![0i16; total];
    for start in TICK_STARTS_S {
        let first = (start * SAMPLE_RATE as f64) as usize;
        let len = (TICK_LEN_S * SAMPLE_RATE as f64) as usize;
        for i in 0..len {
            let t = i as f64 / SAMPLE_RATE as f64;
            let value = (2.0 * PI * TONE_HZ * t).sin() * fade_envelope(t, TICK_LEN_S) * AMPLITUDE;
            if let Some(slot) = samples.get_mut(first + i) {
                *slot = (value * i16::MAX as f64) as i16;
            }
        }
    }
    samples
}

/// Mono samples for the calibration click track (silence between clicks).
pub fn calibration_track_mono() -> Vec<i16> {
    let total = (SAMPLE_RATE as f64 * CALIBRATION_TRACK_DURATION_MS as f64 / 1000.0) as usize;
    let mut samples = vec![0i16; total];
    let len = (CALIBRATION_CLICK_LEN_S * SAMPLE_RATE as f64) as usize;
    for click in 0..CALIBRATION_CLICK_COUNT {
        let start_ms =
            CALIBRATION_LEAD_IN_MS as u64 + click as u64 * CALIBRATION_INTERVAL_MS as u64;
        let first = (start_ms as f64 / 1000.0 * SAMPLE_RATE as f64) as usize;
        for i in 0..len {
            let t = i as f64 / SAMPLE_RATE as f64;
            let value = (2.0 * PI * CALIBRATION_CLICK_HZ * t).sin()
                * fade_envelope(t, CALIBRATION_CLICK_LEN_S)
                * CALIBRATION_AMPLITUDE;
            if let Some(slot) = samples.get_mut(first + i) {
                *slot = (value * i16::MAX as f64) as i16;
            }
        }
    }
    samples
}

/// 16-bit PCM WAV bytes for the calibration click track.
pub fn calibration_track_wav() -> Vec<u8> {
    wav_from_mono(&calibration_track_mono())
}

/// Write the calibration click track to `path` (creating parent directories).
pub fn write_calibration_track(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(path, calibration_track_wav())
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

/// 16-bit PCM WAV bytes for a mono signal (duplicated to stereo).
pub fn wav_from_mono(samples: &[i16]) -> Vec<u8> {
    let channels = CHANNELS as usize;
    let data_len = samples.len() * channels * 2;
    let mut out = Vec::with_capacity(44 + data_len);

    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&CHANNELS.to_le_bytes());
    out.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    let byte_rate = SAMPLE_RATE * CHANNELS as u32 * (BITS_PER_SAMPLE as u32 / 8);
    out.extend_from_slice(&byte_rate.to_le_bytes());
    let block_align = CHANNELS * (BITS_PER_SAMPLE / 8);
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(data_len as u32).to_le_bytes());
    for sample in samples {
        let bytes = sample.to_le_bytes();
        for _ in 0..channels {
            out.extend_from_slice(&bytes);
        }
    }
    out
}

pub fn test_tone_wav() -> Vec<u8> {
    wav_from_mono(&test_tone_mono())
}

/// Write the sync test tone to `path` (creating parent directories).
pub fn write_test_tone(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    fs::write(path, test_tone_wav()).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_u32(bytes: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
    }

    #[test]
    fn wav_header_is_valid() {
        let wav = test_tone_wav();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(read_u32(&wav, 16), 16, "PCM fmt chunk size");
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1, "PCM format");
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 2, "stereo");
        assert_eq!(read_u32(&wav, 24), 48_000);
        assert_eq!(u16::from_le_bytes([wav[34], wav[35]]), 16);
        assert_eq!(&wav[36..40], b"data");
        let data_len = read_u32(&wav, 40) as usize;
        assert_eq!(data_len, wav.len() - 44);
        assert_eq!(read_u32(&wav, 4) as usize, wav.len() - 8);
        assert_eq!(data_len, 48_000 * 3 * 2 * 2, "3 s of stereo 16-bit audio");
    }

    #[test]
    fn tone_has_four_bursts_and_is_silent_between_them() {
        let mono = test_tone_mono();
        let loud =
            |range: std::ops::Range<usize>| mono[range].iter().any(|&s| s.unsigned_abs() > 10_000);
        // Bursts around each tick start.
        for start in TICK_STARTS_S {
            let first = (start * SAMPLE_RATE as f64) as usize;
            assert!(loud(first..first + 480), "tick at {start}s should sound");
        }
        // Quiet gaps between ticks.
        let quiet = |from: f64, to: f64| {
            let a = (from * SAMPLE_RATE as f64) as usize;
            let b = (to * SAMPLE_RATE as f64) as usize;
            mono[a..b].iter().all(|&s| s == 0)
        };
        assert!(quiet(0.0, 0.09));
        assert!(quiet(0.20, 0.84));
        assert!(quiet(0.95, 1.59));
        assert!(quiet(1.70, 2.34));
        assert!(quiet(2.45, 3.0));
    }

    #[test]
    fn peak_is_reasonable_and_faded() {
        let mono = test_tone_mono();
        let peak = mono.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(
            peak > 10_000 && peak < 20_000,
            "peak {peak} should be moderate"
        );
        // Fade-in starts at zero, so the very first sample of a tick is small.
        let first = (TICK_STARTS_S[0] * SAMPLE_RATE as f64) as usize;
        assert!(mono[first].unsigned_abs() < 500);
    }

    #[test]
    fn calibration_track_has_evenly_spaced_clean_clicks() {
        let mono = calibration_track_mono();
        let expected =
            (SAMPLE_RATE as f64 * CALIBRATION_TRACK_DURATION_MS as f64 / 1000.0) as usize;
        assert_eq!(mono.len(), expected);
        let click_len = (CALIBRATION_CLICK_LEN_S * SAMPLE_RATE as f64) as usize;
        for k in 0..CALIBRATION_CLICK_COUNT {
            let start_ms =
                CALIBRATION_LEAD_IN_MS as u64 + k as u64 * CALIBRATION_INTERVAL_MS as u64;
            let first = (start_ms as f64 / 1000.0 * SAMPLE_RATE as f64) as usize;
            let burst = &mono[first..first + click_len];
            assert!(
                burst.iter().any(|s| s.unsigned_abs() > 5_000),
                "click {k} should be audible"
            );
            assert!(
                mono[first - 100..first].iter().all(|&s| s == 0),
                "click {k} should start from silence"
            );
        }
        // Quiet after the final click through the end of the track.
        let last_start = (CALIBRATION_LEAD_IN_MS as u64
            + (CALIBRATION_CLICK_COUNT as u64 - 1) * CALIBRATION_INTERVAL_MS as u64)
            .saturating_add(200) as usize
            * SAMPLE_RATE as usize
            / 1000;
        assert!(mono[last_start..].iter().all(|&s| s == 0));
        let peak = mono.iter().map(|s| s.unsigned_abs()).max().unwrap();
        assert!(peak > 5_000 && peak < 12_000, "peak {peak}");
    }

    #[test]
    fn write_test_tone_creates_file() {
        let mut path = std::env::temp_dir();
        path.push(format!("duet-tone-test-{}/tone.wav", std::process::id()));
        write_test_tone(&path).unwrap();
        assert!(path.exists());
        let written = std::fs::read(&path).unwrap();
        assert_eq!(written, test_tone_wav());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }
}
