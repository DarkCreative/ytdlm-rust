use crate::{Result, YtdlmError};

pub const MIN_PLAYBACK_SPEED: f64 = 0.10;
pub const MAX_PLAYBACK_SPEED: f64 = 4.00;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SpeedMode {
    #[default]
    Auto,
    Ffmpeg,
    Container,
}

/// Normalizes a speed to the supported `[0.10, 4.00]` range and two decimals.
pub fn normalize_speed(speed: f64) -> f64 {
    if !speed.is_finite() || speed <= 0.0 {
        return 1.0;
    }
    let clamped = speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
    (clamped * 100.0).round() / 100.0
}

/// Parses CLI speed input and rejects malformed or non-positive values.
pub fn parse_speed_checked(speed: &str) -> Result<f64> {
    let normalized_decimal = speed.trim().replace(',', ".");
    let parsed = normalized_decimal
        .parse::<f64>()
        .map_err(|_| YtdlmError::Input("speed must be a number from 0.10 to 4.00".to_owned()))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return Err(YtdlmError::Input(
            "speed must be positive and finite".to_owned(),
        ));
    }
    Ok(normalize_speed(parsed))
}

/// Compatibility parser; invalid values use the historical default of `1.0`.
pub fn parse_speed(speed: &str) -> f64 {
    parse_speed_checked(speed).unwrap_or(1.0)
}

/// Builds the pitch-preserving FFmpeg `atempo` chain.
pub fn build_atempo_filter(speed: f64) -> String {
    build_speed_filter(speed, true)
}

/// Builds either a pitch-preserving atempo chain or analog-tape resampling filter.
pub fn build_speed_filter(speed: f64, preserve_pitch: bool) -> String {
    let speed = normalize_speed(speed);
    if (speed - 1.0).abs() < 1e-4 {
        return "atempo=1.0".to_owned();
    }
    if !preserve_pitch {
        let sample_rate = 48_000_u64;
        let target_rate = ((sample_rate as f64 * speed).round() as u64).max(4_800);
        return format!("asetrate={target_rate},aresample={sample_rate}");
    }

    let mut stages = Vec::with_capacity(4);
    let mut remainder = speed;
    while remainder < 0.5 - 1e-6 {
        stages.push("atempo=0.5".to_owned());
        remainder /= 0.5;
    }
    while remainder > 2.0 + 1e-6 {
        stages.push("atempo=2.0".to_owned());
        remainder /= 2.0;
    }
    let final_stage = (remainder * 10_000.0).round() / 10_000.0;
    if (final_stage - 1.0).abs() > 1e-4 || stages.is_empty() {
        stages.push(format!("atempo={final_stage}"));
    }
    stages.join(",")
}
