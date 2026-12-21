use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tracing::{debug, info, warn};

use crate::agent::TurnOutcome;
use crate::config::Config;
use crate::llm::{SttClient, SystemOneGateClient, TtsClient};
use crate::platform::Platform;
use crate::reflex::{
    ReflexConfig, SystemOneRoute, execute_fast_reflex, is_bare_name_call,
    match_deterministic_reflex_with_config, mentions_assistant_name, normalize_short_phrase,
    strip_leading_address, validate_fast_reflex_with_config,
};
use crate::voice::{ConversationWindow, TranscriptDecision, UtteranceFramer, VadEvent};

/// Shared runtime state synchronized between `Agent` and `VoiceSession` (single source of truth
/// for assistant name, mid-task steering queue, coach mode, and recent-action ring buffer).
#[derive(Clone)]
pub struct SharedAgentState {
    pub assistant_name: Arc<Mutex<String>>,
    pub steer_queue: Arc<Mutex<Vec<String>>>,
    pub coach_mode: Arc<AtomicBool>,
    pub recent_actions: Arc<Mutex<Vec<String>>>,
}

impl SharedAgentState {
    pub fn new(assistant_name: &str) -> Self {
        let clean = assistant_name.trim();
        let initial = if clean.is_empty() {
            "Basejump".to_string()
        } else {
            clean.to_string()
        };
        Self {
            assistant_name: Arc::new(Mutex::new(initial)),
            steer_queue: Arc::new(Mutex::new(Vec::new())),
            coach_mode: Arc::new(AtomicBool::new(false)),
            recent_actions: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn assistant_name(&self) -> String {
        self.assistant_name
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "Basejump".to_string())
    }

    pub fn set_assistant_name(&self, name: &str) {
        let clean = name.trim();
        if clean.is_empty() {
            return;
        }
        if let Ok(mut slot) = self.assistant_name.lock() {
            *slot = clean.to_string();
        }
    }

    pub fn push_steering(&self, text: impl Into<String>) {
        let s = text.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Ok(mut q) = self.steer_queue.lock() {
            q.push(trimmed.to_string());
        }
    }

    pub fn drain_steering(&self) -> Vec<String> {
        self.steer_queue
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    pub fn has_steering(&self) -> bool {
        self.steer_queue
            .lock()
            .map(|q| !q.is_empty())
            .unwrap_or(false)
    }

    pub fn coach_mode(&self) -> bool {
        self.coach_mode.load(Ordering::SeqCst)
    }

    pub fn set_coach_mode(&self, enabled: bool) {
        self.coach_mode.store(enabled, Ordering::SeqCst);
    }

    pub fn record_recent_action(&self, summary: &str) {
        if let Ok(mut list) = self.recent_actions.lock() {
            list.push(summary.to_string());
            if list.len() > 15 {
                let excess = list.len() - 15;
                list.drain(..excess);
            }
        }
    }

    pub fn recent_actions(&self) -> Vec<String> {
        self.recent_actions
            .lock()
            .map(|v| v.clone())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceOutput {
    None,
    SpeechStarted,
    Ignored {
        transcript: String,
    },
    Reset {
        transcript: String,
    },
    Abort {
        transcript: String,
    },
    ConfirmDecision {
        allow: bool,
        transcript: String,
    },
    Steer {
        prompt: String,
    },
    FastDone {
        text: String,
        transcript: String,
    },
    Standby {
        sleeping: bool,
        text: String,
        transcript: String,
    },
    Prompt {
        prompt: String,
        transcript: String,
        reset_session: bool,
        skip_vision: bool,
    },
    Error {
        text: String,
    },
}

struct VoiceWindowState {
    window: ConversationWindow,
    ambient_history: Vec<(Instant, String)>,
    last_ignored: Option<(Instant, String)>,
    consecutive_stt_errors: u32,
}

pub type PlayWavCallback = Arc<dyn Fn(&[u8]) + Send + Sync>;
pub type StopPlaybackCallback = Arc<dyn Fn() + Send + Sync>;

/// Deep voice pipeline owning VAD framing, STT transcription, System-1 reflex & chatter gating,
/// 30s ambient history, mid-task stop/steering/confirmation, and TTS synthesis.
///
/// Lock discipline: `framer` and `state` mutexes are NEVER held across `.await` or network I/O,
/// so `set_media_playing`, `reset_vad`, `set_turn_active`, and `open_window` never stall.
pub struct VoiceSession {
    platform: Arc<dyn Platform>,
    shared: SharedAgentState,
    stt: Option<SttClient>,
    gate: Option<Arc<SystemOneGateClient>>,
    tts: Option<Arc<TtsClient>>,
    on_play_wav: PlayWavCallback,
    on_stop_playback: StopPlaybackCallback,
    framer: Mutex<UtteranceFramer>,
    state: Mutex<VoiceWindowState>,
    stt_replacements: BTreeMap<String, String>,
    ignore_chatter_phrases: Vec<String>,
    reflex_cfg: ReflexConfig,
    idle_silence_ms: u64,
    mid_task_silence_ms: u64,
    turn_active: AtomicBool,
    confirm_active: Arc<AtomicBool>,
    require_wake_word: AtomicBool,
    standby: AtomicBool,
    tts_enabled: AtomicBool,
    tts_voice: Mutex<String>,
    has_stt: bool,
    has_tts: bool,
    use_aec: bool,
}

impl VoiceSession {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: &Config,
        platform: Arc<dyn Platform>,
        shared: SharedAgentState,
        http: Arc<reqwest::Client>,
        gate: Option<Arc<SystemOneGateClient>>,
        tts: Option<Arc<TtsClient>>,
        on_play_wav: PlayWavCallback,
        on_stop_playback: StopPlaybackCallback,
    ) -> Self {
        let stt = cfg
            .stt
            .clone()
            .map(|ep| SttClient::with_http(ep, http.clone()));
        let has_stt = stt.is_some();
        let has_tts = tts.is_some();
        let tts_default_enabled = cfg.tts.as_ref().and_then(|t| t.enabled).unwrap_or(false);
        let tts_voice = tts
            .as_ref()
            .map(|t| t.default_voice())
            .unwrap_or_else(|| "af_heart".to_string());
        let use_aec = has_tts && cfg.voice.aec_when_tts;

        Self {
            platform,
            shared,
            stt,
            gate,
            tts,
            on_play_wav,
            on_stop_playback,
            framer: Mutex::new(UtteranceFramer::new(16_000, &cfg.voice)),
            state: Mutex::new(VoiceWindowState {
                window: ConversationWindow::new(&cfg.voice),
                ambient_history: Vec::new(),
                last_ignored: None,
                consecutive_stt_errors: 0,
            }),
            stt_replacements: cfg.voice.stt_replacements.clone(),
            ignore_chatter_phrases: cfg
                .voice
                .ignore_chatter_phrases
                .iter()
                .map(|p| normalize_short_phrase(p))
                .filter(|p| !p.is_empty())
                .collect(),
            reflex_cfg: ReflexConfig {
                browser: cfg.browser.clone(),
                window_manager: cfg.window_manager.clone(),
                tools: cfg.tools.clone(),
            },
            idle_silence_ms: cfg.voice.silence_ms,
            mid_task_silence_ms: cfg.voice.mid_task_silence_ms,
            turn_active: AtomicBool::new(false),
            confirm_active: Arc::new(AtomicBool::new(false)),
            require_wake_word: AtomicBool::new(false),
            standby: AtomicBool::new(false),
            tts_enabled: AtomicBool::new(has_tts && tts_default_enabled),
            tts_voice: Mutex::new(tts_voice),
            has_stt,
            has_tts,
            use_aec,
        }
    }

    pub fn has_stt(&self) -> bool {
        self.has_stt
    }

    pub fn has_tts(&self) -> bool {
        self.has_tts
    }

    pub fn should_use_aec(&self) -> bool {
        self.use_aec
    }

    pub fn with_confirm_active(mut self, flag: Arc<AtomicBool>) -> Self {
        self.confirm_active = flag;
        self
    }

    pub fn confirm_active_handle(&self) -> Arc<AtomicBool> {
        self.confirm_active.clone()
    }

    pub fn set_turn_active(&self, active: bool) {
        self.turn_active.store(active, Ordering::SeqCst);
        let target_ms = if active {
            self.mid_task_silence_ms
        } else {
            self.idle_silence_ms
        };
        if let Ok(mut framer) = self.framer.lock() {
            framer.set_silence_ms(target_ms);
        }
    }

    pub fn set_confirm_active(&self, active: bool) {
        self.confirm_active.store(active, Ordering::SeqCst);
    }

    pub fn set_media_playing(&self, playing: bool) {
        if let Ok(mut framer) = self.framer.lock() {
            framer.set_media_playing(playing);
        }
    }

    pub fn set_require_wake_word(&self, enabled: bool) {
        self.require_wake_word.store(enabled, Ordering::SeqCst);
    }

    pub fn get_require_wake_word(&self) -> bool {
        self.require_wake_word.load(Ordering::SeqCst)
    }

    pub fn set_standby(&self, enabled: bool) {
        self.standby.store(enabled, Ordering::SeqCst);
        if enabled && let Ok(mut st) = self.state.lock() {
            st.window.clear_exchange();
            st.window.close_window();
            st.last_ignored = None;
        }
    }

    pub fn is_standby(&self) -> bool {
        self.standby.load(Ordering::SeqCst)
    }

    pub fn set_tts_enabled(&self, enabled: bool) {
        self.tts_enabled
            .store(enabled && self.has_tts, Ordering::SeqCst);
        if !enabled {
            (self.on_stop_playback)();
        }
    }

    pub fn get_tts_enabled(&self) -> bool {
        self.tts_enabled.load(Ordering::SeqCst)
    }

    pub fn set_tts_voice(&self, voice: &str) {
        let v = voice.trim();
        if v.is_empty() {
            return;
        }
        if let Ok(mut slot) = self.tts_voice.lock() {
            *slot = v.to_string();
        }
    }

    pub fn get_tts_voice(&self) -> String {
        self.tts_voice
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| "af_heart".to_string())
    }

    pub fn speak_async(&self, rt: &tokio::runtime::Handle, text: &str) {
        if !self.tts_enabled.load(Ordering::SeqCst) {
            return;
        }
        let Some(tts_client) = self.tts.clone() else {
            return;
        };
        let spoken = sanitize_for_speech(text);
        if spoken.is_empty() {
            return;
        }
        let voice = self.tts_voice.lock().ok().map(|v| v.clone());
        let play = self.on_play_wav.clone();
        rt.spawn(async move {
            match tts_client
                .synthesize_wav_with_voice(&spoken, voice.as_deref())
                .await
            {
                Ok(wav) => play(&wav),
                Err(e) => warn!(error = %e, "TTS synthesis failed"),
            }
        });
    }

    pub fn open_window(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.window.open_window(Instant::now());
        }
    }

    pub fn reset_vad(&self) {
        if let Ok(mut framer) = self.framer.lock() {
            framer.reset();
        }
    }

    pub fn clear_exchange(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.window.clear_exchange();
        }
    }

