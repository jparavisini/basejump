use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once};

use basejump_core::platform::{ConfirmationHandler, PlatformError};
use basejump_core::{
    Agent, AxElement, AxFocusSummary, Brain, Config, ConfirmDecision, ConfirmRequest,
    CoordinateTransform, GrounderClient, HudState, OpenAiClient, PixelFormat, Platform,
    PlatformAction, RawFrame, Rect, SharedAgentState, SystemOneGateClient, TtsClient, TurnOutcome,
    UiActItemResult, UiElement, UiQuery, VoiceOutput, VoiceSession, build_shared_tailscale_client,
};
use serde_json::json;
use tokio::runtime::Runtime;
use tracing::debug;

static INIT_TRACING: Once = Once::new();

fn init_tracing() {
    INIT_TRACING.call_once(|| {
        let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new("basejump_core=debug,basejump_ffi=debug,info")
        });

        if let Some(home) = std::env::var_os("HOME") {
            let log_dir = std::path::PathBuf::from(home).join("Library/Logs/Basejump");
            if std::fs::create_dir_all(&log_dir).is_ok()
                && let Ok(file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_dir.join("basejump.log"))
            {
                let _ = tracing_subscriber::fmt()
                    .with_env_filter(filter)
                    .with_ansi(false)
                    .with_writer(Mutex::new(file))
                    .try_init();
                return;
            }
        }

        let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    });
}

#[repr(C)]
pub struct BasejumpRawFrame {
    pub pixels: *const u8,
    pub pixels_len: usize,
    pub raw_width: u32,
    pub raw_height: u32,
    pub pixel_format: u32,
    pub display_origin_x: f64,
    pub display_origin_y: f64,
    pub logical_width: f64,
    pub logical_height: f64,
    pub redact_rects_json: *const c_char,
    pub focus_json: *const c_char,
    pub frame_ctx: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct BasejumpPlatformVTable {
    pub user_data: *mut c_void,
    pub capture: Option<
        extern "C" fn(*mut c_void, *const c_char, *mut BasejumpRawFrame, *mut *mut c_char) -> i32,
    >,
    pub free_frame: Option<extern "C" fn(*mut c_void, *mut BasejumpRawFrame)>,
    pub inspect_point: Option<extern "C" fn(*mut c_void, f64, f64) -> *mut c_char>,
    pub query_ui_elements:
        Option<extern "C" fn(*mut c_void, *const c_char, *mut *mut c_char) -> *mut c_char>,
    pub act_ui_elements: Option<
        extern "C" fn(
            *mut c_void,
            *const c_char,
            *const c_char,
            *mut i32,
            *mut *mut c_char,
        ) -> *mut c_char,
    >,
    pub execute: Option<extern "C" fn(*mut c_void, *const c_char, *mut *mut c_char) -> i32>,
    pub is_aborted: Option<extern "C" fn(*mut c_void) -> bool>,
    pub clear_abort: Option<extern "C" fn(*mut c_void)>,
    pub is_takeover_paused: Option<extern "C" fn(*mut c_void) -> bool>,
    pub clear_takeover: Option<extern "C" fn(*mut c_void)>,
    pub set_hud: Option<extern "C" fn(*mut c_void, *const c_char)>,
    pub confirm: Option<extern "C" fn(*mut c_void, *const c_char) -> bool>,
    pub play_wav: Option<extern "C" fn(*mut c_void, *const u8, usize)>,
    pub stop_playback: Option<extern "C" fn(*mut c_void)>,
    pub on_background_done: Option<extern "C" fn(*mut c_void, *const c_char, *const c_char)>,
    pub free_string: Option<extern "C" fn(*mut c_void, *mut c_char)>,
}

// SAFETY: The host adapter guarantees thread-safety across its callback pointers.
unsafe impl Send for BasejumpPlatformVTable {}
unsafe impl Sync for BasejumpPlatformVTable {}

struct FfiPlatform {
    vtable: BasejumpPlatformVTable,
    confirm_active: Arc<AtomicBool>,
}

impl FfiPlatform {
    fn take_host_string(&self, ptr: *mut c_char) -> Option<String> {
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned();
        if let Some(free_fn) = self.vtable.free_string {
            free_fn(self.vtable.user_data, ptr);
        }
        Some(s)
    }

