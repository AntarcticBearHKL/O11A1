//! In-app audio effects: 10-band equalizer, loudness levelling and output gain.
//!
//! Ported 1:1 from the mobile AudioFxController (commit fc40e21): the same
//! 10 bands, the same seven presets, the same 3-band compressor parameters
//! (attack 5 ms, release 120 ms, ratio 1..8, threshold -12..-36 dB, post gain
//! 0..+6 dB, input gain 0..+4 dB) and the same -6..+6 dB output gain.
//!
//! Audio arrives as interleaved 48 kHz stereo `s16le` chunks from the ffmpeg
//! audio child. Processing stays in this process, so a settings change applies
//! to the next 20 ms chunk without restarting the child.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const BANDS: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

pub const PRESET_NAMES: [&str; 7] = ["默认", "流行", "摇滚", "人声", "低音", "电子", "古典"];

const PRESETS: [[f32; 10]; 7] = [
    [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
    [-1.0, 0.0, 1.0, 3.0, 4.0, 3.0, 1.0, 0.0, -1.0, -2.0],
    [4.0, 3.0, 1.0, -1.0, -2.0, 0.0, 2.0, 3.0, 4.0, 3.0],
    [-3.0, -2.0, 0.0, 2.0, 4.0, 4.0, 2.0, 1.0, 0.0, -1.0],
    [6.0, 5.0, 4.0, 2.0, 0.0, -1.0, -2.0, -2.0, -1.0, 0.0],
    [5.0, 4.0, 2.0, 0.0, -1.0, 1.0, 2.0, 4.0, 5.0, 4.0],
    [0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0, -1.0],
];

const DEFAULT_STRENGTH: f32 = 0.55;

fn default_strength() -> f32 {
    DEFAULT_STRENGTH
}

fn default_gains() -> [f32; 10] {
    [0.0; 10]
}

/// Everything the audio panel edits. Stored in `audio_fx.json` beside
/// `settings.json` so the mobile panel's shared preferences have a direct
/// desktop counterpart.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FxSettings {
    pub enabled: bool,
    pub unify: bool,
    #[serde(default = "default_strength")]
    pub strength: f32,
    pub preamp: f32,
    /// -1 = custom (a band was dragged), 0..=6 = one of [`PRESET_NAMES`].
    pub preset: i32,
    #[serde(default = "default_gains")]
    pub gains: [f32; 10],
}

impl Default for FxSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            unify: false,
            strength: DEFAULT_STRENGTH,
            preamp: 0.0,
            preset: 0,
            gains: PRESETS[0],
        }
    }
}

impl FxSettings {
    pub fn normalised(mut self) -> Self {
        self.strength = self.strength.clamp(0.0, 1.0);
        self.preamp = self.preamp.clamp(-6.0, 6.0);
        self.preset = self.preset.clamp(-1, PRESETS.len() as i32 - 1);
        for gain in &mut self.gains {
            *gain = gain.clamp(-12.0, 12.0);
        }
        if self.preset >= 0 {
            // The stored gains are authoritative (a preset can be edited by
            // hand), but a fresh preset value with all-zero gains is repaired
            // to the preset curve.
            if self.gains.iter().all(|gain| *gain == 0.0) {
                self.gains = PRESETS[self.preset as usize];
            }
        }
        self
    }

    pub fn summary(&self) -> String {
        if !self.enabled {
            return "关闭".to_string();
        }
        let name = if self.preset >= 0 && (self.preset as usize) < PRESET_NAMES.len() {
            PRESET_NAMES[self.preset as usize]
        } else {
            "自定义"
        };
        if self.unify {
            format!("{name} · 统一")
        } else {
            name.to_string()
        }
    }

    pub fn set_preset(&mut self, index: usize) {
        let index = index.min(PRESETS.len() - 1);
        self.preset = index as i32;
        self.gains = PRESETS[index];
    }

    pub fn reset(&mut self) {
        self.preset = 0;
        self.gains = PRESETS[0];
        self.preamp = 0.0;
        self.strength = DEFAULT_STRENGTH;
    }