    /// Updates conversation window & `awaiting_reply` after a planner turn completes.
    /// `TurnOutcome::Aborted` ALWAYS clears `awaiting_reply` and closes the listening window so
    /// post-abort room chatter is never misrouted as a follow-up.
    pub fn record_turn_outcome(&self, prompt: &str, outcome: &TurnOutcome) {
        let now = Instant::now();
        if let Ok(mut st) = self.state.lock() {
            match outcome {
                TurnOutcome::Done(text) => {
                    st.window.record_exchange(prompt, text, false, now);
                }
                TurnOutcome::Ask(text) => {
                    st.window.record_exchange(prompt, text, true, now);
                }
                TurnOutcome::MaxStepsReached(n) => {
                    st.window.record_exchange(
                        prompt,
                        &format!("Paused after {n} steps. Want me to finish or archive what I have so far?"),
                        true,
                        now,
                    );
                }
                TurnOutcome::Aborted => {
                    st.window.clear_exchange();
                    st.window.close_window();
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_awaiting_reply_now(&self) -> bool {
        self.state
            .lock()
            .map(|st| st.window.is_awaiting_reply(Instant::now()))
            .unwrap_or(false)
    }

    #[cfg(test)]
    pub(crate) fn is_window_open_now(&self) -> bool {
        self.state
            .lock()
            .map(|st| st.window.is_window_open(Instant::now()))
            .unwrap_or(false)
    }

    /// 3-strike transient STT error filter: silently drops 1st and 2nd consecutive network blips
    /// (resetting to 0 on any success) and emits `VoiceOutput::Error` only on 3+ consecutive failures.
    pub(crate) fn record_stt_outcome(
        &self,
        res: Result<String, String>,
    ) -> Result<String, VoiceOutput> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match res {
            Ok(transcript) => {
                st.consecutive_stt_errors = 0;
                Ok(transcript)
            }
            Err(err_msg) => {
                st.consecutive_stt_errors = st.consecutive_stt_errors.saturating_add(1);
                let count = st.consecutive_stt_errors;
                if count < 3 {
                    warn!(
                        consecutive = count,
                        error = %err_msg,
                        "transient STT failure suppressed"
                    );
                    Err(VoiceOutput::None)
                } else {
                    warn!(
                        consecutive = count,
                        error = %err_msg,
                        "persistent STT failure; surfacing error"
                    );
                    Err(VoiceOutput::Error { text: err_msg })
                }
            }
        }
    }

    /// Feeds 16 kHz mono PCM samples through VAD, STT, pre-Lightning reflexes, and System-1 gate.
    /// Releases `framer` and `state` locks before all network I/O.
    pub async fn push_pcm(
        &self,
        samples: &[i16],
        active_app: Option<&str>,
        out_rms: &mut f32,
    ) -> VoiceOutput {
        if samples.is_empty() {
            *out_rms = 0.0;
            return VoiceOutput::None;
        }

        // Lock framer ONLY for microsecond PCM ingestion — drop lock before any async I/O.
        let (ev, rms, media_playing) = {
            let mut framer = self.framer.lock().unwrap_or_else(|e| e.into_inner());
            let (ev, rms) = framer.push_pcm(samples);
            (ev, rms, framer.is_media_playing())
        };
        *out_rms = rms;

        match ev {
            VadEvent::None => VoiceOutput::None,
            VadEvent::SpeechStarted => {
                (self.on_stop_playback)();
                VoiceOutput::SpeechStarted
            }
            VadEvent::UtteranceReady(wav) => {
                let Some(stt) = &self.stt else {
                    return VoiceOutput::None;
                };
                let stt_res = stt.transcribe_wav(wav).await.map_err(|e| e.to_string());
                let raw_transcript = match self.record_stt_outcome(stt_res) {
                    Ok(t) => t,
                    Err(out) => return out,
                };
                self.process_transcript(&raw_transcript, active_app, media_playing)
                    .await
            }
        }
    }

    pub(crate) async fn process_transcript(
        &self,
        raw_transcript: &str,
        active_app: Option<&str>,
        media_playing: bool,
    ) -> VoiceOutput {
        let transcript = apply_stt_replacements(raw_transcript, &self.stt_replacements);
        if transcript != raw_transcript {
            debug!(raw = %raw_transcript, fixed = %transcript, "applied STT vocabulary fixup");
        }
        debug!(transcript = %transcript, "STT utterance transcribed");

        let norm = normalize_short_phrase(&transcript);
        if norm.len() < 2 {
            return VoiceOutput::None;
        }

        // 1. If a Confirm card is open, accept voice "yes"/"no".
        if self.confirm_active.load(Ordering::SeqCst) {
            if let Some(allow) = classify_confirm_voice(&norm) {
                info!(transcript = %transcript, allow, "voice confirm decision");
                return VoiceOutput::ConfirmDecision { allow, transcript };
            }
            return VoiceOutput::None;
        }

        // 2. If a turn is currently running, support instant voice stop & live mid-task steering.
        if self.turn_active.load(Ordering::SeqCst) {
            if is_voice_stop_phrase(&norm) {
                info!(transcript = %transcript, "voice stop triggered mid-task");
                return VoiceOutput::Abort { transcript };
            }

            let current_name = self.shared.assistant_name();
            let allowed = if mentions_assistant_name(&norm, &current_name)
                || (!media_playing && is_mid_task_correction(&norm))
            {
                true
            } else if let Some(gate) = &self.gate {
                let ok = gate
                    .is_addressed_to_assistant(
                        &transcript,
                        &current_name,
                        active_app,
                        Some("Currently executing an active desktop task for the user — short corrections, refinements, or constraints about the task ARE addressed to the assistant."),
                        false,
                    )
                    .await;
                debug!(transcript = %transcript, allowed = ok, "mid-task steering gate");
                ok
            } else {
                !media_playing
            };

            if allowed {
                info!(steering = %transcript, "queued mid-task voice steering");
                self.shared.push_steering(transcript.clone());
                return VoiceOutput::Steer { prompt: transcript };
            }
            return VoiceOutput::None;
        }

        // 3. Idle / listening: evaluate Standby (Sleep) mode, idle dismiss, and clipped fragments.
        let now = Instant::now();
        let current_name = self.shared.assistant_name();
        let heard_name = mentions_assistant_name(&norm, &current_name);
        let core = strip_leading_address(&norm, &current_name);

        if self.standby.load(Ordering::SeqCst) {
            if is_voice_wake_phrase(&core)
                || (heard_name && is_bare_name_call(&norm, &current_name))
            {
                self.standby.store(false, Ordering::SeqCst);
                if let Ok(mut st) = self.state.lock() {
                    st.window.open_window(now);
                }
                let reply = "I'm back.".to_string();
                info!(transcript = %transcript, "exited voice standby mode");
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    self.speak_async(&handle, &reply);
                }
                return VoiceOutput::Standby {
                    sleeping: false,
                    text: reply,
                    transcript,
                };
            }
            // One-breath wake + command: "Hey Basejump, open Chrome" wakes up and runs immediately!
            if heard_name && !is_voice_sleep_phrase(&core) {
                self.standby.store(false, Ordering::SeqCst);
                info!(transcript = %transcript, "direct wake-word command exited voice standby");
            } else {
                debug!(transcript = %transcript, "ignored (voice standby / sleep mode)");
                return VoiceOutput::Ignored { transcript };
            }
        } else {
            let (win_open, awaiting_now) = self
                .state
                .lock()
                .map(|st| {
                    (
                        st.window.is_window_open(now),
                        st.window.is_awaiting_reply(now),
                    )
                })
                .unwrap_or((false, false));

            if is_voice_sleep_phrase(&core)
                && (heard_name
                    || win_open
                    || awaiting_now
                    || is_explicit_assistant_sleep_phrase(&core))
            {
                self.set_standby(true);
                let spoken = "Standing by.".to_string();
                let caption =
                    format!("Standing by — say '{current_name}, wake up' when you need me.");
                info!(transcript = %transcript, "entered voice standby mode");
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    self.speak_async(&handle, &spoken);
                }
                return VoiceOutput::Standby {
                    sleeping: true,
                    text: caption,
                    transcript,
                };
            }

            // Idle "Stop." / "Never mind" / "That's all": close the active conversation window
            // silently instead of sending "Stop." to the planner and re-extending the window!
            if is_idle_dismiss_phrase(&core) {
                if let Ok(mut st) = self.state.lock() {
                    st.window.clear_exchange();
                    st.window.close_window();
                }
                info!(transcript = %transcript, "idle dismiss closed active conversation window");
                return VoiceOutput::Ignored { transcript };
            }

            // Clipped trailing fragments from STT ("This is all my...", "I was...") should not
            // trigger planner turns when the assistant wasn't explicitly called by name.
            if !heard_name
                && raw_transcript.trim().ends_with("...")
                && norm.split_whitespace().count() <= 6
            {
                debug!(transcript = %transcript, "ignored clipped trailing-ellipsis fragment");
                return VoiceOutput::Ignored { transcript };
            }
        }

        let wake_required = self.require_wake_word.load(Ordering::SeqCst);

        enum WindowSnap {
            Immediate(VoiceOutput),
            Gate {
                prompt: String,
                reset_session: bool,
                recent_ctx: Option<String>,
                ambient_recent: Vec<String>,
                window_open: bool,
                awaiting: bool,
                skip_chatter_gate: bool,
            },
        }

        let snap = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match st.window.evaluate_transcript(&transcript, now) {
                TranscriptDecision::Ignore => WindowSnap::Immediate(VoiceOutput::Ignored {
                    transcript: transcript.clone(),
                }),
                TranscriptDecision::ResetSession => WindowSnap::Immediate(VoiceOutput::Reset {
                    transcript: transcript.clone(),
                }),
                TranscriptDecision::Accept {
                    prompt,
                    reset_session,
                } => {
                    let awaiting = st.window.is_awaiting_reply(now);
                    WindowSnap::Gate {
                        prompt,
                        reset_session,
                        recent_ctx: None,
                        ambient_recent: Vec::new(),
                        window_open: true,
                        awaiting,
                        skip_chatter_gate: true,
                    }
                }
                TranscriptDecision::NeedsChatterGate {
                    prompt,
                    reset_session,
                } => {
                    st.ambient_history
                        .retain(|(t, _)| now.saturating_duration_since(*t).as_secs() <= 30);
                    let ambient_recent: Vec<String> = st
                        .ambient_history
                        .iter()
                        .rev()
                        .take(4)
                        .rev()
                        .map(|(_, s)| s.clone())
                        .collect();
                    st.ambient_history.push((now, prompt.clone()));
                    if st.ambient_history.len() > 8 {
                        let excess = st.ambient_history.len() - 8;
                        st.ambient_history.drain(..excess);
                    }

                    let window_open = st.window.is_window_open(now);
                    if wake_required && !window_open && !heard_name {
                        debug!(
                            transcript = %prompt,
                            assistant = %current_name,
                            "ignored (require_wake_word enabled, window closed)"
                        );
                        WindowSnap::Immediate(VoiceOutput::Ignored {
                            transcript: transcript.clone(),
                        })
                    } else {
                        if heard_name {
                            st.window.open_window(now);
                        }
                        let recent_ctx = st.window.recent_context(now).map(str::to_string);
                        let awaiting = st.window.is_awaiting_reply(now);
                        WindowSnap::Gate {
                            prompt,
                            reset_session,
                            recent_ctx,
                            ambient_recent,
                            window_open,
                            awaiting,
                            skip_chatter_gate: false,
                        }
                    }
                }
            }
        };

        let WindowSnap::Gate {
            prompt,
            reset_session,
            recent_ctx,
            ambient_recent,
            window_open,
            awaiting,
            skip_chatter_gate,
        } = snap
        else {
            if let WindowSnap::Immediate(out) = snap {
                return out;
            }
            unreachable!();
        };

        let prompt_norm = normalize_short_phrase(&prompt);
        let explicitly_addressed = heard_name || skip_chatter_gate;
        let bare_name_call = heard_name && is_bare_name_call(&norm, &current_name);
        let allow_pre_lightning = (heard_name || window_open || awaiting) && !media_playing;

        // Pre-Lightning deterministic fast-path: ONLY runs when addressed/window-open/awaiting and
        // no media is playing (bare assistant-name calls like "Hey Basejump" always pass; explicitly
        // addressed Spotify playback reflexes like "Hey Basejump, pause Spotify" also pass while
        // media is playing so you can pause/skip music without a planner round-trip).
        // When unaddressed (!heard_name && !window_open && !awaiting), the System-1
        // chatter gate ALWAYS runs first so ambient speech/TV never triggers desktop actions.
        let mut route = if bare_name_call {
            debug!(transcript = %prompt, "pre-gate bare-name presence reflex");
            SystemOneRoute::PresenceCheck
        } else if (allow_pre_lightning || heard_name)
            && let Some(fast) = match_deterministic_reflex_with_config(
                &prompt_norm,
                &prompt,
                &current_name,
                explicitly_addressed,
                &self.reflex_cfg,
            )
            && (allow_pre_lightning || matches!(fast, SystemOneRoute::SpotifyControl(_)))
        {
            debug!(transcript = %prompt, route = ?fast, "pre-gate deterministic reflex");
            fast
        } else if skip_chatter_gate {
            SystemOneRoute::EscalatePlannerVision
        } else if let Some(gate) = &self.gate {
            let mut r = gate
                .route_utterance(
                    &prompt,
                    &current_name,
                    heard_name,
                    active_app,
                    recent_ctx.as_deref(),
                    &ambient_recent,
                    window_open,
                    awaiting,
                    media_playing,
                )
                .await;
            debug!(
                transcript = %prompt,
                assistant = %current_name,
                heard_name,
                window_open,
                awaiting_reply = awaiting,
                media_playing,
                ambient_count = ambient_recent.len(),
                route = ?r,
                "System-1 router decision"
            );
            // Once the gate confirms the utterance IS addressed (not Ignore),
            // allow deterministic reflexes to fast-path it if applicable.
            if matches!(
                r,
                SystemOneRoute::EscalatePlannerText | SystemOneRoute::EscalatePlannerVision
            ) && let Some(fast) = match_deterministic_reflex_with_config(
                &prompt_norm,
                &prompt,
                &current_name,
                heard_name,
                &self.reflex_cfg,
            ) && (!media_playing
                || (heard_name && matches!(fast, SystemOneRoute::SpotifyControl(_))))
            {
                debug!(transcript = %prompt, route = ?fast, "post-gate deterministic reflex");
                r = fast;
            }
            r
        } else {
            SystemOneRoute::EscalatePlannerVision
        };

        // Soft wake-word boost, unmistakable command fast-pass, and active-conversation
        // desktop/dictation rescue so active sessions never stall on missed UI/email commands.
        if route == SystemOneRoute::Ignore
            && (heard_name
                || is_unmistakable_command(&prompt_norm)
                || ((window_open || awaiting)
                    && is_active_conversation_command(
                        &prompt_norm,
                        awaiting,
                        &self.ignore_chatter_phrases,
                    )))
        {
            debug!(
                transcript = %prompt,
                heard_name,
                window_open,
                awaiting_reply = awaiting,
                "soft wake-word / active-conversation command fast-pass overrode Ignore"
            );
            route = SystemOneRoute::EscalatePlannerVision;
        }

        let guarded = validate_fast_reflex_with_config(
            route.clone(),
            &prompt_norm,
            &prompt,
            &current_name,
            explicitly_addressed,
            active_app,
            &self.reflex_cfg,
        );
        if guarded != route {
            debug!(
                transcript = %prompt,
                from = ?route,
                to = ?guarded,
                "reflex guardrail overrode System-1 route"
            );
            route = guarded;
        }

        // Execute sub-150ms System-1 reflexes directly whenever Coach Mode is OFF.
        let coach_on = self.shared.coach_mode();
        if !coach_on
            && let Some((reply, action_summary)) = execute_fast_reflex(
                self.platform.as_ref(),
                &route,
                &prompt,
                &current_name,
                &self.reflex_cfg,
            )
            .await
        {
            info!(route = ?route, action = %action_summary, "executed System-1 fast reflex");
            let done_now = Instant::now();
            if let Ok(mut st) = self.state.lock() {
                if route == SystemOneRoute::PresenceCheck {
                    // Bare wake-word / presence check extends the listening window WITHOUT
                    // clobbering `last_exchange` or `awaiting_reply` from an active task.
                    st.window.touch_window(done_now);
                } else {
                    st.window.mark_turn_accepted(done_now);
                    st.window.record_exchange(&prompt, &reply, false, done_now);
                }
            }
            self.shared.record_recent_action(&action_summary);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                self.speak_async(&handle, &reply);
            }
            return VoiceOutput::FastDone {
                text: reply,
                transcript,
            };
        }

