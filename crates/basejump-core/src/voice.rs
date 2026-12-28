use std::time::{Duration, Instant};

use crate::config::VoiceConfig;

/// 16 kHz mono 16-bit PCM voice activity detector & utterance framer.
/// Uses adaptive background noise-floor tracking + zero-crossing speech-band gating
/// to filter out steady fan hum and brief keyboard/mouse transient clicks.
pub struct UtteranceFramer {
    sample_rate: u32,
    threshold: f32,
    silence_samples: usize,
    short_silence_samples: usize,
    short_speech_cap_samples: usize,
    min_speech_samples: usize,
    max_utterance_samples: usize,
    pre_roll: Vec<i16>,
    pre_roll_cap: usize,
    buffer: Vec<i16>,
    in_speech: bool,
    consecutive_speech_frames: usize,
    trailing_silence_samples: usize,
    noise_floor: f32,
    /// The last 32 ms of audio. Pitch needs more than one 20 ms chunk, and a
    /// zero-padded window reads as noise.
    recent: Vec<i16>,
    /// Recent frame energies, for a minimum-statistics room floor.
    ambient_history: Vec<f32>,
    /// The quiet end of `ambient_history`: what the room sounds like with nobody talking.
    ambient_floor: f32,
    media_playing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VadEvent {
    None,
    SpeechStarted,
    UtteranceReady(Vec<u8>),
}

impl UtteranceFramer {
    pub fn new(sample_rate: u32, cfg: &VoiceConfig) -> Self {
        let sr = sample_rate as usize;
        let full_silence = (sr * cfg.silence_ms as usize) / 1000;
        let short_silence = ((sr * 650) / 1000).min(full_silence);
        Self {
            sample_rate,
            threshold: cfg.vad_threshold.max(0.005),
            silence_samples: full_silence,
            short_silence_samples: short_silence,
            short_speech_cap_samples: (sr * 2400) / 1000, // <2.4s spoken -> crisp 650ms endpoint
            min_speech_samples: (sr * 320) / 1000,        // ignore <320ms clicks/coughs
            max_utterance_samples: sr * 25,               // cap single utterance at 25s
            pre_roll: Vec::new(),
            pre_roll_cap: (sr * 700) / 1000, // keep 700ms lead-in so first word / wake word is never clipped
            buffer: Vec::new(),
            in_speech: false,
            consecutive_speech_frames: 0,
            trailing_silence_samples: 0,
            noise_floor: 0.004,
            recent: Vec::new(),
            ambient_history: Vec::new(),
            ambient_floor: 0.002,
            media_playing: false,
        }
    }

    /// Track the quiet end of the last two seconds. Speech never fills a 2 s
    /// window, so its quietest frames are the room — unlike a running average,
    /// which a long sentence drags upward.
    fn update_ambient_floor(&mut self, rms: f32) {
        self.ambient_history.push(rms);
        if self.ambient_history.len() > 100 {
            self.ambient_history.remove(0);
        }
        let mut sorted = self.ambient_history.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let idx = ((sorted.len() as f32) * 0.2) as usize;
        self.ambient_floor = sorted[idx.min(sorted.len() - 1)].clamp(0.0015, 0.12);
    }

    pub fn set_media_playing(&mut self, playing: bool) {
        self.media_playing = playing;
    }

    /// Returns true only when system audio is active AND the mic actually hears elevated
    /// room/speaker noise (avoids false media-playing hints when an app holds an idle silent stream).
    pub fn is_media_playing(&self) -> bool {
        self.media_playing && self.noise_floor >= 0.008
    }

    pub fn reset(&mut self) {
        self.buffer.clear();
        self.pre_roll.clear();
        self.in_speech = false;
        self.consecutive_speech_frames = 0;
        self.trailing_silence_samples = 0;
    }

    /// Dynamically switches the trailing-silence cutoff (e.g. 600 ms during an active turn for
    /// instant mid-task steering/stop vs 1400 ms when idle for full multi-clause prompts).
    pub fn set_silence_ms(&mut self, silence_ms: u64) {
        let ms = silence_ms.clamp(250, 4000) as usize;
        let samples = (self.sample_rate as usize * ms) / 1000;
        self.silence_samples = samples;
        self.short_silence_samples = ((self.sample_rate as usize * 650) / 1000).min(samples);
    }