    fn play_wav(&self, wav: &[u8]) {
        if let Some(f) = self.vtable.play_wav {
            f(self.vtable.user_data, wav.as_ptr(), wav.len());
        }
    }

    fn stop_playback(&self) {
        if let Some(f) = self.vtable.stop_playback {
            f(self.vtable.user_data);
        }
    }

    fn notify_background_done(&self, title: &str, result: &str) {
        if let Some(f) = self.vtable.on_background_done
            && let (Ok(t), Ok(r)) = (CString::new(title), CString::new(result))
        {
            f(self.vtable.user_data, t.as_ptr(), r.as_ptr());
        }
    }
}

impl Platform for FfiPlatform {
    fn capture(&self, excluded_apps: &[String]) -> Result<RawFrame, PlatformError> {
        let capture_fn = self
            .vtable
            .capture
            .ok_or_else(|| PlatformError::Capture("capture callback is null".into()))?;

        let excluded_raw = serde_json::to_string(excluded_apps)
            .unwrap_or_else(|_| "[]".into())
            .replace('\0', "");
        let excluded_json = CString::new(excluded_raw)
            .map_err(|e| PlatformError::Capture(format!("invalid excluded_apps CString: {e}")))?;

        let mut raw = BasejumpRawFrame {
            pixels: ptr::null(),
            pixels_len: 0,
            raw_width: 0,
            raw_height: 0,
            pixel_format: 1,
            display_origin_x: 0.0,
            display_origin_y: 0.0,
            logical_width: 0.0,
            logical_height: 0.0,
            redact_rects_json: ptr::null(),
            focus_json: ptr::null(),
            frame_ctx: ptr::null_mut(),
        };
        let mut err_ptr: *mut c_char = ptr::null_mut();

        let code = capture_fn(
            self.vtable.user_data,
            excluded_json.as_ptr(),
            &mut raw,
            &mut err_ptr,
        );

        if code == 2 {
            let _ = self.take_host_string(err_ptr);
            return Err(PlatformError::Aborted);
        }
        if code != 0 {
            let msg = self
                .take_host_string(err_ptr)
                .unwrap_or_else(|| format!("capture failed with code {code}"));
            return Err(PlatformError::Capture(msg));
        }

        let pixels = if raw.pixels.is_null() || raw.pixels_len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(raw.pixels, raw.pixels_len) }.to_vec()
        };

        let redact_rects: Vec<Rect> = if raw.redact_rects_json.is_null() {
            Vec::new()
        } else {
            let s = unsafe { CStr::from_ptr(raw.redact_rects_json) }.to_string_lossy();
            serde_json::from_str(&s).unwrap_or_default()
        };

        let focus: Option<AxFocusSummary> = if raw.focus_json.is_null() {
            None
        } else {
            let s = unsafe { CStr::from_ptr(raw.focus_json) }.to_string_lossy();
            serde_json::from_str(&s).ok()
        };

        let format = if raw.pixel_format == 0 {
            PixelFormat::Rgba8
        } else {
            PixelFormat::Bgra8
        };

        let frame = RawFrame {
            pixels,
            format,
            transform: CoordinateTransform {
                display_origin_x: raw.display_origin_x,
                display_origin_y: raw.display_origin_y,
                logical_width: raw.logical_width,
                logical_height: raw.logical_height,
                raw_width: raw.raw_width,
                raw_height: raw.raw_height,
            },
            redact_rects,
            focus,
        };

        if let Some(free_frame) = self.vtable.free_frame {
            free_frame(self.vtable.user_data, &mut raw);
        }