        match route {
            SystemOneRoute::Ignore => {
                if prompt.split_whitespace().count() >= 4
                    && let Ok(mut st) = self.state.lock()
                {
                    st.last_ignored = Some((Instant::now(), prompt));
                }
                VoiceOutput::Ignored { transcript }
            }
            SystemOneRoute::EscalatePlannerText | SystemOneRoute::EscalatePlannerVision => {
                let skip_vision = route == SystemOneRoute::EscalatePlannerText;
                let now_accept = Instant::now();
                let mut final_prompt = prompt;
                if let Ok(mut st) = self.state.lock() {
                    st.window.mark_turn_accepted(now_accept);
                    if is_missed_speech_reference(&prompt_norm)
                        && let Some((ts, ignored_text)) = st.last_ignored.take()
                    {
                        let age_secs = now_accept.saturating_duration_since(ts).as_secs();
                        if age_secs <= 45 {
                            final_prompt = format!(
                                "{final_prompt}\n\n[Note: {age_secs}s ago the mic heard (and the chatter filter skipped): \"{ignored_text}\"]"
                            );
                        }
                    }
                }
                VoiceOutput::Prompt {
                    prompt: final_prompt,
                    transcript,
                    reset_session,
                    skip_vision,
                }
            }
            _ => {
                if let Ok(mut st) = self.state.lock() {
                    st.window.mark_turn_accepted(Instant::now());
                }
                VoiceOutput::Prompt {
                    prompt,
                    transcript,
                    reset_session,
                    skip_vision: false,
                }
            }
        }
    }
}