    /// Feeds one chunk of 16 kHz mono i16 PCM samples and returns whether speech just started
    /// (for TTS barge-in) or a complete WAV utterance is ready for STT.
    pub fn push_pcm(&mut self, samples: &[i16]) -> (VadEvent, f32) {
        if samples.is_empty() {
            return (VadEvent::None, 0.0);
        }

        self.recent.extend_from_slice(samples);
        if self.recent.len() > 512 {
            let excess = self.recent.len() - 512;
            self.recent.drain(..excess);
        }
        let rms = compute_rms(samples);
        let zcr = compute_zcr(samples);
        let shape = spectral_shape(&self.recent);
        self.update_ambient_floor(rms);

        // Human speech at 16kHz typically sits in ZCR 0.02..0.38; very low or ultra-high ZCR is hum/hiss.
        let speech_like_zcr = (0.015..=0.45).contains(&zcr);
        // Harmonic and formant-shaped, not broadband: this is what separates a
        // voice from a fan or a TV hiss at the same loudness.
        let speech_like_spectrum =
            shape.flatness < 0.62 && shape.band_ratio >= 0.45 && shape.periodicity >= 0.45;
        let speech_like = speech_like_zcr && speech_like_spectrum;

        // Hysteresis: a higher bar to start, a lower one to keep going, both
        // measured against the room rather than against a fixed number.
        let (start_thresh, keep_thresh) = if self.media_playing {
            (
                (self.threshold * 1.55).max(self.ambient_floor * 2.6),
                (self.threshold * 1.25).max(self.ambient_floor * 1.8),
            )
        } else {
            (
                self.threshold.max(self.ambient_floor * 2.2),
                (self.threshold * 0.85).max(self.ambient_floor * 1.35),
            )
        };
        let is_speech_frame = rms >= start_thresh && speech_like;
        // Return gated visual RMS so background music/hum below threshold keeps the K.I.T.T. bar calm.
        let display_rms = if is_speech_frame || self.in_speech {
            rms
        } else {
            0.0
        };

        if !self.in_speech {
            // Update slow adaptive noise floor only on non-speech frames.
            if !is_speech_frame {
                let alpha = if self.media_playing { 0.12 } else { 0.04 };
                self.noise_floor =
                    (self.noise_floor * (1.0 - alpha) + rms * alpha).clamp(0.002, 0.12);
            }

            // Maintain rolling pre-roll buffer.
            self.pre_roll.extend_from_slice(samples);
            if self.pre_roll.len() > self.pre_roll_cap {
                let excess = self.pre_roll.len() - self.pre_roll_cap;
                self.pre_roll.drain(..excess);
            }

            if is_speech_frame {
                self.consecutive_speech_frames += 1;
                // Require 2 consecutive chunks normally, or 3 only when audible speaker noise
                // is actually present above the base threshold.
                let needed = if self.media_playing && self.noise_floor >= self.threshold {
                    3
                } else {
                    2
                };
                if self.consecutive_speech_frames >= needed {
                    self.in_speech = true;
                    self.trailing_silence_samples = 0;
                    self.buffer.clear();
                    self.buffer.extend_from_slice(&self.pre_roll);
                    self.pre_roll.clear();
                    return (VadEvent::SpeechStarted, display_rms);
                }
            } else {
                self.consecutive_speech_frames = 0;
            }
            return (VadEvent::None, display_rms);
        }

        // Currently recording speech utterance
        self.buffer.extend_from_slice(samples);
        // Keep going on the lower bar, so the tail of a word is not mistaken for
        // the end of the sentence.
        if rms >= keep_thresh && speech_like {
            self.trailing_silence_samples = 0;
        } else {
            self.trailing_silence_samples += samples.len();
        }

        // Adaptive endpointing: short commands (<2.4s spoken) end cleanly after 650 ms of silence;
        // longer multi-clause dictation widens automatically to `silence_samples` (1400 ms).
        let active_spoken_samples = self
            .buffer
            .len()
            .saturating_sub(self.trailing_silence_samples);
        let needed_silence = if active_spoken_samples <= self.short_speech_cap_samples {
            self.short_silence_samples
        } else {
            self.silence_samples
        };
        let ended_by_silence = self.trailing_silence_samples >= needed_silence;
        let ended_by_cap = self.buffer.len() >= self.max_utterance_samples;

        if ended_by_silence || ended_by_cap {
            self.in_speech = false;
            self.consecutive_speech_frames = 0;
            self.trailing_silence_samples = 0;

            let spoken_len = self.buffer.len().saturating_sub(needed_silence / 2);
            if spoken_len < self.min_speech_samples {
                self.buffer.clear();
                return (VadEvent::None, display_rms);
            }

            let wav = encode_wav_pcm16(&self.buffer, self.sample_rate);
            self.buffer.clear();
            return (VadEvent::UtteranceReady(wav), display_rms);
        }

        (VadEvent::None, display_rms)
    }
}

/// Manages wake-word activation, rolling hands-free conversation windows, and session expiry.
pub struct ConversationWindow {
    wake_word: Option<String>,
    active_window: Duration,
    session_timeout: Duration,
    window_open_until: Option<Instant>,
    last_turn_at: Option<Instant>,
    last_exchange: Option<String>,
    awaiting_reply: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptDecision {
    /// Wake word matched or window open; run this cleaned prompt.
    Accept { prompt: String, reset_session: bool },
    /// No wake word configured — caller should run optional System-1 chatter gate before accepting.
    NeedsChatterGate { prompt: String, reset_session: bool },
    /// User explicitly asked to reset the rolling session ("new session" / "start over").
    ResetSession,
    /// Ambient speech outside the active window; ignore silently.
    Ignore,
}

impl ConversationWindow {
    pub fn new(cfg: &VoiceConfig) -> Self {
        Self {
            wake_word: cfg
                .wake_word
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_ascii_lowercase()),
            active_window: Duration::from_secs(cfg.active_window_secs.max(5)),
            session_timeout: Duration::from_secs(cfg.session_timeout_secs.max(15)),
            window_open_until: None,
            last_turn_at: None,
            last_exchange: None,
            awaiting_reply: false,
        }
    }