    /// Response curve the panel draws: log-frequency, smoothstep between
    /// bands, exactly like the mobile `response()` helper.
    pub fn response(&self, frequencies: &[f32]) -> Vec<f32> {
        let log_bands: Vec<f32> = BANDS.iter().map(|band| band.log10()).collect();
        frequencies
            .iter()
            .map(|frequency| {
                let frequency = frequency.max(20.0);
                let log_frequency = frequency.log10();
                if log_frequency <= log_bands[0] {
                    self.gains[0]
                } else if log_frequency >= log_bands[BANDS.len() - 1] {
                    self.gains[BANDS.len() - 1]
                } else {
                    let mut high = 1;
                    while high < BANDS.len() && log_bands[high] < log_frequency {
                        high += 1;
                    }
                    let low = high - 1;
                    let span = log_bands[high] - log_bands[low];
                    let mut t = if span.abs() < f32::EPSILON {
                        0.0
                    } else {
                        (log_frequency - log_bands[low]) / span
                    };
                    t = t * t * (3.0 - 2.0 * t);
                    self.gains[low] + (self.gains[high] - self.gains[low]) * t
                }
            })
            .collect()
    }
}

pub type SharedFx = Arc<Mutex<FxSettings>>;

pub fn shared(settings: FxSettings) -> SharedFx {
    Arc::new(Mutex::new(settings.normalised()))
}

pub fn store_path() -> PathBuf {
    o11a1::paths::root().join("audio_fx.json")
}

pub fn load() -> FxSettings {
    let Some(data) = std::fs::read_to_string(store_path()).ok() else {
        return FxSettings::default();
    };
    serde_json::from_str::<FxSettings>(&data)
        .map(FxSettings::normalised)
        .unwrap_or_default()
}

pub fn save(settings: &FxSettings) {
    let settings = settings.clone().normalised();
    let Ok(data) = serde_json::to_string_pretty(&settings) else {
        return;
    };
    let path = store_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&path, data) {
        crate::log::line(&format!("audio fx save failed: {error:#}"));
    }
}

pub fn read(shared: &SharedFx) -> FxSettings {
    shared
        .lock()
        .map(|settings| settings.clone())
        .unwrap_or_default()
}

pub fn write(shared: &SharedFx, settings: FxSettings) -> FxSettings {
    let settings = settings.normalised();
    if let Ok(mut slot) = shared.lock() {
        *slot = settings.clone();
    }
    settings
}

// --------------------------------------------------------------------- DSP

const SAMPLE_RATE: f64 = 48_000.0;

fn db_to_gain(db: f32) -> f64 {
    10f64.powf(db as f64 / 20.0)
}

#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: [f64; 2],
    z2: [f64; 2],
}

impl Biquad {
    fn identity() -> Self {
        Self {
            b0: 1.0,
            ..Default::default()
        }
    }

    fn set(&mut self, b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) {
        if a0.abs() < 1e-12 {
            return;
        }
        self.b0 = b0 / a0;
        self.b1 = b1 / a0;
        self.b2 = b2 / a0;
        self.a1 = a1 / a0;
        self.a2 = a2 / a0;
    }

    fn peaking(frequency: f32, gain_db: f32, q: f64) -> Self {
        let mut filter = Self::identity();
        let a = 10f64.powf(gain_db as f64 / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * frequency as f64 / SAMPLE_RATE;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        filter.set(
            1.0 + alpha * a,
            -2.0 * cos,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos,
            1.0 - alpha / a,
        );
        filter
    }

    /// Second-order Butterworth low-pass (Q = 1/sqrt(2)); two in series make
    /// the LR4 splits used by the three-band compressor.
    fn low_pass(frequency: f32) -> Self {
        let mut filter = Self::identity();
        let w0 = 2.0 * std::f64::consts::PI * frequency as f64 / SAMPLE_RATE;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        filter.set(
            (1.0 - cos) * 0.5,
            1.0 - cos,
            (1.0 - cos) * 0.5,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        );
        filter
    }

    fn high_pass(frequency: f32) -> Self {
        let mut filter = Self::identity();
        let w0 = 2.0 * std::f64::consts::PI * frequency as f64 / SAMPLE_RATE;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
        filter.set(
            (1.0 + cos) * 0.5,
            -(1.0 + cos),
            (1.0 + cos) * 0.5,
            1.0 + alpha,
            -2.0 * cos,
            1.0 - alpha,
        );
        filter
    }

    fn process(&mut self, channel: usize, input: f64) -> f64 {
        let output = self.b0 * input + self.z1[channel];
        self.z1[channel] = self.b1 * input - self.a1 * output + self.z2[channel];
        self.z2[channel] = self.b2 * input - self.a2 * output;
        output
    }

    fn reset(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }
}

#[derive(Clone, Copy)]
struct Band {
    threshold: f64,
    ratio: f64,
    attack: f64,
    release: f64,
    post_gain: f64,
    env: f64,
}

impl Band {
    fn new(strength: f32, post_gain_db: f32) -> Self {
        let strength = strength.clamp(0.0, 1.0) as f64;
        Self {
            threshold: -12.0 - 24.0 * strength,
            ratio: 1.0 + 7.0 * strength,
            attack: (-1.0 / (SAMPLE_RATE * 0.005)).exp(),
            release: (-1.0 / (SAMPLE_RATE * 0.120)).exp(),
            post_gain: db_to_gain(post_gain_db),
            env: 0.0,
        }
    }