pub fn is_voice_stop_phrase(norm: &str) -> bool {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }

    let stop_substrings = [
        "stop clicking",
        "stop doing that",
        "stop what you",
        "pause what you",
        "cancel that",
        "abort that",
        "no stop",
        "wait stop",
        "please stop",
        "hey stop",
        "hey pause",
        "stop it",
        "stop now",
        "never mind",
        "nevermind",
    ];
    if stop_substrings.iter().any(|s| norm.contains(s)) {
        return true;
    }

    let negated_stop =
        norm.contains("don t stop") || norm.contains("dont stop") || norm.contains("do not stop");
    if words.len() <= 8
        && !negated_stop
        && words
            .iter()
            .any(|w| matches!(*w, "stop" | "abort" | "freeze" | "halt" | "pause"))
    {
        return true;
    }

    // Only treat "cancel" as an abort when it is a bare/meta cancel ("cancel", "please cancel",
    // "cancel it", "cancel this", "cancel now"), NEVER when targeting a domain task like
    // "cancel the weekly review in things".
    if words.len() <= 4
        && words.contains(&"cancel")
        && words.iter().all(|w| {
            matches!(
                *w,
                "cancel"
                    | "it"
                    | "that"
                    | "this"
                    | "now"
                    | "please"
                    | "hey"
                    | "no"
                    | "wait"
                    | "everything"
                    | "action"
                    | "task"
                    | "turn"
                    | "the"
            )
        })
    {
        return true;
    }

    if words.len() <= 6
        && words.iter().all(|w| {
            matches!(
                *w,
                "no" | "nope" | "wait" | "hold" | "on" | "hey" | "please" | "whoa" | "woah"
            )
        })
        && (words.iter().filter(|&&w| w == "no" || w == "nope").count() >= 2
            || norm == "hold on"
            || norm == "wait no"
            || norm == "no wait")
    {
        return true;
    }

    false
}