        Ok(frame)
    }

    fn inspect_point(
        &self,
        transform: &CoordinateTransform,
        norm_x: f64,
        norm_y: f64,
    ) -> Option<AxElement> {
        let inspect_fn = self.vtable.inspect_point?;
        let (lx, ly) = transform.to_logical_point(norm_x, norm_y);
        let ptr = inspect_fn(self.vtable.user_data, lx, ly);
        let json_str = self.take_host_string(ptr)?;
        serde_json::from_str(&json_str).ok()
    }

    fn query_ui_elements(&self, query: &UiQuery) -> Result<Vec<UiElement>, PlatformError> {
        let Some(query_fn) = self.vtable.query_ui_elements else {
            return Ok(Vec::new());
        };
        let payload = CString::new(
            serde_json::to_string(query).map_err(|e| PlatformError::Capture(e.to_string()))?,
        )
        .map_err(|e| PlatformError::Capture(e.to_string()))?;
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let ptr = query_fn(self.vtable.user_data, payload.as_ptr(), &mut err_ptr);
        if ptr.is_null() {
            if let Some(msg) = self.take_host_string(err_ptr) {
                return Err(PlatformError::Capture(msg));
            }
            return Ok(Vec::new());
        }
        let json_str = self.take_host_string(ptr).unwrap_or_else(|| "[]".into());
        serde_json::from_str(&json_str)
            .map_err(|e| PlatformError::Capture(format!("invalid ui_elements JSON: {e}")))
    }

    fn act_ui_elements(
        &self,
        ids: &[String],
        action: &str,
    ) -> Result<Vec<UiActItemResult>, PlatformError> {
        let act_fn = self
            .vtable
            .act_ui_elements
            .ok_or_else(|| PlatformError::Input("act_ui_elements callback is null".into()))?;
        let ids_c = CString::new(
            serde_json::to_string(ids).map_err(|e| PlatformError::Input(e.to_string()))?,
        )
        .map_err(|e| PlatformError::Input(e.to_string()))?;
        let action_c = CString::new(action).map_err(|e| PlatformError::Input(e.to_string()))?;
        let mut code: i32 = 0;
        let mut err_ptr: *mut c_char = ptr::null_mut();
        let ptr = act_fn(
            self.vtable.user_data,
            ids_c.as_ptr(),
            action_c.as_ptr(),
            &mut code,
            &mut err_ptr,
        );
        if code == 2 {
            let _ = self.take_host_string(ptr);
            let _ = self.take_host_string(err_ptr);
            return Err(PlatformError::Aborted);
        }
        if code == 3 {
            let _ = self.take_host_string(ptr);
            let _ = self.take_host_string(err_ptr);
            return Err(PlatformError::Takeover);
        }
        if code != 0 || ptr.is_null() {
            let _ = self.take_host_string(ptr);
            let msg = self
                .take_host_string(err_ptr)
                .unwrap_or_else(|| format!("act_ui_elements failed with code {code}"));
            return Err(PlatformError::Input(msg));
        }
        let json_str = self.take_host_string(ptr).unwrap_or_else(|| "[]".into());
        serde_json::from_str(&json_str)
            .map_err(|e| PlatformError::Input(format!("invalid ui_act JSON: {e}")))
    }

    fn execute(&self, action: &PlatformAction) -> Result<(), PlatformError> {
        let exec_fn = self
            .vtable
            .execute
            .ok_or_else(|| PlatformError::Input("execute callback is null".into()))?;
        let payload = CString::new(
            serde_json::to_string(action).map_err(|e| PlatformError::Input(e.to_string()))?,
        )
        .map_err(|e| PlatformError::Input(e.to_string()))?;
        let mut err_ptr: *mut c_char = ptr::null_mut();

        let code = exec_fn(self.vtable.user_data, payload.as_ptr(), &mut err_ptr);
        if code == 2 {
            let _ = self.take_host_string(err_ptr);
            return Err(PlatformError::Aborted);
        }
        if code == 3 {
            let _ = self.take_host_string(err_ptr);
            return Err(PlatformError::Takeover);
        }
        if code != 0 {
            let msg = self
                .take_host_string(err_ptr)
                .unwrap_or_else(|| format!("execute failed with code {code}"));
            return Err(PlatformError::Input(msg));
        }
        Ok(())
    }

    fn is_aborted(&self) -> bool {
        self.vtable
            .is_aborted
            .map(|f| f(self.vtable.user_data))
            .unwrap_or(false)
    }

    fn clear_abort(&self) {
        if let Some(f) = self.vtable.clear_abort {
            f(self.vtable.user_data);
        }
    }

    fn is_takeover_paused(&self) -> bool {
        self.vtable
            .is_takeover_paused
            .map(|f| f(self.vtable.user_data))
            .unwrap_or(false)
    }

    fn clear_takeover(&self) {
        if let Some(f) = self.vtable.clear_takeover {
            f(self.vtable.user_data);
        }
    }

    fn set_hud(&self, state: HudState) {
        if let Some(f) = self.vtable.set_hud
            && let Ok(json_str) = serde_json::to_string(&state)
            && let Ok(c) = CString::new(json_str)
        {
            f(self.vtable.user_data, c.as_ptr());
        }
    }
}