    /// Explicitly opens the listening window (e.g., right after the agent calls `ask(question)`).
    pub fn open_window(&mut self, now: Instant) {
        self.window_open_until = Some(now + self.active_window);
    }

    /// Extends the active conversation window without overwriting `last_exchange` or
    /// `awaiting_reply` (used for bare wake-word / presence checks so nudging the assistant
    /// never wipes out an active compose/triage exchange).
    pub fn touch_window(&mut self, now: Instant) {
        self.window_open_until = Some(now + self.active_window);
        self.last_turn_at = Some(now);
    }

    /// Immediately closes the active listening window (e.g., after user abort).
    pub fn close_window(&mut self) {
        self.window_open_until = None;
    }

    pub fn is_window_open(&self, now: Instant) -> bool {
        self.window_open_until.map(|t| now <= t).unwrap_or(false)
    }

    /// Records the most recent user/assistant turn so the first-pass ambient-chatter gate
    /// knows whether short follow-ups ("yes", "yeah, that's a good idea", "archive those")
    /// continue an active context. Preserves the tail of long replies so trailing questions
    /// are never truncated away.
    pub fn record_exchange(
        &mut self,
        user_prompt: &str,
        assistant_reply: &str,
        asked_question: bool,
        now: Instant,
    ) {
        let u: String = user_prompt.trim().chars().take(160).collect();
        let trimmed_a = assistant_reply.trim();
        let a_chars: Vec<char> = trimmed_a.chars().collect();
        let a = if a_chars.len() <= 480 {
            trimmed_a.to_string()
        } else {
            let head: String = a_chars[..220].iter().collect();
            let tail: String = a_chars[a_chars.len() - 240..].iter().collect();
            format!("{head} ... {tail}")
        };
        self.awaiting_reply = asked_question || reply_contains_trailing_question(trimmed_a);
        self.last_exchange = Some(format!("User: {u} | Assistant: {a}"));
        self.last_turn_at = Some(now);
        self.window_open_until = Some(now + self.active_window);
    }

    pub fn clear_exchange(&mut self) {
        self.last_exchange = None;
        self.last_turn_at = None;
        self.awaiting_reply = false;
    }

    /// Returns the recent conversation summary only if still within the active conversation window.
    pub fn recent_context(&self, now: Instant) -> Option<&str> {
        if self.is_window_open(now) {
            self.last_exchange.as_deref()
        } else {
            None
        }
    }

    /// Returns true if the assistant's most recent turn asked the user a question within the active window.
    pub fn is_awaiting_reply(&self, now: Instant) -> bool {
        self.awaiting_reply && self.is_window_open(now)
    }