    /// Linked-stereo peak compressor, one gain for both channels.
    fn gain(&mut self, left: f64, right: f64) -> f64 {
        let peak = left.abs().max(right.abs());
        if peak > self.env {
            self.env = self.attack * self.env + (1.0 - self.attack) * peak;
        } else {
            self.env = self.release * self.env + (1.0 - self.release) * peak;
        }
        let level_db = 20.0 * (self.env + 1e-9).log10();
        let over = (level_db - self.threshold).max(0.0);
        let reduction_db = over * (1.0 - 1.0 / self.ratio);
        let gain = db_to_gain((-reduction_db) as f32);
        gain * self.post_gain
    }

    fn reset(&mut self) {
        self.env = 0.0;
    }
}

/// Three LR4 bands with per-band compressors, summed back together.
struct Compressor {
    low: [Biquad; 2],
    mid_high_pass: [Biquad; 2],
    mid_low_pass: [Biquad; 2],
    high: [Biquad; 2],
    bands: [Band; 3],
}

impl Compressor {
    fn new(settings: &FxSettings) -> Self {
        let strength = settings.strength;
        let post = 6.0 * strength;
        Self {
            low: [Biquad::low_pass(200.0), Biquad::low_pass(200.0)],
            mid_high_pass: [Biquad::high_pass(200.0), Biquad::high_pass(200.0)],
            mid_low_pass: [Biquad::low_pass(2000.0), Biquad::low_pass(2000.0)],
            high: [Biquad::high_pass(2000.0), Biquad::high_pass(2000.0)],
            bands: [
                Band::new(strength, post),
                Band::new(strength, post),
                Band::new(strength, post),
            ],
        }
    }

    fn process(&mut self, left: f64, right: f64) -> (f64, f64) {
        let mut low = (left, right);
        for filter in &mut self.low {
            low.0 = filter.process(0, low.0);
            low.1 = filter.process(1, low.1);
        }
        let mut mid = (left, right);
        for filter in &mut self.mid_high_pass {
            mid.0 = filter.process(0, mid.0);
            mid.1 = filter.process(1, mid.1);
        }
        for filter in &mut self.mid_low_pass {
            mid.0 = filter.process(0, mid.0);
            mid.1 = filter.process(1, mid.1);
        }
        let mut high = (left, right);
        for filter in &mut self.high {
            high.0 = filter.process(0, high.0);
            high.1 = filter.process(1, high.1);
        }
        let low_gain = self.bands[0].gain(low.0, low.1);
        let mid_gain = self.bands[1].gain(mid.0, mid.1);
        let high_gain = self.bands[2].gain(high.0, high.1);
        (
            low.0 * low_gain + mid.0 * mid_gain + high.0 * high_gain,
            low.1 * low_gain + mid.1 * mid_gain + high.1 * high_gain,
        )
    }

    fn reset(&mut self) {
        for filter in self
            .low
            .iter_mut()
            .chain(self.mid_high_pass.iter_mut())
            .chain(self.mid_low_pass.iter_mut())
            .chain(self.high.iter_mut())
        {
            filter.reset();
        }
        for band in &mut self.bands {
            band.reset();
        }
    }
}

/// Peak limiter after the compressor: -1 dBFS, ratio 10, 60 ms release.
struct Limiter {
    env: f64,
    attack: f64,
    release: f64,
    threshold: f64,
    ratio: f64,
}

impl Limiter {
    fn new() -> Self {
        Self {
            env: 0.0,
            attack: (-1.0 / (SAMPLE_RATE * 0.001)).exp(),
            release: (-1.0 / (SAMPLE_RATE * 0.060)).exp(),
            threshold: db_to_gain(-1.0),
            ratio: 10.0,
        }
    }