pub fn is_unmistakable_command(norm: &str) -> bool {
    let prefixes = [
        "deselect",
        "no deselect",
        "unselect",
        "uncheck",
        "go back to rex",
        "go back to chrome",
        "go back to proton",
        "go back to gmail",
        "go back to inbox",
        "go back to the inbox",
        "go back to things",
        "go back to slack",
        "switch to ",
        "switch back to ",
        "open up ",
        "open chrome",
        "open rex",
        "open things",
        "open slack",
        "open mail",
        "open proton",
        "open gmail",
        "open signal",
        "open spotify",
        "open imessage",
        "pause spotify",
        "resume spotify",
        "close this tab",
        "close that tab",
        "close the tab",
        "start a new message",
        "start a new email",
        "why aren t you listening",
        "why arent you listening",
        "are you listening",
        "are you there",
        "are you still there",
        "hey are you there",
        "hey are you still there",
        "you there",
        "you still there",
        "hey basejump",
        "basejump ",
        "undo that",
        "undo the ",
    ];
    prefixes
        .iter()
        .any(|p| norm == p.trim() || norm.starts_with(p))
}

/// Rescues unambiguous desktop/email imperatives and email/message dictations when an active
/// conversation (`window_open || awaiting_reply`) is already underway, while strictly rejecting
/// user-configured room/pet chatter phrases (`[voice].ignore_chatter_phrases`).
pub fn is_active_conversation_command(
    norm: &str,
    awaiting_reply: bool,
    ignore_chatter_phrases: &[String],
) -> bool {
    if norm.len() < 4 {
        return false;
    }
    // Never override Ignore for configured room/pet chatter phrases.
    if ignore_chatter_phrases
        .iter()
        .any(|c| !c.is_empty() && norm.contains(c.as_str()))
    {
        return false;
    }

    let active_prefixes = [
        "click ",
        "load ",
        "archive ",
        "delete ",
        "trash ",
        "compose ",
        "draft ",
        "new message",
        "new email",
        "write an email",
        "write a quick email",
        "send an email",
        "send a message",
        "reply to ",
        "scroll ",
        "select ",
        "read this",
        "read that",
        "fix it",
        "fix them",
        "why don t you load ",
        "why dont you load ",
        "why don t you click ",
        "why dont you click ",
        "why don t you archive ",
        "why dont you archive ",
        "can you click ",
        "can you load ",
        "can you archive ",
        "can you fix ",
        "can you draft ",
        "can you write ",
        "can you send ",
        "can you read ",
        "can you open ",
        "can you check ",
    ];
    if active_prefixes
        .iter()
        .any(|p| norm == p.trim() || norm.starts_with(p))
    {
        return true;
    }

    if awaiting_reply {
        let dictation_cues = [
            "write a quick email",
            "write an email",
            "send an email",
            "draft an email",
            "email to ",
            "message to ",
            "text to ",
            "add all ",
            "add the top ",
            "add those ",
            "just the top ",
        ];
        if dictation_cues.iter().any(|c| norm.contains(c)) {
            return true;
        }
    }

    false
}

/// Detects meta-recovery questions where the user asks whether the assistant heard an immediately
/// preceding utterance that the chatter filter skipped (e.g. "Basejump, did you hear what I just said?").
pub fn is_missed_speech_reference(norm: &str) -> bool {
    let cues = [
        "did you hear what i just said",
        "did you hear what i said",
        "did you hear that",
        "did you catch that",
        "did you get that",
        "what did i just say",
        "i was talking to you",
        "use what i just said",
        "do what i just said",
    ];
    cues.iter().any(|c| norm.contains(c))
}

/// Phrases that put voice into Standby (Sleep) mode — ignoring all room noise/speech until woken.
pub fn is_voice_sleep_phrase(core: &str) -> bool {
    matches!(
        core,
        "go to sleep"
            | "sleep"
            | "sleep mode"
            | "standby"
            | "stand by"
            | "standby mode"
            | "go on standby"
            | "go into standby"
            | "pause listening"
            | "stop listening"
            | "mute yourself"
            | "mute mic"
            | "be quiet"
            | "quiet mode"
            | "take a break"
            | "hold on i m talking to someone"
            | "hold on im talking to someone"
            | "i m talking to someone"
            | "im talking to someone"
    )
}

/// Unambiguous assistant-directed sleep commands safe to honor even when cold/idle without
/// saying the assistant's name (excludes "go to sleep" / "be quiet" which might be said to kids/pets).
fn is_explicit_assistant_sleep_phrase(core: &str) -> bool {
    matches!(
        core,
        "sleep mode"
            | "standby"
            | "stand by"
            | "standby mode"
            | "go on standby"
            | "go into standby"
            | "pause listening"
            | "stop listening"
            | "mute yourself"
            | "mute mic"
            | "quiet mode"
    )
}

/// Phrases that exit Standby (Sleep) mode.
pub fn is_voice_wake_phrase(core: &str) -> bool {
    matches!(
        core,
        "wake up"
            | "wake"
            | "resume listening"
            | "start listening"
            | "unpause listening"
            | "unmute yourself"
            | "unmute"
            | "come back"
            | "i m back"
            | "im back"
    )
}

/// Short idle dismissals ("Stop.", "Never mind", "That's all") that should quietly close the
/// active conversation window rather than launching a new planner turn.
pub fn is_idle_dismiss_phrase(core: &str) -> bool {
    matches!(
        core,
        "stop"
            | "never mind"
            | "nevermind"
            | "that s all"
            | "thats all"
            | "that s it"
            | "thats it"
            | "i m good"
            | "im good"
            | "all set"
            | "all good"
            | "forget it"
            | "cancel that"
    )
}

pub fn is_mid_task_correction(norm: &str) -> bool {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.len() < 2 {
        return false;
    }
    let prefixes = [
        "no ",
        "not ",
        "actually ",
        "only ",
        "use ",
        "try ",
        "skip ",
        "don t ",
        "dont ",
        "instead ",
        "that s not ",
        "thats not ",
        "wrong ",
        "do the ",
        "click ",
        "select ",
        "deselect ",
        "remove ",
    ];
    prefixes.iter().any(|p| norm.starts_with(p))
}