    pub fn evaluate_transcript(&mut self, raw: &str, now: Instant) -> TranscriptDecision {
        let cleaned = raw.trim();
        let lower = normalize_speech(cleaned);
        if lower.len() < 2
            || matches!(
                lower.as_str(),
                "uh" | "um" | "uhh" | "umm" | "hmm" | "hm" | "mm" | "mhm" | "ah" | "oh" | "huh"
            )
        {
            return TranscriptDecision::Ignore;
        }

        if matches!(
            lower.as_str(),
            "new session" | "reset session" | "start over" | "clear session"
        ) {
            self.clear_exchange();
            self.window_open_until = Some(now + self.active_window);
            return TranscriptDecision::ResetSession;
        }

        let reset_session = self
            .last_turn_at
            .map(|t| now.duration_since(t) > self.session_timeout)
            .unwrap_or(false);

        if let Some(wake) = &self.wake_word {
            if let Some(stripped) = strip_wake_word(cleaned, wake) {
                self.window_open_until = Some(now + self.active_window);
                self.last_turn_at = Some(now);
                if stripped.is_empty() {
                    return TranscriptDecision::Ignore;
                }
                return TranscriptDecision::Accept {
                    prompt: stripped,
                    reset_session,
                };
            }

            if self.is_window_open(now) {
                self.window_open_until = Some(now + self.active_window);
                self.last_turn_at = Some(now);
                return TranscriptDecision::Accept {
                    prompt: cleaned.to_string(),
                    reset_session,
                };
            }

            return TranscriptDecision::Ignore;
        }

        // No wake word: ALWAYS run the constant first-pass chatter/intent gate (passing
        // `recent_context` so valid follow-ups pass while ambient room chatter is ignored).
        TranscriptDecision::NeedsChatterGate {
            prompt: cleaned.to_string(),
            reset_session,
        }
    }

    pub fn mark_turn_accepted(&mut self, now: Instant) {
        self.window_open_until = Some(now + self.active_window);
        self.last_turn_at = Some(now);
    }
}

fn reply_contains_trailing_question(reply: &str) -> bool {
    let trimmed = reply.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.ends_with('?') {
        return true;
    }
    // Many natural replies ask a question and add a short follow-up sentence ending in '.'
    // (e.g. "Want me to add all nine to your Things inbox? Say the word and I'll add whichever you pick.").
    let chars: Vec<char> = trimmed.chars().collect();
    let tail_start = chars.len().saturating_sub(240);
    let tail: String = chars[tail_start..].iter().collect();
    tail.contains('?')
}

fn normalize_speech(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_wake_word(raw: &str, wake_lower: &str) -> Option<String> {
    let wake_tokens: Vec<&str> = wake_lower.split_whitespace().collect();
    if wake_tokens.is_empty() {
        return None;
    }

    let raw_words: Vec<&str> = raw.split_whitespace().collect();
    if raw_words.len() < wake_tokens.len() {
        return None;
    }

    for (raw_w, wake_w) in raw_words.iter().zip(wake_tokens.iter()) {
        let norm_w: String = raw_w
            .chars()
            .filter(|c| c.is_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect();
        if norm_w != *wake_w {
            return None;
        }
    }

    let rest = raw_words[wake_tokens.len()..]
        .join(" ")
        .trim_start_matches([',', '.', ':', ';', '-', ' '])
        .trim()
        .to_string();
    Some(rest)
}

fn compute_rms(samples: &[i16]) -> f32 {
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = (s as f64) / 32768.0;
            v * v
        })
        .sum();
    (sum_sq / (samples.len() as f64)).sqrt() as f32
}

fn compute_zcr(samples: &[i16]) -> f32 {
    if samples.len() < 2 {
        return 0.0;
    }
    let mut crossings = 0usize;
    for pair in samples.windows(2) {
        if (pair[0] >= 0) != (pair[1] >= 0) {
            crossings += 1;
        }
    }
    (crossings as f32) / ((samples.len() - 1) as f32)
}

/// Spectral shape of one frame: how flat the spectrum is, and how much of its
/// energy sits in the speech band.
///
/// A voice is harmonic — energy piles into a few formants, so the spectrum is
/// peaky and `flatness` is low. A fan, a hiss or a TV hiss between words is
/// broadband and flat, so `flatness` sits near 1. That is the difference RMS
/// and zero-crossings cannot see: both are loud, both cross zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpectralShape {
    /// Geometric over arithmetic mean of the speech-band power spectrum, 0..1.
    pub flatness: f32,
    /// Speech-band (250–3500 Hz) share of the whole spectrum, 0..1.
    pub band_ratio: f32,
    /// How periodic the frame is: the best normalised autocorrelation over
    /// voice pitch lags (80–320 Hz). A voice repeats every few milliseconds, a
    /// fan and a hiss do not.
    pub periodicity: f32,
}