    fn gain(&mut self, left: f64, right: f64) -> f64 {
        let peak = left.abs().max(right.abs());
        if peak > self.env {
            self.env = self.attack * self.env + (1.0 - self.attack) * peak;
        } else {
            self.env = self.release * self.env + (1.0 - self.release) * peak;
        }
        if self.env <= self.threshold {
            return 1.0;
        }
        let level_db = 20.0 * self.env.log10();
        let threshold_db = 20.0 * self.threshold.log10();
        let limited_db = threshold_db + (level_db - threshold_db) / self.ratio;
        db_to_gain((limited_db - level_db) as f32)
    }

    fn reset(&mut self) {
        self.env = 0.0;
    }
}

pub struct AudioFx {
    settings: FxSettings,
    eq: [[Biquad; 10]; 2],
    compressor: Compressor,
    limiter: Limiter,
    input_gain: f64,
}

impl AudioFx {
    pub fn new(settings: FxSettings) -> Self {
        let settings = settings.normalised();
        let mut fx = Self {
            settings: FxSettings::default(),
            eq: [[Biquad::identity(); 10]; 2],
            compressor: Compressor::new(&settings),
            limiter: Limiter::new(),
            input_gain: 0.0,
        };
        fx.update(settings);
        fx
    }

    pub fn settings(&self) -> &FxSettings {
        &self.settings
    }

    pub fn update(&mut self, settings: FxSettings) {
        let settings = settings.normalised();
        if settings == self.settings && self.input_gain > 0.0 {
            return;
        }
        let bands_changed = settings.gains != self.settings.gains;
        let compressor_changed = settings.strength != self.settings.strength
            || settings.unify != self.settings.unify;
        self.settings = settings.clone();
        if bands_changed {
            for (band, frequency) in BANDS.iter().enumerate() {
                let filter = Biquad::peaking(*frequency, settings.gains[band], 1.4);
                for channel in 0..2 {
                    let state = self.eq[channel][band];
                    self.eq[channel][band] = Biquad {
                        z1: state.z1,
                        z2: state.z2,
                        ..filter
                    };
                }
            }
        }
        if compressor_changed {
            let env: [f64; 3] = [
                self.compressor.bands[0].env,
                self.compressor.bands[1].env,
                self.compressor.bands[2].env,
            ];
            self.compressor = Compressor::new(&settings);
            for (band, env) in self.compressor.bands.iter_mut().zip(env) {
                band.env = env;
            }
        }
        let unify_gain = if settings.unify {
            4.0 * settings.strength
        } else {
            0.0
        };
        self.input_gain = db_to_gain(settings.preamp + unify_gain);
        if !settings.enabled {
            // Keep the filter memory clean so re-enabling never replays old
            // samples through a stale biquad state.
            self.reset();
        }
    }

    pub fn process(&mut self, samples: &mut [i16]) {
        if !self.settings.enabled {
            return;
        }
        for frame in samples.chunks_exact_mut(2) {
            let mut left = frame[0] as f64 / 32768.0 * self.input_gain;
            let mut right = frame[1] as f64 / 32768.0 * self.input_gain;
            for band in 0..BANDS.len() {
                left = self.eq[0][band].process(0, left);
                right = self.eq[1][band].process(1, right);
            }
            if self.settings.unify {
                let (next_left, next_right) = self.compressor.process(left, right);
                left = next_left;
                right = next_right;
            }
            let gain = self.limiter.gain(left, right);
            left *= gain;
            right *= gain;
            frame[0] = (left * 32767.0).clamp(-32768.0, 32767.0) as i16;
            frame[1] = (right * 32767.0).clamp(-32768.0, 32767.0) as i16;
        }
    }

