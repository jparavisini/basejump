//! Linux (Hyprland/Wayland) voice front-end.
//!
//! Feeds 16 kHz mono PCM from the PipeWire default source through
//! `basejump_core::VoiceSession` (VAD, wake word, STT, reflexes, System-1 gate, TTS)
//! and drives `Agent` turns on the shared runtime.
//!
//! Capture is `parecord --raw`, playback is `paplay`. Everything above the audio
//! transport (endpointing, wake word, confirm-by-voice, standby, steering, chatter
//! filtering) is the same `VoiceSession` the macOS app drives over FFI.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use basejump_core::platform::ConfirmationHandler;
use basejump_core::{
    Agent, Config, ConfirmDecision, ConfirmRequest, HudState, OpenAiClient, Platform,
    SharedAgentState, SystemOneGateClient, TtsClient, TurnOutcome, VoiceOutput, VoiceSession,
    build_shared_tailscale_client,
};
use tracing::{debug, info, warn};

use crate::ctl::{self, Board};
use crate::hyprland::HyprlandPlatform;

/// 16 kHz mono i16 — the rate `UtteranceFramer` and the STT endpoints expect.
const CHUNK_SAMPLES: usize = 320; // 20 ms
/// PipeWire/`parecord` delivers a large DC ramp when the stream opens; feeding it to the
/// VAD would latch `noise_floor` at its ceiling and poison endpointing for the session.
const STARTUP_DISCARD_CHUNKS: usize = 50; // 1 s
/// Keep the mic muted briefly after playback ends so room echo doesn't get transcribed.
const ECHO_HANGOVER: Duration = Duration::from_millis(350);

struct TurnActiveGuard<'a>(&'a VoiceSession);

impl<'a> TurnActiveGuard<'a> {
    fn new(voice: &'a VoiceSession) -> Self {
        voice.set_turn_active(true);
        Self(voice)
    }
}

impl Drop for TurnActiveGuard<'_> {
    fn drop(&mut self) {
        self.0.set_turn_active(false);
    }
}

/// Runs one agent turn on the shared runtime and reports it on the board.
#[allow(clippy::too_many_arguments)]
fn spawn_turn(
    agent: Arc<tokio::sync::Mutex<Agent<HyprlandPlatform, OpenAiClient>>>,
    voice: Arc<VoiceSession>,
    platform: Arc<HyprlandPlatform>,
    board: Arc<Board>,
    rt: tokio::runtime::Handle,
    prompt: String,
    skip_vision: bool,
    reset_session: bool,
) {
    tokio::spawn(async move {
        let mut a = agent.lock().await;
        if reset_session {
            a.reset_session();
        }
        platform.clear_abort();
        let _guard = TurnActiveGuard::new(&voice);

        match a.run_turn_with_vision(&prompt, !skip_vision).await {
            Ok(outcome) => {
                let text = match &outcome {
                    TurnOutcome::Done(t) | TurnOutcome::Ask(t) => t.clone(),
                    TurnOutcome::Aborted => "Stopped.".to_string(),
                    TurnOutcome::MaxStepsReached(n) => format!("Stopped after {n} steps."),
                };
                voice.record_turn_outcome(&prompt, &outcome);
                println!("{text}");
                board.update(|s| {
                    s.state = "idle".into();
                    s.detail.clear();
                    s.answer = text.clone();
                });
                voice.speak_async(&rt, &text);
            }
            Err(e) => {
                eprintln!("[error] {e}");
                board.update(|s| {
                    s.state = "idle".into();
                    s.answer = format!("error: {e}");
                });
                voice.speak_async(&rt, "Something went wrong.");
            }
        }
    });
}

/// `paplay` wrapper that lets the capture loop mute itself while TTS is audible.
struct Speaker {
    current: Arc<Mutex<Option<Child>>>,
    playing: Arc<AtomicBool>,
    quiet_until: Arc<Mutex<Instant>>,
}

impl Speaker {
    fn new() -> Self {
        Self {
            current: Arc::new(Mutex::new(None)),
            playing: Arc::new(AtomicBool::new(false)),
            quiet_until: Arc::new(Mutex::new(Instant::now())),
        }
    }