/// Radix-2 FFT size: 16 ms at 16 kHz, 62.5 Hz per bin.
const FFT_SIZE: usize = 256;
const SPEECH_BAND_LOW_HZ: f32 = 250.0;
const SPEECH_BAND_HIGH_HZ: f32 = 3500.0;
const FRAME_RATE_HZ: f32 = 16_000.0;

/// In-place iterative radix-2 FFT; returns the power spectrum of the first half.
fn power_spectrum(input: &[f32]) -> Vec<f32> {
    let n = input.len();
    let mut re = vec![0.0f32; n];
    let mut im = vec![0.0f32; n];
    for (i, v) in input.iter().enumerate() {
        // Hann window: keeps the frame edges from smearing into every bin.
        let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos();
        re[i] = v * w;
    }

    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut len = 2usize;
    while len <= n {
        let ang = -2.0 * std::f32::consts::PI / len as f32;
        let (wr, wi) = (ang.cos(), ang.sin());
        let mut i = 0usize;
        while i < n {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in 0..len / 2 {
                let (ur, ui) = (re[i + k], im[i + k]);
                let (sr, si) = (re[i + k + len / 2], im[i + k + len / 2]);
                let vr = sr * cr - si * ci;
                let vi = sr * ci + si * cr;
                re[i + k] = ur + vr;
                im[i + k] = ui + vi;
                re[i + k + len / 2] = ur - vr;
                im[i + k + len / 2] = ui - vi;
                let next_cr = cr * wr - ci * wi;
                ci = cr * wi + ci * wr;
                cr = next_cr;
            }
            i += len;
        }
        len <<= 1;
    }

    (0..n / 2).map(|k| re[k] * re[k] + im[k] * im[k]).collect()
}

fn spectral_shape(samples: &[i16]) -> SpectralShape {
    if samples.len() < 2 {
        return SpectralShape {
            flatness: 1.0,
            band_ratio: 0.0,
            periodicity: 0.0,
        };
    }

    // The most recent FFT_SIZE samples: the frame being judged, not the whole window.
    let mut frame = [0.0f32; FFT_SIZE];
    let take = samples.len().min(FFT_SIZE);
    for (i, s) in samples[samples.len() - take..].iter().enumerate() {
        frame[i] = *s as f32 / 32768.0;
    }

    let power = power_spectrum(&frame);
    let bin_hz = FRAME_RATE_HZ / FFT_SIZE as f32;
    let low = ((SPEECH_BAND_LOW_HZ / bin_hz) as usize).max(1);
    let high = ((SPEECH_BAND_HIGH_HZ / bin_hz) as usize).min(power.len() - 1);

    let eps = 1e-12f32;
    let band: Vec<f32> = power[low..high].iter().map(|p| p + eps).collect();
    let band_sum: f32 = band.iter().sum();
    let band_mean = band_sum / band.len() as f32;
    let log_mean = band.iter().map(|p| p.ln()).sum::<f32>() / band.len() as f32;
    let flatness = if band_mean > 0.0 {
        (log_mean.exp() / band_mean).clamp(0.0, 1.0)
    } else {
        1.0
    };

    let total: f32 = power[1..].iter().sum::<f32>() + eps;

    // Pitch needs a longer look than one FFT frame: 32 ms holds a few periods
    // of a low voice.
    let mut pitch_frame = vec![0.0f32; 512];
    let pitch_take = samples.len().min(512);
    for (i, s) in samples[samples.len() - pitch_take..].iter().enumerate() {
        pitch_frame[i] = *s as f32 / 32768.0;
    }

    SpectralShape {
        flatness,
        band_ratio: (band_sum / total).clamp(0.0, 1.0),
        periodicity: periodicity(&pitch_frame),
    }
}

/// Best normalised autocorrelation over voice-pitch lags: 50–200 samples is
/// 80–320 Hz at 16 kHz. Voiced speech repeats, so one lag lines up almost
/// perfectly; noise only matches itself at lag 0.
fn periodicity(frame: &[f32]) -> f32 {
    let mut best = 0.0f32;
    for lag in 50..=200usize {
        if lag * 2 >= frame.len() {
            break;
        }
        let n = frame.len() - lag;
        let (mut acc, mut e1, mut e2) = (0.0f32, 0.0f32, 0.0f32);
        for i in 0..n {
            let a = frame[i];
            let b = frame[i + lag];
            acc += a * b;
            e1 += a * a;
            e2 += b * b;
        }
        let denom = (e1 * e2).sqrt();
        if denom > 1e-9 {
            let norm = acc / denom;
            if norm > best {
                best = norm;
            }
        }
    }
    best.clamp(0.0, 1.0)
}