    pub fn reset(&mut self) {
        for channel in 0..2 {
            for filter in &mut self.eq[channel] {
                filter.reset();
            }
        }
        self.compressor.reset();
        self.limiter.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[i16]) -> f64 {
        let sum: f64 = samples
            .iter()
            .map(|sample| (*sample as f64 / 32768.0).powi(2))
            .sum();
        (sum / samples.len().max(1) as f64).sqrt()
    }

    fn sine(frequency: f64, frames: usize) -> Vec<i16> {
        (0..frames)
            .flat_map(|index| {
                let sample =
                    (2.0 * std::f64::consts::PI * frequency * index as f64 / SAMPLE_RATE).sin();
                let value = (sample * 0.25 * 32767.0) as i16;
                [value, value]
            })
            .collect()
    }

    #[test]
    fn disabled_is_bit_exact_passthrough() {
        let mut fx = AudioFx::new(FxSettings::default());
        let mut samples = sine(1000.0, 4800);
        let original = samples.clone();
        fx.process(&mut samples);
        assert_eq!(samples, original);
    }

    #[test]
    fn presets_match_the_mobile_curves() {
        let mut settings = FxSettings::default();
        settings.enabled = true;
        settings.set_preset(4); // 低音
        assert_eq!(settings.gains[0], 6.0);
        assert_eq!(settings.gains[4], 0.0);
        assert_eq!(settings.gains[9], 0.0);
        settings.set_preset(2); // 摇滚
        assert_eq!(settings.gains[0], 4.0);
        assert_eq!(settings.gains[4], -2.0);
    }

    #[test]
    fn bass_preset_lifts_low_frequency_rms() {
        let mut settings = FxSettings::default();
        settings.enabled = true;
        settings.set_preset(4);
        let mut fx = AudioFx::new(settings);

        let mut low = sine(62.0, 9600);
        let mut high = sine(8000.0, 9600);
        let before_low = rms(&low);
        let before_high = rms(&high);
        fx.process(&mut low);
        fx.reset();
        fx.process(&mut high);
        assert!(
            rms(&low) / before_low > 1.4,
            "bass boost should lift 62 Hz (before={before_low:.3} after={:.3})",
            rms(&low)
        );
        assert!(
            rms(&high) / before_high < 1.4,
            "bass boost must not lift 8 kHz as much"
        );
    }

    #[test]
    fn unity_compresses_loud_and_quiet_material_together() {
        let mut settings = FxSettings::default();
        settings.enabled = true;
        settings.unify = true;
        settings.strength = 1.0;
        let mut fx = AudioFx::new(settings);

        let mut loud = sine(1000.0, 19200);
        let mut quiet = sine(1000.0, 19200);
        for sample in &mut quiet {
            *sample /= 8;
        }
        fx.process(&mut loud);
        fx.reset();
        fx.process(&mut quiet);
        let loud_gain = rms(&loud) / rms(&sine(1000.0, 19200));
        let quiet_gain = rms(&quiet) / (rms(&sine(1000.0, 19200)) / 8.0);
        assert!(
            loud_gain < quiet_gain,
            "loud material should be compressed more ({loud_gain:.2} vs {quiet_gain:.2})"
        );
    }

    #[test]
    fn summary_matches_the_mobile_text() {
        let mut settings = FxSettings::default();
        assert_eq!(settings.summary(), "关闭");
        settings.enabled = true;
        assert_eq!(settings.summary(), "默认");
        settings.set_preset(1);
        settings.unify = true;
        assert_eq!(settings.summary(), "流行 · 统一");
    }

    #[test]
    fn hand_edited_values_are_clamped() {
        let settings = FxSettings {
            strength: 9.0,
            preamp: -20.0,
            preset: 99,
            gains: [40.0; 10],
            ..Default::default()
        }
        .normalised();
        assert_eq!(settings.strength, 1.0);
        assert_eq!(settings.preamp, -6.0);
        assert_eq!(settings.preset, 6);
        assert!(settings.gains.iter().all(|gain| *gain == 12.0));
    }

    #[test]
    fn response_ipolates_between_bands() {
        let mut settings = FxSettings::default();
        settings.gains[0] = -12.0;
        settings.gains[1] = 12.0;
        let curve = settings.response(&[31.0, 62.0]);
        assert!((curve[0] + 12.0).abs() < 1e-6);
        assert!((curve[1] - 12.0).abs() < 1e-6);
    }
}