    fn play(&self, wav: &[u8]) {
        self.stop();
        let path = std::env::temp_dir().join(format!("basejump-tts-{}.wav", std::process::id()));
        if let Err(e) = std::fs::write(&path, wav) {
            warn!(error = %e, "failed to write TTS wav");
            return;
        }
        let child = match Command::new("paplay")
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "failed to spawn paplay");
                return;
            }
        };
        self.playing.store(true, Ordering::SeqCst);
        *self.current.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);

        // Reap the child and drop the mute flag as soon as playback finishes.
        let current = self.current.clone();
        let playing = self.playing.clone();
        let quiet_until = self.quiet_until.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(50));
                let mut guard = current.lock().unwrap_or_else(|e| e.into_inner());
                match guard.as_mut() {
                    Some(child) => match child.try_wait() {
                        Ok(Some(_)) | Err(_) => {
                            *guard = None;
                            break;
                        }
                        Ok(None) => {}
                    },
                    None => break, // stop() already took the handle
                }
            }
            playing.store(false, Ordering::SeqCst);
            *quiet_until.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now() + ECHO_HANGOVER;
        });
    }

    fn stop(&self) {
        if let Some(mut child) = self
            .current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.playing.store(false, Ordering::SeqCst);
        if let Ok(mut q) = self.quiet_until.lock() {
            *q = Instant::now() + ECHO_HANGOVER;
        }
    }

    /// True while TTS is audible, plus a short hangover so room echo decays.
    fn is_speaking(&self) -> bool {
        if self.playing.load(Ordering::SeqCst) {
            return true;
        }
        self.quiet_until
            .lock()
            .map(|q| Instant::now() < *q)
            .unwrap_or(false)
    }
}

/// Voice confirmation gate: speaks the request, then blocks the agent turn until the
/// audio loop reports a spoken yes/no (or the timeout expires, which denies).
struct VoiceConfirm {
    voice: Arc<VoiceSession>,
    rt: tokio::runtime::Handle,
    pending: Mutex<Option<std::sync::mpsc::Sender<bool>>>,
}

impl VoiceConfirm {
    fn new(voice: Arc<VoiceSession>, rt: tokio::runtime::Handle) -> Self {
        Self {
            voice,
            rt,
            pending: Mutex::new(None),
        }
    }

    fn resolve(&self, allow: bool) {
        if let Some(tx) = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(allow);
        }
    }
}

impl ConfirmationHandler for VoiceConfirm {
    fn confirm(&self, request: &ConfirmRequest) -> ConfirmDecision {
        let target = request
            .target_label
            .as_deref()
            .map(|t| format!(" on {t}"))
            .unwrap_or_default();
        let spoken = format!(
            "{} {}{}. Say yes to allow, or no to cancel.",
            "Please confirm:", request.action_summary, target
        );
        info!(
            summary = %request.action_summary,
            reason = %request.reason,
            "voice confirm requested"
        );
        self.voice.speak_async(&self.rt, &spoken);
        self.voice.set_confirm_active(true);

        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
        let allow = rx.recv_timeout(Duration::from_secs(45)).unwrap_or(false);
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.voice.set_confirm_active(false);

        info!(allow, "voice confirm resolved");
        if allow {
            ConfirmDecision::Allow
        } else {
            ConfirmDecision::Deny
        }
    }
}

