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
            media_playing: false,
        }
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

        let rms = compute_rms(samples);
        let zcr = compute_zcr(samples);
        // Human speech at 16kHz typically sits in ZCR 0.02..0.38; very low or ultra-high ZCR is hum/hiss.
        let speech_like_zcr = (0.015..=0.45).contains(&zcr);
        let dynamic_thresh = if self.media_playing {
            // While system audio is active on the Mac, modestly raise the base gate and track
            // speaker noise floor so actual music stays quiet without clipping relaxed speech
            // when an app merely holds a silent CoreAudio output stream open.
            (self.threshold * 1.55).max(self.noise_floor * 2.9)
        } else {
            self.threshold.max(self.noise_floor * 2.6)
        };
        let is_speech_frame = rms >= dynamic_thresh && speech_like_zcr;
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
        if is_speech_frame {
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