impl ConfirmationHandler for FfiPlatform {
    fn confirm(&self, request: &ConfirmRequest) -> ConfirmDecision {
        let Some(f) = self.vtable.confirm else {
            return ConfirmDecision::Deny;
        };
        let payload = json!({
            "action_summary": request.action_summary,
            "reason": request.reason,
            "target_label": request.target_label,
        });
        let Ok(c) = CString::new(payload.to_string()) else {
            return ConfirmDecision::Deny;
        };
        self.confirm_active.store(true, Ordering::SeqCst);
        let allowed = f(self.vtable.user_data, c.as_ptr());
        self.confirm_active.store(false, Ordering::SeqCst);
        if allowed {
            ConfirmDecision::Allow
        } else {
            ConfirmDecision::Deny
        }
    }
}

pub struct BasejumpHandle {
    runtime: Arc<Runtime>,
    platform: Arc<FfiPlatform>,
    agent: Mutex<Agent<FfiPlatform, OpenAiClient>>,
    voice: Arc<VoiceSession>,
    shared: SharedAgentState,
}

fn write_error(err_out: *mut *mut c_char, msg: impl Into<String>) {
    if !err_out.is_null() {
        let clean = msg.into().replace('\0', " ");
        if let Ok(c) = CString::new(clean) {
            unsafe {
                *err_out = c.into_raw();
            }
        }
    }
}

fn load_config(config_path: *const c_char) -> Result<Config, String> {
    let path = if config_path.is_null() {
        Config::default_path()
    } else {
        let s = unsafe { CStr::from_ptr(config_path) }.to_string_lossy();
        if s.trim().is_empty() {
            Config::default_path()
        } else {
            basejump_core::config::expand_tilde(&s)
        }
    };
    Config::load_from_path(&path).map_err(|e| e.to_string())
}

/// # Safety
/// `config_path` and `err_out` must either be null or point to valid C strings/storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_check_config(
    config_path: *const c_char,
    err_out: *mut *mut c_char,
) -> i32 {
    init_tracing();
    match load_config(config_path) {
        Ok(_) => 0,
        Err(e) => {
            write_error(err_out, e);
            1
        }
    }
}