/// Spawns `parecord` and streams 20 ms chunks of 16 kHz mono i16 to the async loop.
///
/// `BASEJUMP_AUDIO_SOURCE` overrides the capture device (any PipeWire/Pulse source
/// name, e.g. `alsa_input.pci-0000_00_1f.3.analog-stereo`); unset uses the default source.
fn spawn_capture() -> std::io::Result<tokio::sync::mpsc::Receiver<Vec<i16>>> {
    let mut cmd = Command::new("parecord");
    cmd.args([
        "--raw",
        "--format=s16le",
        "--rate=16000",
        "--channels=1",
        "--latency-msec=20",
    ]);
    if let Some(device) = std::env::var("BASEJUMP_AUDIO_SOURCE")
        .ok()
        .filter(|d| !d.trim().is_empty())
    {
        cmd.arg(format!("--device={}", device.trim()));
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdout = child.stdout.take().expect("parecord stdout is piped");
    let (tx, rx) = tokio::sync::mpsc::channel::<Vec<i16>>(128);

    std::thread::spawn(move || {
        let mut buf = [0u8; CHUNK_SAMPLES * 2];
        loop {
            if stdout.read_exact(&mut buf).is_err() {
                break;
            }
            let samples: Vec<i16> = buf
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| i16::from_le_bytes(*c))
                .collect();
            if tx.blocking_send(samples).is_err() {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });

    Ok(rx)
}

pub async fn run_voice(cfg: Config) -> Result<(), Box<dyn std::error::Error>> {
    if cfg.stt.is_none() {
        return Err(
            "[voice] no [stt] endpoint configured — add an [stt] block to config.toml".into(),
        );
    }

    let platform = Arc::new(HyprlandPlatform::new());
    let llm = Arc::new(OpenAiClient::new(cfg.planner.clone())?);
    let http = build_shared_tailscale_client()?;
    let gate = cfg
        .gate
        .clone()
        .map(|ep| Arc::new(SystemOneGateClient::with_http(ep, http.clone())));
    let tts = cfg
        .tts
        .clone()
        .map(|ep| Arc::new(TtsClient::with_http(ep, http.clone())));
    let shared = SharedAgentState::new(&cfg.assistant_name);

    let speaker = Arc::new(Speaker::new());
    let (sp_play, sp_stop) = (speaker.clone(), speaker.clone());
    let voice = Arc::new(VoiceSession::new(
        &cfg,
        platform.clone(),
        shared.clone(),
        http,
        gate.clone(),
        tts,
        Arc::new(move |wav| sp_play.play(wav)),
        Arc::new(move || sp_stop.stop()),
    ));

    let rt = tokio::runtime::Handle::current();
    let confirm = Arc::new(VoiceConfirm::new(voice.clone(), rt.clone()));

    // ---- control surface (bar widget / hotkeys / scripts) -------------------
    let board = Board::new();
    let shutdown = Arc::new(AtomicBool::new(false));
    // Capture runs only while this is true, so the microphone is released —
    // and the TV in the background is not transcribed — until the user asks
    // for it with `basejump ctl listen-toggle` (or the bar's Listen button).
    let listening = Arc::new(AtomicBool::new(false));
    {
        let board = board.clone();
        platform.set_hud_sink(Arc::new(move |hud: HudState| {
            board.update(|s| match &hud {
                HudState::Idle => {
                    s.state = "idle".into();
                    s.detail.clear();
                }
                HudState::Listening => {
                    s.state = "listening".into();
                    s.detail.clear();
                }
                HudState::Thinking { detail } => {
                    s.state = "thinking".into();
                    s.detail = detail.clone();
                }
                HudState::Acting { detail } => {
                    s.state = "acting".into();
                    s.detail = detail.clone();
                }
                HudState::Confirm { prompt } => {
                    s.state = "confirm".into();
                    s.detail = prompt.clone();
                }
                HudState::Paused { reason } => {
                    s.state = "paused".into();
                    s.detail = reason.clone();
                }
            });
        }));
    }

    // Mirror the toggle state the UI shows.
    {
        let board = board.clone();
        platform.set_annotations_sink(Arc::new(move |annotations| {
            board.update(|s| s.annotations = annotations);
        }));
    }

    let sync_toggles = {
        let board = board.clone();
        let voice = voice.clone();
        let shared = shared.clone();
        let listening = listening.clone();
        move || {
            board.update(|s| {
                s.tts = voice.get_tts_enabled();
                s.listening = listening.load(Ordering::SeqCst);
                s.standby = voice.is_standby();
                s.coach = shared.coach_mode();
                s.wake_required = voice.get_require_wake_word();
                s.voice = voice.get_tts_voice();
                s.recent = shared.recent_actions();
            });
        }
    };
    sync_toggles();

    let mut agent = Agent::new(cfg.clone(), platform.clone(), llm)
        .with_shared_state(shared.clone())
        .with_gate(gate)
        .with_confirmation_handler(confirm.clone());
    {
        let voice_bg = voice.clone();
        let rt_bg = rt.clone();
        agent = agent.with_background_done_callback(Arc::new(move |title: &str, result: &str| {
            let raw = if !result.contains('\n') && result.chars().count() <= 80 {
                format!("{title} finished. {result}")
            } else {
                format!("{title} is done.")
            };
            voice_bg.speak_async(&rt_bg, &raw);
        }));
    }
    let agent = Arc::new(tokio::sync::Mutex::new(agent));

    // Control socket: `basejump ctl <cmd>` / `basejump ctl watch`.
    {
        let board_cmd = board.clone();
        let voice = voice.clone();
        let shared = shared.clone();
        let platform = platform.clone();
        let confirm = confirm.clone();
        let agent = agent.clone();
        let shutdown = shutdown.clone();
        let listening = listening.clone();
        let rt_cmd = rt.clone();
        let on_command: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |raw: String| {
            let cmd = raw.trim().to_string();
            info!(%cmd, "control command");
            let (voice, shared, platform, confirm, agent) = (
                voice.clone(),
                shared.clone(),
                platform.clone(),
                confirm.clone(),
                agent.clone(),
            );
            let listening = listening.clone();
            let board = board_cmd.clone();
            let shutdown = shutdown.clone();
            let rt_cmd = rt_cmd.clone();
            let rt_spawn = rt_cmd.clone();
            rt_spawn.spawn(async move {
                match cmd.as_str() {
                    "stop" => platform.abort(),
                    "new-session" => agent.lock().await.reset_session(),
                    "tts-on" => voice.set_tts_enabled(true),
                    "tts-off" => voice.set_tts_enabled(false),
                    "standby-on" => voice.set_standby(true),
                    "standby-off" => voice.set_standby(false),
                    "coach-on" => shared.set_coach_mode(true),
                    "coach-off" => shared.set_coach_mode(false),
                    "wake-on" => voice.set_require_wake_word(true),
                    "wake-off" => voice.set_require_wake_word(false),
                    "confirm-allow" => confirm.resolve(true),
                    "confirm-deny" => confirm.resolve(false),
                    "clear-annotations" => platform.clear_annotations(),
                    "listen-on" => listening.store(true, Ordering::SeqCst),
                    "listen-off" => listening.store(false, Ordering::SeqCst),
                    "listen-toggle" => {
                        let now = !listening.load(Ordering::SeqCst);
                        listening.store(now, Ordering::SeqCst);
                        info!(listening = now, "listen toggled");
                    }
                    "quit" => shutdown.store(true, Ordering::SeqCst),
                    other => {
                        if let Some(text) = other.strip_prefix("ask ") {
                            let prompt = text.trim().to_string();
                            if !prompt.is_empty() {
                                board.update(|s| {
                                    s.transcript = prompt.clone();
                                    s.state = "thinking".into();
                                    s.detail = prompt.clone();
                                });
                                spawn_turn(
                                    agent, voice, platform, board, rt_cmd, prompt, false, false,
                                );
                                return;
                            }
                        } else if let Some(name) = other.strip_prefix("voice ") {
                            voice.set_tts_voice(name.trim());
                        } else {
                            warn!(%other, "unknown control command");
                        }
                    }
                }
                // Publish the resulting toggle state to the UI.
                board.update(|s| {
                    s.tts = voice.get_tts_enabled();
                    s.listening = listening.load(Ordering::SeqCst);
                    s.standby = voice.is_standby();
                    s.coach = shared.coach_mode();
                    s.wake_required = voice.get_require_wake_word();
                    s.voice = voice.get_tts_voice();
                    s.recent = shared.recent_actions();
                });
            });
        });
        let board_srv = board.clone();
        rt.spawn(async move {
            if let Err(e) = ctl::serve(board_srv, on_command).await {
                warn!(error = %e, "control socket failed");
            }
        });
    }

    // Keep the focused window class fresh for app-scoped brain notes and the gate.
    let active_app: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    {
        let slot = active_app.clone();
        rt.spawn(async move {
            loop {
                if let Some(class) = crate::hyprland::active_window_class()
                    && let Ok(mut g) = slot.lock()
                {
                    *g = Some(class);
                }
                tokio::time::sleep(Duration::from_millis(1000)).await;
            }
        });
    }

    println!(
        "[voice] listening — STT={} TTS={} wake_word={:?}",
        cfg.stt.as_ref().map(|e| e.model.as_str()).unwrap_or("-"),
        if voice.has_tts() { "on" } else { "off" },
        cfg.voice.wake_word
    );
    println!("[voice] not listening — `basejump ctl listen-toggle` starts it.");

    // Capture runs only while listening. Dropping the receiver makes the reader
    // thread kill parecord, which releases the microphone so dictation and calls
    // can have it; turning it back on starts a fresh stream and resets the VAD.
    let mut rx: Option<tokio::sync::mpsc::Receiver<Vec<i16>>> = None;
    let mut rms = 0.0f32;

    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }

        if !listening.load(Ordering::SeqCst) {
            if rx.take().is_some() {
                info!("stopped listening (microphone released)");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }

        if rx.is_none() {
            match spawn_capture() {
                Ok(mut fresh) => {
                    // Drop the open-stream transient before the VAD ever sees it.
                    let mut ready = true;
                    for _ in 0..STARTUP_DISCARD_CHUNKS {
                        if fresh.recv().await.is_none() {
                            ready = false;
                            break;
                        }
                    }
                    if !ready {
                        warn!("capture stream ended during startup");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    voice.reset_vad();
                    info!("listening");
                    rx = Some(fresh);
                }
                Err(e) => {
                    warn!(error = %e, "failed to start capture");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            }
        }

        let chunk = match rx.as_mut().unwrap().recv().await {
            Some(chunk) => chunk,
            // parecord exited: drop the receiver and let the loop restart it.
            None => {
                rx = None;
                continue;
            }
        };
        // Mute the mic while TTS is audible: there is no hardware AEC on Linux, so
        // otherwise the assistant transcribes its own voice and loops.
        if speaker.is_speaking() {
            continue;
        }

        let app = active_app.lock().ok().and_then(|g| g.clone());
        let out = voice.push_pcm(&chunk, app.as_deref(), &mut rms).await;

        match out {
            VoiceOutput::None | VoiceOutput::SpeechStarted => {}
            VoiceOutput::Ignored { transcript } => {
                debug!(%transcript, "ignored utterance");
            }
            VoiceOutput::Reset { transcript } => {
                info!(%transcript, "session reset requested");
                agent.lock().await.reset_session();
            }
            VoiceOutput::Abort { transcript } => {
                info!(%transcript, "voice stop — aborting turn");
                platform.abort();
            }
            VoiceOutput::ConfirmDecision { allow, transcript } => {
                info!(%transcript, allow, "voice confirm decision");
                confirm.resolve(allow);
            }
            VoiceOutput::Steer { prompt } => {
                info!(%prompt, "queued mid-task steering");
            }
            VoiceOutput::FastDone { text, transcript } => {
                println!("[fast] {text}");
                debug!(%transcript, "fast reflex handled utterance");
            }
            VoiceOutput::Standby {
                sleeping,
                text,
                transcript,
            } => {
                println!("[standby] {text}");
                info!(%transcript, sleeping, "standby transition");
            }
            VoiceOutput::Prompt {
                prompt,
                transcript,
                reset_session,
                skip_vision,
            } => {
                println!("[heard] {transcript}");
                board.update(|s| {
                    s.transcript = transcript.clone();
                    s.state = "thinking".into();
                    s.detail = prompt.clone();
                });
                spawn_turn(
                    agent.clone(),
                    voice.clone(),
                    platform.clone(),
                    board.clone(),
                    rt.clone(),
                    prompt,
                    skip_vision,
                    reset_session,
                );
            }
            VoiceOutput::Error { text } => {
                eprintln!("[stt error] {text}");
            }
        }
    }

    Ok(())
}