pub fn classify_confirm_voice(norm: &str) -> Option<bool> {
    if matches!(
        norm,
        "yes"
            | "yeah"
            | "yep"
            | "yup"
            | "allow"
            | "approve"
            | "confirm"
            | "do it"
            | "go ahead"
            | "ok"
            | "okay"
            | "sure"
            | "proceed"
    ) {
        return Some(true);
    }
    if matches!(
        norm,
        "no" | "nope" | "nah" | "cancel" | "deny" | "stop" | "abort" | "dont" | "don t"
    ) {
        return Some(false);
    }
    None
}

/// Applies case-insensitive word-boundary STT vocabulary replacements (longest key first).
pub fn apply_stt_replacements(text: &str, replacements: &BTreeMap<String, String>) -> String {
    if replacements.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let mut pairs: Vec<(&str, &str)> = replacements
        .iter()
        .filter(|(k, _)| !k.trim().is_empty())
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    pairs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));

    let mut current = text.to_string();
    for (needle, repl) in pairs {
        current = replace_word_boundary_ci(&current, needle, repl);
    }
    current
}

fn replace_word_boundary_ci(input: &str, needle: &str, repl: &str) -> String {
    let lower_in = input.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    if lower_needle.is_empty() || lower_in.len() != input.len() {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let nlen = lower_needle.len();
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    while let Some(rel) = lower_in[pos..].find(&lower_needle) {
        let start = pos + rel;
        let end = start + nlen;
        let left_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            out.push_str(&input[pos..start]);
            out.push_str(repl);
            pos = end;
        } else {
            out.push_str(&input[pos..end]);
            pos = end;
        }
    }
    out.push_str(&input[pos..]);
    out
}