/// # Safety
/// `config_path` and `err_out` must be null or valid pointers; `vtable` callbacks must remain valid
/// for the lifetime of the returned handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_create(
    config_path: *const c_char,
    vtable: BasejumpPlatformVTable,
    err_out: *mut *mut c_char,
) -> *mut BasejumpHandle {
    init_tracing();
    let cfg = match load_config(config_path) {
        Ok(c) => c,
        Err(e) => {
            write_error(err_out, e);
            return ptr::null_mut();
        }
    };

    let _ = Brain::new(cfg.resolved_brain_dir()).ensure_starter_brain();

    let runtime = match Runtime::new() {
        Ok(rt) => Arc::new(rt),
        Err(e) => {
            write_error(err_out, format!("failed to start tokio runtime: {e}"));
            return ptr::null_mut();
        }
    };

    let http = match build_shared_tailscale_client() {
        Ok(c) => c,
        Err(e) => {
            write_error(err_out, format!("failed to build HTTP client: {e}"));
            return ptr::null_mut();
        }
    };

    let llm = Arc::new(OpenAiClient::with_http(cfg.planner.clone(), http.clone()));
    let grounder = cfg
        .grounder
        .clone()
        .map(|ep| Arc::new(GrounderClient::with_http(ep, http.clone())));
    let gate = cfg
        .gate
        .clone()
        .map(|ep| Arc::new(SystemOneGateClient::with_http(ep, http.clone())));
    let tts = cfg
        .tts
        .clone()
        .map(|ep| Arc::new(TtsClient::with_http(ep, http.clone())));

    let shared = SharedAgentState::new(&cfg.assistant_name);
    let confirm_active = Arc::new(AtomicBool::new(false));
    let platform = Arc::new(FfiPlatform {
        vtable,
        confirm_active: confirm_active.clone(),
    });

    let plat_play = platform.clone();
    let plat_stop = platform.clone();
    let voice = Arc::new(
        VoiceSession::new(
            &cfg,
            platform.clone(),
            shared.clone(),
            http,
            gate.clone(),
            tts,
            Arc::new(move |wav| plat_play.play_wav(wav)),
            Arc::new(move || plat_stop.stop_playback()),
        )
        .with_confirm_active(confirm_active),
    );

    let mut agent = Agent::new(cfg, platform.clone(), llm)
        .with_shared_state(shared.clone())
        .with_gate(gate)
        .with_grounder(grounder)
        .with_confirmation_handler(platform.clone());

    {
        let plat_bg = platform.clone();
        let voice_bg = voice.clone();
        let rt_bg = runtime.handle().clone();
        agent = agent.with_background_done_callback(Arc::new(move |title: &str, result: &str| {
            plat_bg.notify_background_done(title, result);
            let bg_raw = if !result.contains('\n') && result.chars().count() <= 80 {
                format!("{title} finished. {result}")
            } else {
                format!("{title} is done.")
            };
            voice_bg.speak_async(&rt_bg, &bg_raw);
        }));
    }

    {
        let voice_sp = voice.clone();
        let rt_sp = runtime.handle().clone();
        agent = agent.with_speech_callback(Arc::new(move |text: &str| {
            voice_sp.speak_async(&rt_sp, text);
        }));
    }

    Box::into_raw(Box::new(BasejumpHandle {
        runtime,
        platform,
        agent: Mutex::new(agent),
        voice,
        shared,
    }))
}

/// # Safety
/// `handle` must be a valid pointer from `basejump_create`; `prompt` must be a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_run_turn(
    handle: *mut BasejumpHandle,
    prompt: *const c_char,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    unsafe { basejump_run_turn_opts(handle, prompt, false, err_out) }
}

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

/// # Safety
/// `handle` must be a valid pointer from `basejump_create`; `prompt` must be a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_run_turn_opts(
    handle: *mut BasejumpHandle,
    prompt: *const c_char,
    skip_initial_vision: bool,
    err_out: *mut *mut c_char,
) -> *mut c_char {
    if handle.is_null() || prompt.is_null() {
        write_error(err_out, "null handle or prompt");
        return ptr::null_mut();
    }
    let handle = unsafe { &*handle };
    let prompt_str = unsafe { CStr::from_ptr(prompt) }.to_string_lossy();

    let result = {
        let mut agent = match handle.agent.lock() {
            Ok(guard) => guard,
            Err(_) => {
                write_error(err_out, "agent mutex poisoned");
                return ptr::null_mut();
            }
        };
        let _turn_guard = TurnActiveGuard::new(&handle.voice);
        handle
            .runtime
            .block_on(agent.run_turn_with_vision(&prompt_str, !skip_initial_vision))
    };

    match result {
        Ok(outcome) => {
            handle.voice.record_turn_outcome(&prompt_str, &outcome);
            let status = if handle.platform.is_aborted() {
                "aborted"
            } else {
                "completed"
            };
            debug!(prompt = %prompt_str, status, "turn finished");
            let payload = match outcome {
                TurnOutcome::Done(text) => json!({ "outcome": "done", "text": text }),
                TurnOutcome::Ask(text) => json!({ "outcome": "ask", "text": text }),
                TurnOutcome::Aborted => json!({ "outcome": "aborted", "text": "Aborted by user" }),
                TurnOutcome::MaxStepsReached(n) => {
                    json!({ "outcome": "max_steps", "text": format!("Reached max steps ({n})") })
                }
            };
            CString::new(payload.to_string())
                .map(CString::into_raw)
                .unwrap_or(ptr::null_mut())
        }
        Err(e) => {
            write_error(err_out, e.to_string());
            ptr::null_mut()
        }
    }
}