/// Encodes mono 16-bit PCM samples as a standard RIFF WAVE file in memory.
pub fn encode_wav_pcm16(samples: &[i16], sample_rate: u32) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let file_size = 36 + data_bytes;
    let byte_rate = sample_rate * 2;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(a: &[i16], b: &[i16]) -> Vec<i16> {
        a.iter()
            .zip(b.iter())
            .map(|(x, y)| (*x as i32 + *y as i32).clamp(-32767, 32767) as i16)
            .collect()
    }

    #[test]
    fn spectral_shape_tells_a_voice_from_room_noise() {
        let mut seed = 1234u32;
        let speech = speech_chunk(1600, 0.30, 0.0);
        let white = noise_chunk(1600, 0.20, &mut seed);
        let fan = fan_chunk(1600, 0.08, &mut seed);

        let s = spectral_shape(&speech);
        let w = spectral_shape(&white);
        let f = spectral_shape(&fan);

        // A voice repeats every few milliseconds; a hiss and a fan do not.
        assert!(s.periodicity > 0.8, "voice periodicity {}", s.periodicity);
        assert!(
            w.periodicity < 0.3,
            "white noise periodicity {}",
            w.periodicity
        );
        assert!(f.periodicity < 0.45, "fan periodicity {}", f.periodicity);
        // And a voice keeps its energy in the speech band.
        assert!(s.band_ratio > 0.8, "voice band ratio {}", s.band_ratio);
        assert!(
            w.band_ratio < 0.5,
            "white noise band ratio {}",
            w.band_ratio
        );
    }

    #[test]
    fn steady_fan_and_hiss_never_start_an_utterance() {
        let cfg = VoiceConfig {
            vad_threshold: 0.018,
            silence_ms: 400,
            ..Default::default()
        };
        let mut framer = UtteranceFramer::new(16_000, &cfg);
        let mut seed = 7u32;

        // A loud fan and a louder hiss, 3 s each: neither is a voice.
        for _ in 0..150 {
            let fan = fan_chunk(320, 0.08, &mut seed);
            assert_eq!(
                framer.push_pcm(&fan).0,
                VadEvent::None,
                "fan started an utterance"
            );
        }
        for _ in 0..150 {
            let hiss = noise_chunk(320, 0.25, &mut seed);
            assert_eq!(
                framer.push_pcm(&hiss).0,
                VadEvent::None,
                "hiss started an utterance"
            );
        }
    }

    #[test]
    fn speech_over_fan_noise_starts_and_ends_cleanly() {
        let cfg = VoiceConfig {
            vad_threshold: 0.018,
            silence_ms: 400,
            ..Default::default()
        };
        let mut framer = UtteranceFramer::new(16_000, &cfg);
        let mut seed = 11u32;

        // A second of fan on its own first, so the room floor is known.
        for _ in 0..50 {
            let fan = fan_chunk(320, 0.02, &mut seed);
            assert_eq!(framer.push_pcm(&fan).0, VadEvent::None);
        }

        // A second of speech over the same fan, about 14 dB above it.
        let mut started = false;
        for i in 0..50 {
            let sp = speech_chunk(320, 0.30, i as f32 * 320.0);
            let fan = fan_chunk(320, 0.02, &mut seed);
            if framer.push_pcm(&mix(&sp, &fan)).0 == VadEvent::SpeechStarted {
                started = true;
            }
        }
        assert!(started, "speech over fan noise was not detected");

        // The fan keeps running after the user stops. The utterance still has to
        // end — a continuous background noise is not a reason to keep recording.
        let mut ended = false;
        for _ in 0..40 {
            let fan = fan_chunk(320, 0.02, &mut seed);
            if let VadEvent::UtteranceReady(_) = framer.push_pcm(&fan).0 {
                ended = true;
                break;
            }
        }
        assert!(ended, "utterance did not end while the fan kept running");
    }

    #[test]
    fn speech_ends_while_a_tv_keeps_talking_in_the_background() {
        let cfg = VoiceConfig {
            vad_threshold: 0.018,
            silence_ms: 400,
            ..Default::default()
        };
        let mut framer = UtteranceFramer::new(16_000, &cfg);
        let mut seed = 99u32;

        // The user speaks.
        let mut started = false;
        for i in 0..40 {
            let sp = speech_chunk(320, 0.30, i as f32 * 320.0);
            if framer.push_pcm(&sp).0 == VadEvent::SpeechStarted {
                started = true;
            }
        }
        assert!(started);

        // Then stops, while a hissy television keeps going: broadband noise at
        // speech loudness is not the user, so the silence still counts.
        let mut ended = false;
        for _ in 0..40 {
            let tv = noise_chunk(320, 0.22, &mut seed);
            if let VadEvent::UtteranceReady(_) = framer.push_pcm(&tv).0 {
                ended = true;
                break;
            }
        }
        assert!(ended, "background hiss kept the utterance open");
    }

    fn speech_chunk(len: usize, amp: f32, phase0: f32) -> Vec<i16> {
        let sr = 16_000.0f32;
        (0..len)
            .map(|i| {
                let t = (phase0 + i as f32) / sr;
                let mut s = 0.0f32;
                for k in 1..=25 {
                    let f = 120.0 * k as f32;
                    if f > 3500.0 {
                        break;
                    }
                    let w = (-((f - 500.0) / 300.0).powi(2)).exp()
                        + 0.6 * (-((f - 1500.0) / 400.0).powi(2)).exp();
                    s += (2.0 * std::f32::consts::PI * f * t).sin() * w / (k as f32).powf(0.5);
                }
                let env = 0.55 + 0.45 * (2.0 * std::f32::consts::PI * 4.0 * t).sin();
                ((s * env * amp * 0.35).clamp(-1.0, 1.0) * 32767.0) as i16
            })
            .collect()
    }

    fn noise_chunk(len: usize, amp: f32, seed: &mut u32) -> Vec<i16> {
        (0..len)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                let v = (*seed as f32 / u32::MAX as f32) * 2.0 - 1.0;
                (v * amp * 32767.0) as i16
            })
            .collect()
    }

    fn fan_chunk(len: usize, amp: f32, seed: &mut u32) -> Vec<i16> {
        // low-passed noise: a fan or a rumble
        let mut y = 0.0f32;
        (0..len)
            .map(|_| {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                let v = (*seed as f32 / u32::MAX as f32) * 2.0 - 1.0;
                y = y * 0.93 + v * 0.07;
                (y * 6.0 * amp * 32767.0).clamp(-32767.0, 32767.0) as i16
            })
            .collect()
    }

    fn sine_chunk(freq_hz: f32, sample_rate: u32, len: usize, amp: f32) -> Vec<i16> {
        (0..len)
            .map(|i| {
                let t = (i as f32) / (sample_rate as f32);
                ((2.0 * std::f32::consts::PI * freq_hz * t).sin() * amp * 32767.0) as i16
            })
            .collect()
    }

    #[test]
    fn frames_speech_utterance_and_ignores_single_click() {
        let cfg = VoiceConfig {
            vad_threshold: 0.02,
            silence_ms: 200,
            ..Default::default()
        };
        let mut framer = UtteranceFramer::new(16_000, &cfg);
        let silence = vec![0i16; 1600]; // 100ms
        let speech = sine_chunk(440.0, 16_000, 1600, 0.25); // 100ms @ 440Hz

        // Single 100ms burst followed by silence -> ignored (below consecutive-frames / min_speech)
        let (ev, _) = framer.push_pcm(&speech);
        assert_eq!(ev, VadEvent::None);
        let (ev, _) = framer.push_pcm(&silence);
        assert_eq!(ev, VadEvent::None);

        // Sustained 500ms speech followed by 300ms silence -> SpeechStarted then UtteranceReady
        let mut saw_start = false;
        let mut wav_bytes = None;
        for _ in 0..5 {
            let (ev, _) = framer.push_pcm(&speech);
            if ev == VadEvent::SpeechStarted {
                saw_start = true;
            }
        }
        assert!(saw_start);
        for _ in 0..4 {
            let (ev, _) = framer.push_pcm(&silence);
            if let VadEvent::UtteranceReady(w) = ev {
                wav_bytes = Some(w);
            }
        }
        let wav = wav_bytes.expect("expected completed WAV utterance");
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
    }

    #[test]
    fn wake_word_opens_rolling_window_and_filters_ambient_chatter() {
        let cfg = VoiceConfig {
            wake_word: Some("hey basejump".into()),
            active_window_secs: 30,
            session_timeout_secs: 120,
            ..Default::default()
        };
        let mut win = ConversationWindow::new(&cfg);
        let t0 = Instant::now();

        // Talking to the cat before wake word -> ignored
        assert_eq!(
            win.evaluate_transcript("hey kitty want some treats", t0),
            TranscriptDecision::Ignore
        );

        // Wake word opens window and strips prefix
        assert_eq!(
            win.evaluate_transcript(
                "Hey, Basejump, go to Proton Mail",
                t0 + Duration::from_secs(2)
            ),
            TranscriptDecision::Accept {
                prompt: "go to Proton Mail".into(),
                reset_session: false
            }
        );

        // Follow-up within 30s needs no wake word
        assert_eq!(
            win.evaluate_transcript("archive those", t0 + Duration::from_secs(10)),
            TranscriptDecision::Accept {
                prompt: "archive those".into(),
                reset_session: false
            }
        );

        // After 35s window closes again -> chatter ignored
        assert_eq!(
            win.evaluate_transcript("good kitty", t0 + Duration::from_secs(50)),
            TranscriptDecision::Ignore
        );
    }

    #[test]
    fn media_playing_respects_ambient_noise_and_keeps_long_pre_roll() {
        let cfg = VoiceConfig {
            vad_threshold: 0.014,
            silence_ms: 400,
            ..Default::default()
        };
        let mut framer = UtteranceFramer::new(16_000, &cfg);
        framer.set_media_playing(true);

        // Silent idle audio stream: noise floor stays low -> is_media_playing stays false
        let quiet = vec![0i16; 1280]; // 80ms
        for _ in 0..8 {
            framer.push_pcm(&quiet);
        }
        assert!(!framer.is_media_playing());

        // Soft 400ms lead-in (below trigger) followed by louder speech -> full lead-in retained in WAV
        let soft_lead = sine_chunk(300.0, 16_000, 1280, 0.015);
        for _ in 0..5 {
            let (ev, _) = framer.push_pcm(&soft_lead);
            assert_eq!(ev, VadEvent::None);
        }
        let speech = sine_chunk(440.0, 16_000, 1280, 0.12);
        let mut started = false;
        for _ in 0..4 {
            let (ev, _) = framer.push_pcm(&speech);
            if ev == VadEvent::SpeechStarted {
                started = true;
            }
        }
        assert!(started);
        let mut wav_bytes = None;
        for _ in 0..10 {
            let (ev, _) = framer.push_pcm(&quiet);
            if let VadEvent::UtteranceReady(w) = ev {
                wav_bytes = Some(w);
            }
        }
        let wav = wav_bytes.expect("expected utterance");
        // WAV data payload should include the 400ms soft lead-in + speech + trailing silence (> 1.0s = 32000 bytes)
        assert!(
            wav.len() > 32_000,
            "wav too short ({} bytes), lead-in may have been clipped",
            wav.len()
        );

        // Audible speaker music (~0.014 amp => ~0.010 RMS) lifts noise floor -> is_media_playing becomes true
        let music = sine_chunk(350.0, 16_000, 1280, 0.016);
        for _ in 0..25 {
            framer.push_pcm(&music);
        }
        assert!(framer.is_media_playing());
    }

    #[test]
    fn trailing_question_sets_awaiting_reply_and_touch_window_preserves_it() {
        let cfg = VoiceConfig {
            active_window_secs: 60,
            ..Default::default()
        };
        let mut win = ConversationWindow::new(&cfg);
        let t0 = Instant::now();
        win.record_exchange(
            "Tell me which to add to Things",
            "Want me to add all nine to your Things inbox, or just the top few? Say the word and I'll add whichever you pick.",
            false,
            t0,
        );
        assert!(
            win.is_awaiting_reply(t0 + Duration::from_secs(10)),
            "question followed by short closing sentence must still set awaiting_reply"
        );
        let ctx_before = win
            .recent_context(t0 + Duration::from_secs(10))
            .unwrap()
            .to_string();
        win.touch_window(t0 + Duration::from_secs(30));
        assert!(win.is_awaiting_reply(t0 + Duration::from_secs(40)));
        assert_eq!(
            win.recent_context(t0 + Duration::from_secs(40)),
            Some(ctx_before.as_str())
        );
    }
}