fn is_list_or_heading_line(trimmed: &str) -> bool {
    if trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("• ")
        || trimmed.starts_with('#')
    {
        return true;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    i > 0 && i < bytes.len() && matches!(bytes[i], b'.' | b')') && bytes.get(i + 1) == Some(&b' ')
}

fn strip_inline_markdown(s: &str) -> String {
    s.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .replace("✅", "")
        .replace("🚩", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_sentence(s: &str) -> &str {
    for (idx, ch) in s.char_indices() {
        if matches!(ch, '.' | '!' | '?') {
            let next = s[idx + ch.len_utf8()..].chars().next();
            if next.is_none() || next.is_some_and(char::is_whitespace) {
                return s[..idx + ch.len_utf8()].trim();
            }
        }
    }
    s.trim()
}

fn ensure_terminal_punctuation(s: &str) -> String {
    let t = s
        .trim()
        .trim_end_matches([':', ';', ',', '—', '–', '-'])
        .trim();
    if t.is_empty() {
        return String::new();
    }
    if t.ends_with(['.', '!', '?']) {
        t.to_string()
    } else {
        format!("{t}.")
    }
}

fn starts_with_word(lower: &str, prefix: &str) -> bool {
    lower == prefix
        || lower
            .strip_prefix(prefix)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_alphanumeric()))
}

pub fn sanitize_for_speech(raw: &str) -> String {
    let mut prose_lines: Vec<String> = Vec::new();
    let mut has_list = false;
    let mut non_empty_lines = 0usize;

    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        non_empty_lines += 1;
        if is_list_or_heading_line(t) {
            has_list = true;
            continue;
        }
        let plain = strip_inline_markdown(t);
        if !plain.is_empty() {
            prose_lines.push(plain);
        }
    }

    if prose_lines.is_empty() {
        return if has_list {
            "Done.".to_string()
        } else {
            String::new()
        };
    }

    let first_line = &prose_lines[0];
    let first_sent = first_sentence(first_line);
    let total_chars: usize = raw.trim().chars().count();
    let is_long_or_structured = has_list || non_empty_lines > 1 || total_chars > 95;
    let lower_first = first_sent.to_ascii_lowercase();

    if is_long_or_structured {
        if starts_with_word(&lower_first, "done")
            || starts_with_word(&lower_first, "all done")
            || (lower_first.starts_with("all ") && lower_first.contains(" done"))
            || starts_with_word(&lower_first, "finished")
            || starts_with_word(&lower_first, "completed")
        {
            return "Done.".to_string();
        }

        let action_openers = [
            "archived", "moved", "restored", "deleted", "closed", "opened", "sent", "switched",
            "updated", "created", "selected", "cleared", "got it", "paused",
        ];
        if action_openers
            .iter()
            .any(|p| starts_with_word(&lower_first, p))
        {
            let lead = first_sent
                .split(" — ")
                .next()
                .and_then(|s| s.split(" - ").next())
                .and_then(|s| s.split(':').next())
                .unwrap_or(first_sent);
            let clean = ensure_terminal_punctuation(lead);
            if clean.chars().count() <= 85 {
                return clean;
            }
            return "Done.".to_string();
        }
    }

    if has_list || non_empty_lines > 1 {
        let lead = ensure_terminal_punctuation(first_sent);
        if lead.chars().count() <= 140 {
            return lead;
        }
        let mut cut: String = lead.chars().take(137).collect();
        if let Some(pos) = cut.rfind(' ')
            && pos > 60
        {
            cut.truncate(pos);
        }
        return ensure_terminal_punctuation(&cut);
    }

    let joined = prose_lines.join(" ");
    let trimmed = joined.trim();
    if trimmed.chars().count() <= 160 {
        return trimmed.to_string();
    }
    let first = ensure_terminal_punctuation(first_sent);
    if first.chars().count() <= 160 {
        return first;
    }
    let mut cut: String = first.chars().take(157).collect();
    if let Some(pos) = cut.rfind(' ')
        && pos > 60
    {
        cut.truncate(pos);
    }
    ensure_terminal_punctuation(&cut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::build_shared_tailscale_client;
    use crate::platform::FakePlatform;

    fn test_voice_session() -> VoiceSession {
        let cfg = Config::parse_toml(
            r#"
assistant_name = "Orion"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
"#,
        )
        .unwrap();
        let platform = Arc::new(FakePlatform::new(vec![]));
        let shared = SharedAgentState::new(&cfg.assistant_name);
        let http = build_shared_tailscale_client().unwrap();
        VoiceSession::new(
            &cfg,
            platform,
            shared,
            http,
            None,
            None,
            Arc::new(|_| {}),
            Arc::new(|| {}),
        )
    }

    #[test]
    fn aborted_turn_clears_awaiting_reply_and_closes_window() {
        let session = test_voice_session();
        session.record_turn_outcome("Archive those", &TurnOutcome::Ask("Archive all 4?".into()));
        assert!(session.is_awaiting_reply_now());
        assert!(session.is_window_open_now());

        session.record_turn_outcome("Stop", &TurnOutcome::Aborted);
        assert!(
            !session.is_awaiting_reply_now(),
            "Aborted must clear awaiting_reply"
        );
        assert!(
            !session.is_window_open_now(),
            "Aborted must close conversation window"
        );
    }

    #[test]
    fn transient_stt_errors_are_silent_until_third_consecutive_failure() {
        let session = test_voice_session();
        // 1st and 2nd transient errors -> silently dropped (VoiceOutput::None)
        assert_eq!(
            session.record_stt_outcome(Err("error sending request for url".into())),
            Err(VoiceOutput::None)
        );
        assert_eq!(
            session.record_stt_outcome(Err("connection reset".into())),
            Err(VoiceOutput::None)
        );
        // 3rd consecutive failure -> surfaces VoiceOutput::Error
        assert_eq!(
            session.record_stt_outcome(Err("still unreachable".into())),
            Err(VoiceOutput::Error {
                text: "still unreachable".into()
            })
        );
        // Success resets the counter back to 0
        assert_eq!(
            session.record_stt_outcome(Ok("Open Chrome".into())),
            Ok("Open Chrome".into())
        );
        assert_eq!(
            session.record_stt_outcome(Err("single blip".into())),
            Err(VoiceOutput::None)
        );
    }

    #[test]
    fn voice_stop_catches_panic_and_no_stop_phrases() {
        for phrase in [
            "No, stop. No. No.",
            "Stop.",
            "no no no",
            "wait, no!",
            "Hey stop clicking",
            "Please stop doing that",
            "Cancel that",
            "Abort",
            "Hold on!",
        ] {
            let norm = normalize_short_phrase(phrase);
            assert!(is_voice_stop_phrase(&norm), "expected stop: {phrase:?}");
        }
        for keep_going in [
            "don't stop yet",
            "only select the first three emails",
            "open the second result instead",
            "cancel the weekly review in things",
            "cancel my dentist appointment",
        ] {
            let norm = normalize_short_phrase(keep_going);
            assert!(
                !is_voice_stop_phrase(&norm),
                "should not abort: {keep_going:?}"
            );
        }
    }

    #[test]
    fn fast_pass_and_mid_task_corrections() {
        for cmd in [
            "No, deselect.",
            "Deselect.",
            "Go back to Rex.",
            "Go back to Chrome.",
            "Go back to Proton.",
            "Go back to Gmail.",
            "Go back to inbox.",
            "Close this tab.",
            "Why aren't you listening to me?",
            "Switch to Chrome",
            "Undo that",
        ] {
            assert!(
                is_unmistakable_command(&normalize_short_phrase(cmd)),
                "expected unmistakable command: {cmd:?}"
            );
        }
        for chatter in [
            "Sit down.",
            "You both?",
            "start.",
            "Yeah.",
            "Close the door.",
            "Go back to bed.",
            "Go back to sleep.",
        ] {
            assert!(
                !is_unmistakable_command(&normalize_short_phrase(chatter)),
                "must NOT override ignore on family speech: {chatter:?}"
            );
        }
        assert!(is_mid_task_correction(&normalize_short_phrase(
            "No, just the second result."
        )));
        assert!(is_mid_task_correction(&normalize_short_phrase(
            "That's not what I asked for at all."
        )));
        assert!(!is_mid_task_correction(&normalize_short_phrase(
            "Buddy, drop it."
        )));
        assert!(!is_mid_task_correction(&normalize_short_phrase(
            "Just a minute."
        )));
        assert!(!is_mid_task_correction(&normalize_short_phrase(
            "Wait for me."
        )));
    }

    #[test]
    fn speech_sanitizer_clips_verbose_work_summaries_to_concise_voice() {
        let archive_summary = "Done — archived 4 emails from your inbox, nothing deleted:\n\n- **USPS** — Informed Delivery\n- **Weekly Digest** — Newsletter\n- **CloudHost** — Invoice receipt";
        assert_eq!(sanitize_for_speech(archive_summary), "Done.");

        let long_done = "Done — brought your personal Chrome window to the front and opened Proton Mail. You're already signed in with 34 unread in the inbox (latest: USPS Informed Delivery from 2:36 PM).";
        assert_eq!(sanitize_for_speech(long_done), "Done.");

        let archived_one = "Archived the USPS Informed Delivery email — inbox dropped to 33 and the \"moved to Archive\" toast confirms it.";
        assert_eq!(
            sanitize_for_speech(archived_one),
            "Archived the USPS Informed Delivery email."
        );

        let things_list = "Here's what's on your Today list — 4 tasks:\n\n- **Prepare slide deck** — Q3 Launch\n- **Book dentist appointment** — Personal";
        assert_eq!(
            sanitize_for_speech(things_list),
            "Here's what's on your Today list — 4 tasks."
        );

        assert_eq!(
            sanitize_for_speech("It's Saturday, December 19, 2026."),
            "It's Saturday, December 19, 2026."
        );
        assert_eq!(
            sanitize_for_speech("You've got 4 tasks on Today and 14 in your Inbox."),
            "You've got 4 tasks on Today and 14 in your Inbox."
        );
    }

    #[tokio::test]
    async fn voice_session_executes_pre_gate_wm_and_datetime_reflexes() {
        let cfg = Config::parse_toml(
            r#"
assistant_name = "Orion"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
[window_manager]
enabled = true
"#,
        )
        .unwrap();
        let platform = Arc::new(FakePlatform::new(vec![]));
        let shared = SharedAgentState::new(&cfg.assistant_name);
        let http = build_shared_tailscale_client().unwrap();
        let session = VoiceSession::new(
            &cfg,
            platform.clone(),
            shared.clone(),
            http,
            None,
            None,
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );

        let out = session
            .process_transcript("Hey Orion, go to space 2.", None, false)
            .await;
        assert_eq!(
            out,
            VoiceOutput::FastDone {
                text: "Space 2.".into(),
                transcript: "Hey Orion, go to space 2.".into(),
            }
        );
        assert_eq!(
            platform.recorded_actions(),
            vec![crate::platform::PlatformAction::PressKey {
                combo: "opt+2".into()
            }]
        );

        let out_dt = session
            .process_transcript("What time is it?", None, false)
            .await;
        assert!(matches!(
            out_dt,
            VoiceOutput::FastDone { ref text, .. } if text.starts_with("It's ")
        ));
    }

    #[test]
    fn stt_replacements_respect_word_boundaries() {
        let mut map = BTreeMap::new();
        map.insert("Alix".into(), "Alex".into());
        map.insert("hyper land".into(), "Hyprland".into());
        map.insert("rec sessions".into(), "Rex sessions".into());
        map.insert("supper base".into(), "Supabase".into());

        assert_eq!(
            apply_stt_replacements("Add Alix to my hyper land rec sessions, supper base!", &map),
            "Add Alex to my Hyprland Rex sessions, Supabase!"
        );
        assert_eq!(apply_stt_replacements("Check alixia", &map), "Check alixia");
    }

    #[tokio::test]
    async fn pre_gate_safety_blocks_unaddressed_and_media_playing_reflexes() {
        let cfg = Config::parse_toml(
            r#"
assistant_name = "Orion"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
[window_manager]
enabled = true
"#,
        )
        .unwrap();
        let platform = Arc::new(FakePlatform::new(vec![]));
        let shared = SharedAgentState::new(&cfg.assistant_name);
        let http = build_shared_tailscale_client().unwrap();
        let session = VoiceSession::new(
            &cfg,
            platform.clone(),
            shared,
            http,
            None,
            None,
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );

        // Unaddressed (window closed, !heard_name, !awaiting): MUST NOT fire pre-gate reflex!
        let out_unaddr = session
            .process_transcript("Close tab", Some("Google Chrome"), false)
            .await;
        assert!(
            !matches!(out_unaddr, VoiceOutput::FastDone { .. }),
            "unaddressed Close tab must not execute pre-gate reflex: {out_unaddr:?}"
        );
        assert!(platform.recorded_actions().is_empty());

        // Even with window open, media_playing == true MUST block pre-gate reflexes...
        session.open_window();
        let out_media = session
            .process_transcript("Space 2", Some("Google Chrome"), true)
            .await;
        assert!(
            !matches!(out_media, VoiceOutput::FastDone { .. }),
            "media_playing must block pre-gate reflex: {out_media:?}"
        );
        assert!(platform.recorded_actions().is_empty());

        // ...EXCEPT bare assistant-name calls like "Hey Orion" which always pass!
        let out_bare = session.process_transcript("Hey Orion", None, true).await;
        assert!(
            matches!(out_bare, VoiceOutput::FastDone { ref text, .. } if text.contains("Orion")),
            "bare assistant-name call must always pass: {out_bare:?}"
        );

        // Mid-task ambient "No, ..." when media_playing == true must not steer.
        session.set_turn_active(true);
        let out_mid_media = session
            .process_transcript("No, I told him yesterday.", Some("Google Chrome"), true)
            .await;
        assert_eq!(out_mid_media, VoiceOutput::None);
    }

    #[tokio::test]
    async fn wake_word_accept_path_still_executes_fast_reflexes() {
        let cfg = Config::parse_toml(
            r#"
assistant_name = "Orion"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
[voice]
wake_word = "hey orion"
[window_manager]
enabled = true
"#,
        )
        .unwrap();
        let platform = Arc::new(FakePlatform::new(vec![]));
        let shared = SharedAgentState::new(&cfg.assistant_name);
        let http = build_shared_tailscale_client().unwrap();
        let session = VoiceSession::new(
            &cfg,
            platform.clone(),
            shared,
            http,
            None,
            None,
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );

        let out = session
            .process_transcript("Hey Orion, go to space 3.", None, false)
            .await;
        assert_eq!(
            out,
            VoiceOutput::FastDone {
                text: "Space 3.".into(),
                transcript: "Hey Orion, go to space 3.".into(),
            }
        );
        assert_eq!(
            platform.recorded_actions(),
            vec![crate::platform::PlatformAction::PressKey {
                combo: "opt+3".into()
            }]
        );
    }

    #[tokio::test]
    async fn presence_check_preserves_awaiting_reply_and_active_rescue_protects_chatter() {
        let cfg = Config::parse_toml(
            r#"
assistant_name = "Orion"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
[voice]
ignore_chatter_phrases = ["hey buddy", "stop barking", "good dog"]
"#,
        )
        .unwrap();
        let platform = Arc::new(FakePlatform::new(vec![]));
        let shared = SharedAgentState::new(&cfg.assistant_name);
        let http = build_shared_tailscale_client().unwrap();
        let session = VoiceSession::new(
            &cfg,
            platform,
            shared,
            http,
            None,
            None,
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );

        // Assistant opens compose and asks a question.
        session.record_turn_outcome(
            "Click new message",
            &TurnOutcome::Done("New message window is open. Who's it going to?".into()),
        );
        assert!(session.is_awaiting_reply_now());

        // Bare wake-word nudge ("Orion.") MUST NOT wipe out awaiting_reply!
        let out = session.process_transcript("Orion.", None, false).await;
        assert!(matches!(out, VoiceOutput::FastDone { .. }));
        assert!(
            session.is_awaiting_reply_now(),
            "bare presence check must preserve awaiting_reply"
        );

        let ignore_phrases: Vec<String> =
            vec!["hey buddy".into(), "stop barking".into(), "good dog".into()];

        // Active-conversation command rescue catches real email/UI imperatives & dictation...
        for cmd in [
            "click the invoice email",
            "load the invoice email",
            "why don t you load the invoice email",
            "archive usps newsletter and receipt",
        ] {
            assert!(
                is_active_conversation_command(cmd, false, &ignore_phrases),
                "expected active rescue for {cmd:?}"
            );
        }
        assert!(is_active_conversation_command(
            "my son is going on a field trip so i need to write a quick email to his teacher",
            true,
            &ignore_phrases,
        ));
        // ...while keeping configured room/pet chatter completely out!
        for chatter in [
            "hey buddy",
            "stop barking",
            "good dog",
            "dead",
            "hey buddy drop it",
            "i was",
        ] {
            assert!(
                !is_active_conversation_command(chatter, true, &ignore_phrases),
                "chatter must NOT be rescued: {chatter:?}"
            );
        }

        // Missed-speech recovery detects meta follow-up questions.
        assert!(is_missed_speech_reference(
            "orion did you hear what i just said"
        ));
        assert!(is_missed_speech_reference("did you catch that"));
        assert!(!is_missed_speech_reference("click new message"));
    }

    #[tokio::test]
    async fn voice_standby_sleeps_blocks_all_noise_and_wakes_cleanly() {
        let cfg = Config::parse_toml(
            r#"
assistant_name = "Orion"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
[window_manager]
enabled = true
"#,
        )
        .unwrap();
        let platform = Arc::new(FakePlatform::new(vec![]));
        let shared = SharedAgentState::new(&cfg.assistant_name);
        let http = build_shared_tailscale_client().unwrap();
        let session = VoiceSession::new(
            &cfg,
            platform.clone(),
            shared,
            http,
            None,
            None,
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );

        // 1. Sleep command puts session into standby mode.
        let sleep_out = session
            .process_transcript("Orion, go to sleep.", None, false)
            .await;
        assert!(
            matches!(sleep_out, VoiceOutput::Standby { sleeping: true, .. }),
            "expected Standby(sleeping=true), got {sleep_out:?}"
        );
        assert!(session.is_standby());

        // 2. While in standby, ALL unaddressed commands/noise are ignored with zero actions.
        for noise in [
            "Open up Chrome.",
            "My server is not accessible over the internet.",
            "Go to space 2.",
            "Pause Spotify.",
        ] {
            let out = session
                .process_transcript(noise, Some("Google Chrome"), false)
                .await;
            assert!(
                matches!(out, VoiceOutput::Ignored { .. }),
                "standby must ignore {noise:?}, got {out:?}"
            );
        }
        assert!(platform.recorded_actions().is_empty());

        // 3. Explicit "wake up" exits standby cleanly.
        let wake_out = session.process_transcript("Wake up.", None, false).await;
        assert!(
            matches!(
                wake_out,
                VoiceOutput::Standby {
                    sleeping: false,
                    ..
                }
            ),
            "expected Standby(sleeping=false), got {wake_out:?}"
        );
        assert!(!session.is_standby());
        assert!(session.is_window_open_now());

        // 4. "Pause listening" works without repeating assistant name, then one-breath
        //    "Hey Orion, go to space 3." wakes up AND runs immediately!
        let sleep2 = session
            .process_transcript("Pause listening.", None, false)
            .await;
        assert!(matches!(
            sleep2,
            VoiceOutput::Standby { sleeping: true, .. }
        ));
        assert!(session.is_standby());

        let one_breath = session
            .process_transcript("Hey Orion, go to space 3.", None, false)
            .await;
        assert!(!session.is_standby());
        assert_eq!(
            one_breath,
            VoiceOutput::FastDone {
                text: "Space 3.".into(),
                transcript: "Hey Orion, go to space 3.".into(),
            }
        );

        // 5. Idle "Stop." closes the active window silently instead of escalating to planner.
        session.record_turn_outcome(
            "Open Chrome",
            &TurnOutcome::Done("Chrome is up. What next?".into()),
        );
        assert!(session.is_window_open_now());
        assert!(session.is_awaiting_reply_now());
        let stop_idle = session.process_transcript("Stop.", None, false).await;
        assert!(matches!(stop_idle, VoiceOutput::Ignored { .. }));
        assert!(!session.is_window_open_now());
        assert!(!session.is_awaiting_reply_now());

        // 6. Clipped trailing-ellipsis fragment is ignored even when window is open.
        session.open_window();
        let frag = session
            .process_transcript("This is all my...", Some("Google Chrome"), false)
            .await;
        assert!(matches!(frag, VoiceOutput::Ignored { .. }));
    }
}