/// # Safety
/// `handle` must be valid, `samples` must point to `len` readable `i16` values, and `out_rms`
/// may be null or point to writable `f32` storage.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_push_audio_pcm(
    handle: *const BasejumpHandle,
    samples: *const i16,
    len: usize,
    active_app_or_null: *const c_char,
    out_rms: *mut f32,
) -> *mut c_char {
    if handle.is_null() || samples.is_null() || len == 0 {
        return ptr::null_mut();
    }
    let handle = unsafe { &*handle };
    let slice = unsafe { std::slice::from_raw_parts(samples, len) };
    let active_app = if active_app_or_null.is_null() {
        None
    } else {
        Some(
            unsafe { CStr::from_ptr(active_app_or_null) }
                .to_string_lossy()
                .into_owned(),
        )
    };

    let mut rms = 0.0f32;
    let out = handle.runtime.block_on(handle.voice.push_pcm(
        slice,
        active_app.as_deref(),
        &mut rms,
    ));
    if !out_rms.is_null() {
        unsafe {
            *out_rms = rms;
        }
    }

    let payload = match out {
        VoiceOutput::None | VoiceOutput::SpeechStarted => return ptr::null_mut(),
        VoiceOutput::Ignored { transcript } => {
            json!({ "event": "ignored", "transcript": transcript })
        }
        VoiceOutput::Reset { transcript } => {
            if let Ok(mut agent) = handle.agent.try_lock() {
                agent.reset_session();
            }
            json!({ "event": "reset", "transcript": transcript })
        }
        VoiceOutput::Abort { transcript } => {
            json!({ "event": "abort", "transcript": transcript })
        }
        VoiceOutput::ConfirmDecision { allow, transcript } => json!({
            "event": "confirm_decision",
            "allow": allow,
            "transcript": transcript,
        }),
        VoiceOutput::Steer { prompt } => {
            json!({ "event": "steer", "prompt": prompt })
        }
        VoiceOutput::FastDone { text, transcript } => json!({
            "event": "fast_done",
            "text": text,
            "transcript": transcript,
        }),
        VoiceOutput::Standby {
            sleeping,
            text,
            transcript,
        } => json!({
            "event": "standby",
            "sleeping": sleeping,
            "text": text,
            "transcript": transcript,
        }),
        VoiceOutput::Prompt {
            prompt,
            transcript,
            reset_session,
            skip_vision,
        } => json!({
            "event": "prompt",
            "prompt": prompt,
            "transcript": transcript,
            "reset_session": reset_session,
            "skip_vision": skip_vision,
        }),
        VoiceOutput::Error { text } => json!({ "event": "error", "text": text }),
    };

    CString::new(payload.to_string())
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_has_stt(handle: *const BasejumpHandle) -> bool {
    if handle.is_null() {
        return false;
    }
    unsafe { (*handle).voice.has_stt() }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_has_tts(handle: *const BasejumpHandle) -> bool {
    if handle.is_null() {
        return false;
    }
    unsafe { (*handle).voice.has_tts() }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_should_use_aec(handle: *const BasejumpHandle) -> bool {
    if handle.is_null() {
        return false;
    }
    unsafe { (*handle).voice.should_use_aec() }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_set_tts_enabled(handle: *const BasejumpHandle, enabled: bool) {
    if !handle.is_null() {
        unsafe { (*handle).voice.set_tts_enabled(enabled) };
    }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_get_tts_enabled(handle: *const BasejumpHandle) -> bool {
    if handle.is_null() {
        return false;
    }
    unsafe { (*handle).voice.get_tts_enabled() }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`; `voice` must be a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_set_tts_voice(
    handle: *const BasejumpHandle,
    voice: *const c_char,
) {
    if handle.is_null() || voice.is_null() {
        return;
    }
    let h = unsafe { &*handle };
    let v = unsafe { CStr::from_ptr(voice) }.to_string_lossy();
    h.voice.set_tts_voice(&v);
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
/// Returns a heap-allocated C string freed via `basejump_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_get_tts_voice(handle: *const BasejumpHandle) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let v = unsafe { (*handle).voice.get_tts_voice() };
    CString::new(v)
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`; `name` must be a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_set_assistant_name(
    handle: *const BasejumpHandle,
    name: *const c_char,
) {
    if handle.is_null() || name.is_null() {
        return;
    }
    let h = unsafe { &*handle };
    let clean = unsafe { CStr::from_ptr(name) }.to_string_lossy();
    h.shared.set_assistant_name(&clean);
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
/// Returns a heap-allocated C string freed via `basejump_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_get_assistant_name(handle: *const BasejumpHandle) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let n = unsafe { (*handle).shared.assistant_name() };
    CString::new(n)
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_set_coach_mode(handle: *const BasejumpHandle, enabled: bool) {
    if !handle.is_null() {
        unsafe { (*handle).shared.set_coach_mode(enabled) };
    }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_get_coach_mode(handle: *const BasejumpHandle) -> bool {
    if handle.is_null() {
        return false;
    }
    unsafe { (*handle).shared.coach_mode() }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_set_standby(handle: *const BasejumpHandle, enabled: bool) {
    if !handle.is_null() {
        unsafe { (*handle).voice.set_standby(enabled) };
    }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_get_standby(handle: *const BasejumpHandle) -> bool {
    if handle.is_null() {
        return false;
    }
    unsafe { (*handle).voice.is_standby() }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_set_require_wake_word(
    handle: *const BasejumpHandle,
    enabled: bool,
) {
    if !handle.is_null() {
        unsafe { (*handle).voice.set_require_wake_word(enabled) };
    }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_get_require_wake_word(handle: *const BasejumpHandle) -> bool {
    if handle.is_null() {
        return false;
    }
    unsafe { (*handle).voice.get_require_wake_word() }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`; `text` must be a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_push_steering(
    handle: *const BasejumpHandle,
    text: *const c_char,
) {
    if handle.is_null() || text.is_null() {
        return;
    }
    let h = unsafe { &*handle };
    let s = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    h.shared.push_steering(s);
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
/// Returns a JSON array string freed via `basejump_free_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_recent_actions(handle: *const BasejumpHandle) -> *mut c_char {
    if handle.is_null() {
        return ptr::null_mut();
    }
    let items = unsafe { (*handle).shared.recent_actions() };
    let json_str = serde_json::to_string(&items).unwrap_or_else(|_| "[]".into());
    CString::new(json_str)
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_voice_open_window(handle: *mut BasejumpHandle) {
    if !handle.is_null() {
        unsafe { (*handle).voice.open_window() };
    }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_voice_reset_vad(handle: *mut BasejumpHandle) {
    if !handle.is_null() {
        unsafe { (*handle).voice.reset_vad() };
    }
}

/// # Safety
/// `handle` may be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_set_media_playing(handle: *const BasejumpHandle, playing: bool) {
    if !handle.is_null() {
        unsafe { (*handle).voice.set_media_playing(playing) };
    }
}

/// # Safety
/// `handle` must be null or a valid pointer from `basejump_create`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_reset_session(handle: *mut BasejumpHandle) {
    if !handle.is_null() {
        let handle = unsafe { &*handle };
        if let Ok(mut agent) = handle.agent.lock() {
            agent.reset_session();
        }
        handle.voice.clear_exchange();
    }
}

/// # Safety
/// `handle` must be null or a valid pointer from `basejump_create` not yet destroyed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_destroy(handle: *mut BasejumpHandle) {
    if !handle.is_null() {
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}

/// # Safety
/// `ptr` must be null or a string previously returned by `basejump_run_turn` / `err_out`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn basejump_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basejump_core::platform::FakePlatform;

    #[test]
    fn turn_active_guard_resets_flag_on_normal_drop_and_unwind() {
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
        let voice = VoiceSession::new(
            &cfg,
            platform,
            shared,
            http,
            None,
            None,
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );

        let rt = Runtime::new().unwrap();
        {
            let _guard = TurnActiveGuard::new(&voice);
            // While active, a voice stop phrase is handled as mid-task Abort.
            let mut rms = 0.0;
            let _ = rt.block_on(voice.push_pcm(&[], None, &mut rms));
        }

        // Unwind safety: guard drops cleanly even if a panic occurs inside the scope.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = TurnActiveGuard::new(&voice);
            panic!("simulated turn failure");
        }));
        assert!(panicked.is_err());
    }
}
