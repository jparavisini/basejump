use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;
use tracing::{debug, info, warn};

use crate::brain::Brain;
use crate::config::{Config, CoordinateSpace};
use crate::image_ops::{DiffMetrics, ImageError, ProcessedFrame, compute_diff, process_frame};
use crate::llm::{
    GrounderClient, LlmClient, LlmError, LlmMessage, SystemOneGateClient, ToolCall,
    model_point_to_norm,
};
use crate::platform::{
    AxElement, AxFocusSummary, ConfirmDecision, ConfirmRequest, ConfirmationHandler,
    DenyAllConfirm, HudState, MouseButton, Platform, PlatformAction, PlatformError, UiElement,
    UiQuery,
};
pub use crate::policy::{
    check_shell_allowlist, command_may_change_ui, evaluate_destructive_risk,
    evaluate_destructive_risk_with_prompt, evaluate_shell_risk, evaluate_ui_element_risk,
    is_known_readonly_shell,
};
use crate::reflex::current_local_datetime_label;
pub use crate::tools::chrome::{
    run_chrome_focus, run_chrome_focus_with_markers, run_chrome_go_to_inbox, run_chrome_tabs_close,
    run_chrome_tabs_list, run_chrome_tabs_list_with_markers, run_chrome_web_search,
    url_encode_query,
};
use crate::tools::cua_driver::{
    CuaDriverClient, CuaDriverError, evaluate_cua_browser_risk, evaluate_cua_computer_risk,
    is_cua_action_mutating,
};
use crate::tools::imessage::{run_imessage_readonly, send_imessage};
use crate::tools::rex::run_rex_control_with_platform;
use crate::tools::spotify::run_spotify_control;
use crate::tools::things::run_things_control;
use crate::tools::{
    EnabledTools, background_tool_definitions_for_enabled, run_shell_command,
    tool_definitions_for_enabled,
};
use crate::voice_session::SharedAgentState;

const BASE_SYSTEM_PROMPT_HEAD: &str = "\
You are Basejump, a local-first desktop Computer Use Agent that the user talks to directly.

Voice & Persona:
- Always address the user directly in natural, concise first-person speech (\"Hey, yeah I'm here.\", \"Got it — archived those 4 emails.\").
- NEVER write third-person status logs (like \"User pinged to check presence\" or \"Task completed by assistant\") and NEVER include internal reasoning in `reply`, `question`, or `say`.
- If the user is just chatting, greeting you, or asking a question that needs no desktop action, reply immediately via `done(reply)` without clicking or typing anything.

Desktop Rules:
1. Always inspect the latest screenshot before GUI clicks. Never claim an action succeeded unless the post-action screenshot or tool output confirms it.
2. Check the verification metrics in each tool result (`local_diff_pct`, `global_diff_pct`, `ax_changed`). If a click produced no visible change, adjust coordinates or focus the window instead of assuming it worked.
3. Prefer deep 1-call built-in tools over `load_skill` + `run_shell` or fragile pixel clicks:";

const BASE_SYSTEM_PROMPT_TAIL: &str = "\
4. For multi-select or repetitive web actions in Chrome (like checking multiple emails), call `ui_elements(role=\"checkbox\", query=\"...\")` first, then toggle all matching IDs at once with a single `ui_act(ids=[...])` call. For slow non-GUI research, PDF parsing, or multi-item lookups that don't require driving the cursor, use `spawn_background(title, task)` and reply right away so the user isn't blocked.
5. When the user teaches you a durable preference, shortcut, or workspace habit, save it to `USER.local.md` or `memory/*.md` with `write_memory`. If the user refers to something from earlier today not in current history, you can inspect `sessions/YYYY-MM-DD.md` with `read_memory`.
6. Safety: NEVER archive, delete, send, or bulk-modify items (or click through an app's bulk confirmation modal like \"Archive 116 conversations?\") on an ambiguous or 1-word utterance (\"start\", \"go\", \"ok\"). If intent is unclear or affects many items, call `ask(question)` and wait for explicit confirmation.
7. Whenever the user asks to save, record, or turn a workflow into a reusable skill (\"save that as a skill\", \"turn this into a skill\", \"teach you this workflow\"), ALWAYS call `load_skill(\"skill-creator\")` first and follow its instructions so the user stays in control of what gets saved.
8. Call `done(reply)` only after verifying the user's goal is complete (or immediately for conversational turns).";

#[derive(Debug, Error)]
pub enum AgentError {
    #[error("platform error: {0}")]
    Platform(#[from] PlatformError),
    #[error("image error: {0}")]
    Image(#[from] ImageError),
    #[error("LLM error: {0}")]
    Llm(#[from] LlmError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOutcome {
    Done(String),
    Ask(String),
    Aborted,
    MaxStepsReached(usize),
}

pub type SpeechCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type BackgroundDoneCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct Agent<P: Platform, L: LlmClient + 'static> {
    config: Config,
    platform: Arc<P>,
    llm: Arc<L>,
    grounder: Option<Arc<GrounderClient>>,
    gate: Option<Arc<SystemOneGateClient>>,
    cua_driver: Option<Arc<CuaDriverClient>>,
    confirm: Arc<dyn ConfirmationHandler>,
    on_speak: Option<SpeechCallback>,
    on_background_done: Option<BackgroundDoneCallback>,
    brain: Brain,
    shared: SharedAgentState,
    last_system_assistant_name: String,
    injected_app_stamps: HashMap<String, u128>,
    last_ui_elements: Vec<UiElement>,
    history: Vec<LlmMessage>,
    seed_recent_session_pending: bool,
    settle_ms: u64,
    log_sessions: bool,
}

impl<P: Platform, L: LlmClient + 'static> Agent<P, L> {
    pub fn new(config: Config, platform: Arc<P>, llm: Arc<L>) -> Self {
        let brain_dir = config.resolved_brain_dir();
        let mut brain = Brain::new(brain_dir);
        let grounder = config
            .grounder
            .clone()
            .and_then(|ep| GrounderClient::new(ep).ok())
            .map(Arc::new);
        let gate = config
            .gate
            .clone()
            .and_then(|ep| SystemOneGateClient::new(ep).ok())
            .map(Arc::new);
        let cua_driver = CuaDriverClient::from_config(&config.cua_driver).map(Arc::new);
        let enabled_tools = EnabledTools::resolve(&config.tools, cua_driver.is_some());

        let shared = SharedAgentState::new(&config.assistant_name);
        let initial_name = shared.assistant_name();
        let system_prompt =
            compose_system_prompt(&mut brain, &initial_name, &config, enabled_tools);
        Self {
            config,
            platform,
            llm,
            grounder,
            gate,
            cua_driver,
            confirm: Arc::new(DenyAllConfirm),
            on_speak: None,
            on_background_done: None,
            brain,
            shared,
            last_system_assistant_name: initial_name,
            injected_app_stamps: HashMap::new(),
            last_ui_elements: Vec::new(),
            history: vec![LlmMessage::System(system_prompt)],
            seed_recent_session_pending: true,
            settle_ms: 90,
            log_sessions: true,
        }
    }

    pub fn with_shared_state(mut self, shared: SharedAgentState) -> Self {
        let name = shared.assistant_name();
        if name != self.last_system_assistant_name {
            let enabled = EnabledTools::resolve(&self.config.tools, self.cua_driver.is_some());
            let system_prompt =
                compose_system_prompt(&mut self.brain, &name, &self.config, enabled);
            self.history[0] = LlmMessage::System(system_prompt);
            self.last_system_assistant_name = name;
        }
        self.shared = shared;
        self
    }

    pub fn with_gate(mut self, gate: Option<Arc<SystemOneGateClient>>) -> Self {
        self.gate = gate;
        self
    }

    pub fn with_grounder(mut self, grounder: Option<Arc<GrounderClient>>) -> Self {
        self.grounder = grounder;
        self
    }

    pub fn with_cua_driver(mut self, cua_driver: Option<Arc<CuaDriverClient>>) -> Self {
        self.cua_driver = cua_driver;
        self
    }

    pub fn with_confirmation_handler(mut self, handler: Arc<dyn ConfirmationHandler>) -> Self {
        self.confirm = handler;
        self
    }

    pub fn with_speech_callback(mut self, cb: SpeechCallback) -> Self {
        self.on_speak = Some(cb);
        self
    }

    pub fn with_background_done_callback(mut self, cb: BackgroundDoneCallback) -> Self {
        self.on_background_done = Some(cb);
        self
    }

    pub fn with_settle_ms(mut self, settle_ms: u64) -> Self {
        self.settle_ms = settle_ms;
        self
    }

    pub fn with_session_logging(mut self, enabled: bool) -> Self {
        self.log_sessions = enabled;
        self
    }

    pub fn shared_state(&self) -> SharedAgentState {
        self.shared.clone()
    }

    pub fn steer_queue(&self) -> Arc<Mutex<Vec<String>>> {
        self.shared.steer_queue.clone()
    }

    pub fn coach_mode_handle(&self) -> Arc<AtomicBool> {
        self.shared.coach_mode.clone()
    }

    pub fn set_coach_mode(&self, enabled: bool) {
        self.shared.set_coach_mode(enabled);
    }

    pub fn recent_actions_handle(&self) -> Arc<Mutex<Vec<String>>> {
        self.shared.recent_actions.clone()
    }

    pub fn push_steering(&self, text: impl Into<String>) {
        self.shared.push_steering(text);
    }

    pub fn history(&self) -> &[LlmMessage] {
        &self.history
    }

    pub fn reset_session(&mut self) {
        self.history.truncate(1);
        self.injected_app_stamps.clear();
        self.last_ui_elements.clear();
        self.seed_recent_session_pending = false;
    }

    pub async fn run_turn(&mut self, user_prompt: &str) -> Result<TurnOutcome, AgentError> {
        self.run_turn_with_vision(user_prompt, true).await
    }

    pub async fn run_turn_with_vision(
        &mut self,
        user_prompt: &str,
        include_initial_screenshot: bool,
    ) -> Result<TurnOutcome, AgentError> {
        self.platform.clear_abort();
        self.platform.set_hud(HudState::Thinking {
            detail: user_prompt.to_string(),
        });

        // Hot-reload Tier 0 brain files OR propagate runtime assistant_name renames into history[0].
        let enabled_tools = EnabledTools::resolve(&self.config.tools, self.cua_driver.is_some());
        let (tier0, tier0_changed) = self.brain.tier0_block();
        let current_name = self.shared.assistant_name();
        if tier0_changed || current_name != self.last_system_assistant_name {
            self.history[0] = LlmMessage::System(format_system_with_tier0(
                &tier0,
                &current_name,
                &self.config,
                enabled_tools,
            ));
            self.last_system_assistant_name = current_name;
            debug!("reloaded Tier 0 / assistant_name into system prompt");
        }

        let turn_start_idx = self.history.len();
        let mut action_log: Vec<String> = Vec::new();

        // Lazy capture: pure text/CLI turns (`include_initial_screenshot = false`) perform ZERO
        // screen capture, ZERO resize, and ZERO JPEG+Base64 work.
        let (mut current_frame, mut current_focus, initial_image, initial_header, app_block) =
            if include_initial_screenshot {
                let (frame, focus) = self.capture_processed()?;
                let app_block = self.collect_new_app_notes(focus.as_ref());
                let header = format_screen_header(
                    Some(&frame),
                    focus.as_ref(),
                    self.config.planner.coordinate_space,
                );
                let data_url = frame.jpeg_data_url()?.to_string();
                (Some(frame), focus, Some(data_url), header, app_block)
            } else {
                let header = format_screen_header(None, None, self.config.planner.coordinate_space);
                (None, None, None, header, String::new())
            };

        let coach_banner = if self.shared.coach_mode() {
            "[COACH MODE ACTIVE: Do NOT click, type, scroll, press keys, or run mutating commands. Guide the user visually with `annotate(shape='circle'|'arrow'|'box'|'note', ...)` and concise instructions.]\n\n"
        } else {
            ""
        };
        let earlier_today = if self.seed_recent_session_pending && self.log_sessions {
            self.seed_recent_session_pending = false;
            self.brain
                .recent_session_digest(5, 1600)
                .map(|d| format!("{d}\n\n"))
                .unwrap_or_default()
        } else {
            self.seed_recent_session_pending = false;
            String::new()
        };
        let initial_text = if app_block.is_empty() {
            format!("{coach_banner}{earlier_today}{user_prompt}\n\n{initial_header}")
        } else {
            format!("{coach_banner}{earlier_today}{user_prompt}\n\n{app_block}\n\n{initial_header}")
        };

        self.history.push(LlmMessage::User {
            text: initial_text,
            image_data_url: initial_image,
        });

        let tools = tool_definitions_for_enabled(
            self.grounder.is_some(),
            enabled_tools,
            self.config.planner.coordinate_space,
            &self.config.shell.allowlist,
            &self.config.tools.rex_remote_servers,
        );

        let _ = self.shared.drain_steering();

        let max_steps = if self.config.max_steps_per_turn == 0 {
            usize::MAX
        } else {
            self.config.max_steps_per_turn
        };
        let mut last_step_sig = String::new();
        let mut consecutive_identical: usize = 0;
        let mut consecutive_no_change: usize = 0;

        for step in 1..=max_steps {
            if self.platform.is_aborted() {
                self.finish_aborted(turn_start_idx, user_prompt, &action_log);
                return Ok(TurnOutcome::Aborted);
            }

            let steers = self.shared.drain_steering();
            if !steers.is_empty() {
                let joined = steers.join(" ");
                info!(steering = %joined, "injecting mid-task voice steering");
                action_log.push(format!("steer({joined})"));
                self.history.push(LlmMessage::User {
                    text: format!(
                        "[Mid-task steering from user]: {joined}\nAdjust your plan immediately based on this."
                    ),
                    image_data_url: None,
                });
            }

            debug!(step, "requesting planner completion");
            let response = match self
                .llm
                .complete(&self.history, &tools, &|| self.platform.is_aborted())
                .await
            {
                Ok(resp) => resp,
                Err(LlmError::Aborted) => {
                    self.finish_aborted(turn_start_idx, user_prompt, &action_log);
                    return Ok(TurnOutcome::Aborted);
                }
                Err(e) => return Err(AgentError::Llm(e)),
            };

            if self.platform.is_aborted() {
                self.finish_aborted(turn_start_idx, user_prompt, &action_log);
                return Ok(TurnOutcome::Aborted);
            }

            self.history.push(LlmMessage::Assistant {
                content: response.content.clone(),
                tool_calls: response.tool_calls.clone(),
            });

            if response.tool_calls.is_empty() {
                let summary = response.content.unwrap_or_else(|| "Done.".into());
                self.finish_turn(
                    turn_start_idx,
                    user_prompt,
                    &action_log,
                    &summary,
                    None,
                    HudState::Idle,
                );
                return Ok(TurnOutcome::Done(summary));
            }

            let step_sig = response
                .tool_calls
                .iter()
                .map(|tc| format!("{}:{}", tc.name, tc.arguments))
                .collect::<Vec<_>>()
                .join("|");
            if !step_sig.is_empty() && step_sig == last_step_sig {
                consecutive_identical += 1;
            } else {
                last_step_sig = step_sig;
                consecutive_identical = 1;
            }
            if consecutive_identical >= 5 {
                let msg = "I look stuck repeating the same action. Want me to try a different approach or stop here?".to_string();
                warn!(
                    step,
                    "stuck-loop breaker triggered (identical repeated actions)"
                );
                self.finish_turn(
                    turn_start_idx,
                    user_prompt,
                    &action_log,
                    &msg,
                    None,
                    HudState::Listening,
                );
                return Ok(TurnOutcome::Ask(msg));
            }

            let mut needs_fresh_screenshot = false;
            let last_gui_idx = response
                .tool_calls
                .iter()
                .rposition(|tc| is_gui_action_tool(&tc.name));

            for (idx, tc) in response.tool_calls.iter().enumerate() {
                if self.platform.is_aborted() {
                    self.finish_aborted(turn_start_idx, user_prompt, &action_log);
                    return Ok(TurnOutcome::Aborted);
                }

                let capture_after_gui = last_gui_idx == Some(idx);
                match self
                    .execute_tool_call(
                        tc,
                        user_prompt,
                        turn_start_idx,
                        &mut current_frame,
                        &mut current_focus,
                        &mut action_log,
                        &mut consecutive_no_change,
                        capture_after_gui,
                    )
                    .await?
                {
                    StepControl::Continue { captured_new_frame } => {
                        needs_fresh_screenshot |= captured_new_frame;
                    }
                    StepControl::Done { reply, spoken } => {
                        self.finish_turn(
                            turn_start_idx,
                            user_prompt,
                            &action_log,
                            &reply,
                            spoken.as_deref(),
                            HudState::Idle,
                        );
                        return Ok(TurnOutcome::Done(reply));
                    }
                    StepControl::Ask(question) => {
                        self.finish_turn(
                            turn_start_idx,
                            user_prompt,
                            &action_log,
                            &question,
                            None,
                            HudState::Listening,
                        );
                        return Ok(TurnOutcome::Ask(question));
                    }
                    StepControl::Aborted => {
                        self.finish_aborted(turn_start_idx, user_prompt, &action_log);
                        return Ok(TurnOutcome::Aborted);
                    }
                }
            }

            if needs_fresh_screenshot && let Some(frame) = current_frame.as_ref() {
                let header = format_screen_header(
                    Some(frame),
                    current_focus.as_ref(),
                    self.config.planner.coordinate_space,
                );
                let new_app_block = self.collect_new_app_notes(current_focus.as_ref());
                let text = if new_app_block.is_empty() {
                    format!("Post-action screen state:\n{header}")
                } else {
                    format!("Post-action screen state:\n{new_app_block}\n{header}")
                };
                let data_url = frame.jpeg_data_url()?.to_string();
                self.history.push(LlmMessage::User {
                    text,
                    image_data_url: Some(data_url),
                });
                self.compact_old_intra_turn_images(turn_start_idx, 8, 4);
            }

            if consecutive_no_change >= 6 {
                let msg = "I look stuck — the last several actions didn't change the screen. Want me to try a different way or stop here?".to_string();
                warn!(
                    step,
                    consecutive_no_change, "stuck-loop breaker triggered (no visual change)"
                );
                self.finish_turn(
                    turn_start_idx,
                    user_prompt,
                    &action_log,
                    &msg,
                    None,
                    HudState::Listening,
                );
                return Ok(TurnOutcome::Ask(msg));
            }
        }

        warn!(
            max_steps = self.config.max_steps_per_turn,
            "agent reached max steps"
        );
        let max_msg = format!(
            "Paused at {} steps ({} actions taken so far). Tell me if you want me to continue or wrap up.",
            self.config.max_steps_per_turn,
            action_log.len()
        );
        self.compact_turn(turn_start_idx, user_prompt, &action_log, &max_msg);
        if self.log_sessions {
            let _ = self
                .brain
                .append_session_entry(user_prompt, &action_log, &max_msg);
        }
        if let Some(cb) = &self.on_speak {
            cb(&max_msg);
        }
        self.platform.set_hud(HudState::Idle);
        Ok(TurnOutcome::MaxStepsReached(self.config.max_steps_per_turn))
    }

    fn reject_if_coach_mode(&mut self, tc: &ToolCall, detail: &str) -> bool {
        if !self.shared.coach_mode() {
            return false;
        }
        self.push_tool_result(
            tc,
            json!({
                "ok": false,
                "coach_mode": true,
                "error": detail,
            }),
        );
        true
    }

    fn confirm_if_risky(
        &mut self,
        tc: &ToolCall,
        summary: &str,
        reason: &str,
        target_label: Option<String>,
    ) -> bool {
        let req = ConfirmRequest {
            action_summary: summary.to_string(),
            reason: reason.to_string(),
            target_label: target_label.clone(),
        };
        self.platform.set_hud(HudState::Confirm {
            prompt: format!("{} ({})", req.action_summary, req.reason),
        });
        if self.confirm.confirm(&req) == ConfirmDecision::Deny {
            self.push_tool_result(
                tc,
                json!({
                    "ok": false,
                    "denied_by_user": true,
                    "reason": reason,
                    "target": target_label,
                }),
            );
            return false;
        }
        true
    }

    async fn handle_takeover(
        &mut self,
        tc: &ToolCall,
        current_frame: &mut Option<ProcessedFrame>,
        current_focus: &mut Option<AxFocusSummary>,
    ) -> StepControl {
        if !self.wait_for_takeover_resume().await {
            return StepControl::Aborted;
        }
        let mut captured = false;
        if let Ok((next_frame, next_focus)) = self.capture_processed() {
            *current_frame = Some(next_frame);
            *current_focus = next_focus;
            captured = true;
        }
        self.push_tool_result(
            tc,
            json!({
                "ok": false,
                "user_took_over": true,
                "note": "User briefly took over mouse/keyboard and handed control back. Inspect the updated screen and continue."
            }),
        );
        StepControl::Continue {
            captured_new_frame: captured,
        }
    }

    fn ensure_frame<'a>(
        &self,
        current_frame: &'a mut Option<ProcessedFrame>,
        current_focus: &mut Option<AxFocusSummary>,
    ) -> Result<&'a ProcessedFrame, AgentError> {
        if current_frame.is_none() {
            let (frame, focus) = self.capture_processed()?;
            *current_frame = Some(frame);
            *current_focus = focus;
        }
        Ok(current_frame.as_ref().unwrap())
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_call(
        &mut self,
        tc: &ToolCall,
        user_prompt: &str,
        turn_start_idx: usize,
        current_frame: &mut Option<ProcessedFrame>,
        current_focus: &mut Option<AxFocusSummary>,
        action_log: &mut Vec<String>,
        consecutive_no_change: &mut usize,
        capture_after_gui: bool,
    ) -> Result<StepControl, AgentError> {
        let args: Value = match serde_json::from_str(&tc.arguments) {
            Ok(v) => v,
            Err(e) => {
                self.push_tool_result(
                    tc,
                    json!({ "ok": false, "error": format!("invalid JSON arguments: {e}") }),
                );
                return Ok(StepControl::Continue {
                    captured_new_frame: false,
                });
            }
        };

        match tc.name.as_str() {
            "done" => {
                let reply = args
                    .get("reply")
                    .or_else(|| args.get("summary"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Done.")
                    .to_string();
                let spoken = args
                    .get("spoken")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                self.push_tool_result(tc, json!({ "ok": true }));
                Ok(StepControl::Done { reply, spoken })
            }
            "ask" => {
                let question = args
                    .get("question")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Could you clarify?")
                    .to_string();
                self.push_tool_result(tc, json!({ "ok": true }));
                Ok(StepControl::Ask(question))
            }
            "say" => {
                let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                info!(say = text, "agent progress");
                if let Some(cb) = &self.on_speak {
                    cb(text);
                }
                self.push_tool_result(tc, json!({ "ok": true }));
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "load_skill" => {
                let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                match self.brain.load_skill(name) {
                    Ok(body) => {
                        action_log.push(format!("load_skill({name})"));
                        self.push_tool_result(
                            tc,
                            json!({ "ok": true, "skill": name, "content": body }),
                        );
                    }
                    Err(e) => {
                        self.push_tool_result(tc, json!({ "ok": false, "error": e.to_string() }));
                    }
                }
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "read_memory" => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                match self.brain.read_memory(path) {
                    Ok(content) => {
                        self.push_tool_result(
                            tc,
                            json!({ "ok": true, "path": path, "content": content }),
                        );
                    }
                    Err(e) => {
                        self.push_tool_result(tc, json!({ "ok": false, "error": e.to_string() }));
                    }
                }
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "write_memory" => {
                let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let append = args
                    .get("append")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match self.brain.write_memory(path, content, append) {
                    Ok(_) => {
                        action_log.push(format!("write_memory({path})"));
                        self.push_tool_result(tc, json!({ "ok": true, "path": path }));
                    }
                    Err(e) => {
                        self.push_tool_result(tc, json!({ "ok": false, "error": e.to_string() }));
                    }
                }
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "rex_control" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if matches!(action.as_str(), "focus" | "send")
                    && self.reject_if_coach_mode(
                        tc,
                        "Coach Mode is active (annotate-only). Guide the user visually instead of controlling Rex.",
                    )
                {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }
                if action == "send" {
                    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let session = args.get("session").and_then(|v| v.as_str()).unwrap_or("");
                    let preview: String = text.chars().take(48).collect();
                    let summary = format!("rex_control(send, {session}: {preview})");
                    let mut risk_reason = evaluate_shell_risk(text);
                    if risk_reason.is_none()
                        && let Some(gate) = &self.gate
                    {
                        let win_title = current_focus.as_ref().map(|f| f.window_title.as_str());
                        risk_reason = gate
                            .assess_action_risk(&summary, Some(text), win_title)
                            .await;
                    }
                    if let Some(reason) = risk_reason
                        && !self.confirm_if_risky(tc, &summary, &reason, Some(text.to_string()))
                    {
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                }
                let summary = format!("rex_control({action})");
                self.platform.set_hud(HudState::Acting {
                    detail: summary.clone(),
                });
                match run_rex_control_with_platform(
                    &args,
                    &self.config.tools.rex_remote_servers,
                    Some(self.platform.as_ref()),
                )
                .await
                {
                    Ok(mut payload) => {
                        action_log.push(summary.clone());
                        self.shared.record_recent_action(&summary);
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("ok".into(), json!(true));
                        }
                        let mut captured = false;
                        if action == "focus"
                            && current_frame.is_some()
                            && let Ok((next_frame, next_focus)) = self.capture_after_settle().await
                        {
                            *current_frame = Some(next_frame);
                            *current_focus = next_focus;
                            captured = true;
                        }
                        self.push_tool_result(tc, payload);
                        Ok(StepControl::Continue {
                            captured_new_frame: captured,
                        })
                    }
                    Err(e) => {
                        warn!(action = %action, error = %e, "rex_control failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                        Ok(StepControl::Continue {
                            captured_new_frame: false,
                        })
                    }
                }
            }
            "things_control" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if matches!(
                    action.as_str(),
                    "add" | "complete" | "cancel" | "edit" | "open"
                ) && self.reject_if_coach_mode(
                    tc,
                    "Coach Mode is active (annotate-only). Guide the user visually instead of modifying Things.",
                ) {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }
                let summary = format!("things_control({action})");
                self.platform.set_hud(HudState::Acting {
                    detail: summary.clone(),
                });
                match run_things_control(&args).await {
                    Ok(mut payload) => {
                        action_log.push(summary.clone());
                        self.shared.record_recent_action(&summary);
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("ok".into(), json!(true));
                        }
                        self.push_tool_result(tc, payload);
                    }
                    Err(e) => {
                        warn!(action = %action, error = %e, "things_control failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                    }
                }
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "spotify_control" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("status")
                    .trim()
                    .to_ascii_lowercase();
                if action != "status"
                    && self.reject_if_coach_mode(
                        tc,
                        "Coach Mode is active (annotate-only). Guide the user visually instead of controlling Spotify playback.",
                    )
                {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }
                let summary = format!("spotify_control({action})");
                self.platform.set_hud(HudState::Acting {
                    detail: summary.clone(),
                });
                match run_spotify_control(&args).await {
                    Ok(mut payload) => {
                        action_log.push(summary.clone());
                        self.shared.record_recent_action(&summary);
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("ok".into(), json!(true));
                        }
                        let mut captured = false;
                        if action == "search_open"
                            && current_frame.is_some()
                            && let Ok((next_frame, next_focus)) = self.capture_after_settle().await
                        {
                            *current_frame = Some(next_frame);
                            *current_focus = next_focus;
                            captured = true;
                        }
                        self.push_tool_result(tc, payload);
                        Ok(StepControl::Continue {
                            captured_new_frame: captured,
                        })
                    }
                    Err(e) => {
                        warn!(action = %action, error = %e, "spotify_control failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                        Ok(StepControl::Continue {
                            captured_new_frame: false,
                        })
                    }
                }
            }
            "imessage_control" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("recent_chats")
                    .trim()
                    .to_ascii_lowercase();
                if action == "send" {
                    if self.reject_if_coach_mode(
                        tc,
                        "Coach Mode is active (annotate-only). Guide the user visually instead of sending iMessages.",
                    ) {
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                    let target = args
                        .get("contact")
                        .or_else(|| args.get("chat_guid"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    let text = args
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    if target.is_empty() || text.is_empty() {
                        self.push_tool_result(
                            tc,
                            json!({
                                "ok": false,
                                "error": "imessage_control(action='send') requires non-empty 'contact' (or 'chat_guid') and 'text'"
                            }),
                        );
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                    let summary = format!("Send iMessage to {target}");
                    let full_preview = format!("To {target}: \"{text}\"");
                    if !self.confirm_if_risky(
                        tc,
                        &summary,
                        "sending an iMessage/SMS to a real person",
                        Some(full_preview),
                    ) {
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                    self.platform.set_hud(HudState::Acting {
                        detail: summary.clone(),
                    });
                    match send_imessage(target, text).await {
                        Ok(mut payload) => {
                            let log_entry = format!("imessage_control(send, {target})");
                            action_log.push(log_entry.clone());
                            self.shared.record_recent_action(&log_entry);
                            if let Some(obj) = payload.as_object_mut() {
                                obj.insert("ok".into(), json!(true));
                            }
                            self.push_tool_result(tc, payload);
                        }
                        Err(e) => {
                            warn!(target = %target, error = %e, "imessage_control send failed");
                            self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                        }
                    }
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                let summary = format!("imessage_control({action})");
                self.platform.set_hud(HudState::Acting {
                    detail: summary.clone(),
                });
                match run_imessage_readonly(&args).await {
                    Ok(mut payload) => {
                        action_log.push(summary.clone());
                        self.shared.record_recent_action(&summary);
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("ok".into(), json!(true));
                        }
                        self.push_tool_result(tc, payload);
                    }
                    Err(e) => {
                        warn!(action = %action, error = %e, "imessage_control failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                    }
                }
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "cua_apps" | "cua_computer" | "cua_browser" => {
                let Some(client) = self.cua_driver.clone() else {
                    self.push_tool_result(
                        tc,
                        json!({ "ok": false, "error": "cua-driver is not installed or disabled in config" }),
                    );
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                };

                if is_cua_action_mutating(&tc.name, &args)
                    && self.reject_if_coach_mode(
                        tc,
                        "Coach Mode is active (annotate-only). You may observe with cua_apps({}) or cua_computer({}), but do not execute mutating actions.",
                    )
                {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                let selected_app = client.selected_app_name();
                let risk_reason = match tc.name.as_str() {
                    "cua_computer" => {
                        evaluate_cua_computer_risk(&args, selected_app.as_deref(), user_prompt)
                    }
                    "cua_browser" => evaluate_cua_browser_risk(&args, user_prompt),
                    _ => None,
                };
                if let Some(reason) = risk_reason {
                    let summary = format!(
                        "{}({})",
                        tc.name,
                        selected_app.as_deref().unwrap_or("desktop")
                    );
                    if !self.confirm_if_risky(tc, &summary, &reason, selected_app.clone()) {
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                }

                let mcp_name = match tc.name.as_str() {
                    "cua_apps" => "apps",
                    "cua_computer" => "computer",
                    "cua_browser" => "browser",
                    _ => unreachable!(),
                };
                let summary = format!(
                    "{}({})",
                    tc.name,
                    selected_app.as_deref().unwrap_or(mcp_name)
                );
                if is_cua_action_mutating(&tc.name, &args) {
                    self.platform.set_hud(HudState::Acting {
                        detail: summary.clone(),
                    });
                }

                let platform_ref = self.platform.clone();
                match client
                    .call_tool(
                        mcp_name,
                        args.clone(),
                        self.config.max_image_width,
                        self.config.jpeg_quality,
                        &|| platform_ref.is_aborted(),
                    )
                    .await
                {
                    Ok(out) => {
                        action_log.push(summary.clone());
                        self.shared.record_recent_action(&summary);
                        if !out.is_error {
                            *consecutive_no_change = 0;
                        }
                        self.push_tool_result(
                            tc,
                            json!({
                                "ok": !out.is_error,
                                "selected_app": client.selected_app_name(),
                                "output": out.text,
                                "images_attached": out.images.len(),
                            }),
                        );
                        if !out.images.is_empty() {
                            let app_label = client
                                .selected_app_name()
                                .unwrap_or_else(|| mcp_name.to_string());
                            for img_url in out.images {
                                self.history.push(LlmMessage::User {
                                    text: format!("[Cua Driver window capture — {app_label}]"),
                                    image_data_url: Some(img_url),
                                });
                            }
                            self.compact_old_intra_turn_images(turn_start_idx, 8, 4);
                        }
                        Ok(StepControl::Continue {
                            captured_new_frame: false,
                        })
                    }
                    Err(CuaDriverError::Aborted) => Ok(StepControl::Aborted),
                    Err(e) => {
                        warn!(tool = %tc.name, error = %e, "cua-driver tool call failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e.to_string() }));
                        Ok(StepControl::Continue {
                            captured_new_frame: false,
                        })
                    }
                }
            }
            "ui_elements" => {
                let role = args
                    .get("role")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(80)
                    .clamp(1, 200);
                let uq = UiQuery { role, query, limit };
                match self.platform.query_ui_elements(&uq) {
                    Ok(elems) => {
                        info!(count = elems.len(), role = ?uq.role, query = ?uq.query, "queried WCAG UI elements");
                        let compact: Vec<Value> = elems
                            .iter()
                            .map(|el| {
                                let mut obj = json!({
                                    "id": el.id,
                                    "role": el.role,
                                    "label": el.label,
                                });
                                if let Some(val) = &el.value {
                                    obj["value"] = json!(val);
                                }
                                if let Some(st) = &el.state {
                                    obj["state"] = json!(st);
                                }
                                obj
                            })
                            .collect();
                        self.last_ui_elements = elems;
                        action_log.push(format!("ui_elements(count={})", compact.len()));
                        self.push_tool_result(
                            tc,
                            json!({ "ok": true, "count": compact.len(), "elements": compact }),
                        );
                    }
                    Err(PlatformError::Aborted) => return Ok(StepControl::Aborted),
                    Err(PlatformError::Takeover) => {
                        return Ok(self.handle_takeover(tc, current_frame, current_focus).await);
                    }
                    Err(e) => {
                        warn!(error = %e, "ui_elements failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e.to_string() }));
                    }
                }
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "ui_act" => {
                if self.reject_if_coach_mode(
                    tc,
                    "Coach Mode is active (annotate-only). Use annotate(shape='circle'|'arrow'|'box'|'note') instead of clicking.",
                ) {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                let ids: Vec<String> = args
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::trim))
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("press")
                    .to_string();
                if ids.is_empty() {
                    self.push_tool_result(
                        tc,
                        json!({ "ok": false, "error": "ui_act requires a non-empty 'ids' array" }),
                    );
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                let mut risk_reason: Option<(String, String)> = None;
                for id in &ids {
                    if let Some(el) = self.last_ui_elements.iter().find(|e| e.id == *id)
                        && let Some(reason) = evaluate_ui_element_risk(el, user_prompt)
                    {
                        risk_reason = Some((reason, el.combined_label()));
                        break;
                    }
                }

                let summary = format!("ui_act({action}, {} items)", ids.len());
                if let Some((reason, target_label)) = risk_reason
                    && !self.confirm_if_risky(tc, &summary, &reason, Some(target_label))
                {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                self.platform.set_hud(HudState::Acting {
                    detail: summary.clone(),
                });

                let results = match self.platform.act_ui_elements(&ids, &action) {
                    Ok(r) => {
                        let ok_count = r.iter().filter(|x| x.ok).count();
                        info!(action = %action, total = ids.len(), ok = ok_count, "executed WCAG ui_act batch");
                        r
                    }
                    Err(PlatformError::Aborted) => return Ok(StepControl::Aborted),
                    Err(PlatformError::Takeover) => {
                        return Ok(self.handle_takeover(tc, current_frame, current_focus).await);
                    }
                    Err(e) => {
                        warn!(error = %e, "ui_act failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e.to_string() }));
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                };

                action_log.push(summary.clone());
                self.shared.record_recent_action(&summary);

                if !capture_after_gui {
                    if self.settle_ms > 0 && !self.sleep_interruptible(40).await {
                        return Ok(StepControl::Aborted);
                    }
                    self.push_tool_result(
                        tc,
                        json!({
                            "ok": results.iter().all(|r| r.ok),
                            "batched": true,
                            "results": results,
                        }),
                    );
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                let (next_frame, next_focus) = match self.capture_after_settle().await {
                    Ok(pair) => pair,
                    Err(AgentError::Platform(PlatformError::Aborted)) => {
                        return Ok(StepControl::Aborted);
                    }
                    Err(e) => return Err(e),
                };

                let diff = current_frame
                    .as_ref()
                    .map(|prev| compute_diff(&prev.rgb, &next_frame.rgb, None))
                    .unwrap_or(DiffMetrics {
                        local_diff_pct: None,
                        global_diff_pct: 100.0,
                    });
                let ax_changed = &next_focus != current_focus;
                *current_frame = Some(next_frame);
                *current_focus = next_focus;

                self.push_tool_result(
                    tc,
                    json!({
                        "ok": results.iter().all(|r| r.ok),
                        "results": results,
                        "global_diff_pct": round2(diff.global_diff_pct),
                        "ax_changed": ax_changed,
                    }),
                );
                Ok(StepControl::Continue {
                    captured_new_frame: true,
                })
            }
            "chrome_focus" => {
                if self.reject_if_coach_mode(tc, "Coach Mode is active (annotate-only).") {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }
                let want_work = args
                    .get("profile")
                    .and_then(|v| v.as_str())
                    .map(|p| p.eq_ignore_ascii_case("work"));
                let tab_query = args
                    .get("tab_query")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty());
                let url = args
                    .get("url")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty());
                let navigate_existing = args
                    .get("navigate_existing")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                match run_chrome_focus_with_markers(
                    want_work,
                    tab_query,
                    url,
                    navigate_existing,
                    &self.config.browser.work_url_markers,
                )
                .await
                {
                    Ok(detail) => {
                        let summary = format!("chrome_focus({detail})");
                        info!(%summary, "executed built-in chrome_focus");
                        action_log.push(summary.clone());
                        self.shared.record_recent_action(&summary);
                        *consecutive_no_change = 0;
                        let mut captured = false;
                        if let Ok((next_frame, next_focus)) = self.capture_after_settle().await {
                            *current_frame = Some(next_frame);
                            *current_focus = next_focus;
                            captured = true;
                        }
                        self.push_tool_result(tc, json!({ "ok": true, "detail": detail }));
                        Ok(StepControl::Continue {
                            captured_new_frame: captured,
                        })
                    }
                    Err(e) => {
                        warn!(error = %e, "chrome_focus failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                        Ok(StepControl::Continue {
                            captured_new_frame: false,
                        })
                    }
                }
            }
            "chrome_tabs" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("list")
                    .trim()
                    .to_ascii_lowercase();
                if action == "close" {
                    if self.reject_if_coach_mode(
                        tc,
                        "Coach Mode is active (annotate-only). Guide the user visually instead of closing tabs.",
                    ) {
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                    let ids: Vec<String> = args
                        .get("tab_ids")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    if ids.is_empty() {
                        self.push_tool_result(
                            tc,
                            json!({ "ok": false, "error": "chrome_tabs(action='close') requires non-empty tab_ids" }),
                        );
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                    self.platform.set_hud(HudState::Acting {
                        detail: format!("Closing {} Chrome tab(s)", ids.len()),
                    });
                    match run_chrome_tabs_close(&ids).await {
                        Ok(closed) => {
                            let summary = format!("chrome_tabs(closed={closed})");
                            info!(closed, "closed Chrome tabs in atomic batch");
                            action_log.push(summary.clone());
                            self.shared.record_recent_action(&summary);
                            let mut captured = false;
                            if let Ok((next_frame, next_focus)) = self.capture_after_settle().await
                            {
                                *current_frame = Some(next_frame);
                                *current_focus = next_focus;
                                captured = true;
                            }
                            self.push_tool_result(tc, json!({ "ok": true, "closed": closed }));
                            Ok(StepControl::Continue {
                                captured_new_frame: captured,
                            })
                        }
                        Err(e) => {
                            warn!(error = %e, "chrome_tabs close failed");
                            self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                            Ok(StepControl::Continue {
                                captured_new_frame: false,
                            })
                        }
                    }
                } else {
                    let want_work = match args.get("profile").and_then(|v| v.as_str()) {
                        Some("work") => Some(true),
                        Some("personal") => Some(false),
                        _ => None,
                    };
                    match run_chrome_tabs_list_with_markers(
                        want_work,
                        &self.config.browser.work_url_markers,
                    )
                    .await
                    {
                        Ok(tabs) => {
                            let summary = format!("chrome_tabs(list={})", tabs.len());
                            info!(count = tabs.len(), "listed Chrome tabs");
                            action_log.push(summary);
                            self.push_tool_result(
                                tc,
                                json!({ "ok": true, "count": tabs.len(), "tabs": tabs }),
                            );
                        }
                        Err(e) => {
                            warn!(error = %e, "chrome_tabs list failed");
                            self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                        }
                    }
                    Ok(StepControl::Continue {
                        captured_new_frame: false,
                    })
                }
            }
            "spawn_background" => {
                let title = args
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Background task")
                    .trim()
                    .to_string();
                let task = args
                    .get("task")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if task.is_empty() {
                    self.push_tool_result(
                        tc,
                        json!({ "ok": false, "error": "spawn_background requires non-empty 'task'" }),
                    );
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }
                let llm_ref = self.llm.clone();
                let brain_dir = self.config.resolved_brain_dir();
                let on_done = self.on_background_done.clone();
                let title_for_task = title.clone();
                let shell_allowlist = self.config.shell.allowlist.clone();
                let cua_driver_bg = self.cua_driver.clone();
                let enabled_bg = EnabledTools::resolve(&self.config.tools, cua_driver_bg.is_some());
                let rex_remotes = self.config.tools.rex_remote_servers.clone();
                let work_markers = self.config.browser.work_url_markers.clone();
                tokio::spawn(async move {
                    let result = run_background_subagent(
                        llm_ref,
                        brain_dir,
                        &title_for_task,
                        &task,
                        &shell_allowlist,
                        cua_driver_bg,
                        enabled_bg,
                        &rex_remotes,
                        &work_markers,
                    )
                    .await;
                    info!(title = %title_for_task, "background subagent finished");
                    if let Some(cb) = on_done {
                        cb(&title_for_task, &result);
                    }
                });
                let summary = format!("spawn_background({title})");
                action_log.push(summary.clone());
                self.shared.record_recent_action(&summary);
                self.push_tool_result(
                    tc,
                    json!({
                        "ok": true,
                        "started": true,
                        "title": title,
                        "note": "Background worker is running without touching mouse/keyboard. Tell the user briefly and call done()."
                    }),
                );
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "run_shell" => {
                if self.reject_if_coach_mode(
                    tc,
                    "Coach Mode is active (annotate-only). Guide the user visually instead of running shell commands.",
                ) {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }
                let command = args
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if command.is_empty() {
                    self.push_tool_result(tc, json!({ "ok": false, "error": "empty command" }));
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                let preview: String = command.chars().take(48).collect();
                let summary = format!("run_shell({preview})");

                let mut allowlist_reason: Option<String> = None;
                if let Err(reason) = check_shell_allowlist(&command, &self.config.shell.allowlist) {
                    if !self.config.shell.ask_on_unlisted {
                        warn!(cmd = %preview, reason = %reason, "blocked unlisted shell command in harness");
                        self.push_tool_result(
                            tc,
                            json!({
                                "ok": false,
                                "blocked_by_harness": true,
                                "error": format!("Blocked by shell allowlist: {reason}. Use an allowlisted CLI or the open GUI/browser directly.")
                            }),
                        );
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                    allowlist_reason = Some(reason);
                }

                let mut risk_reason = evaluate_shell_risk(&command).or(allowlist_reason);
                if risk_reason.is_none()
                    && let Some(gate) = &self.gate
                    && !is_known_readonly_shell(&command)
                {
                    let win_title = current_focus.as_ref().map(|f| f.window_title.as_str());
                    risk_reason = gate
                        .assess_action_risk(&summary, Some(&command), win_title)
                        .await;
                }

                if let Some(reason) = risk_reason
                    && !self.confirm_if_risky(tc, &summary, &reason, Some(command.clone()))
                {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                self.platform.set_hud(HudState::Acting {
                    detail: summary.clone(),
                });

                match run_shell_command(&command).await {
                    Ok((exit_code, stdout, stderr)) => {
                        info!(cmd = %preview, exit_code, stderr_len = stderr.len(), "run_shell finished");
                        if exit_code != 0 {
                            warn!(cmd = %preview, exit_code, stderr = %stderr, "run_shell non-zero exit");
                        }
                        action_log.push(summary.clone());
                        self.shared.record_recent_action(&summary);
                        let mut captured = false;
                        if command_may_change_ui(&command)
                            && let Ok((next_frame, next_focus)) = self.capture_after_settle().await
                        {
                            *current_frame = Some(next_frame);
                            *current_focus = next_focus;
                            captured = true;
                        }
                        self.push_tool_result(
                            tc,
                            json!({
                                "ok": exit_code == 0,
                                "exit_code": exit_code,
                                "stdout": stdout,
                                "stderr": stderr,
                            }),
                        );
                        Ok(StepControl::Continue {
                            captured_new_frame: captured,
                        })
                    }
                    Err(e) => {
                        warn!(cmd = %preview, error = %e, "run_shell failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e }));
                        Ok(StepControl::Continue {
                            captured_new_frame: false,
                        })
                    }
                }
            }
            "annotate" => {
                if current_frame.is_none() {
                    let _ = self.ensure_frame(current_frame, current_focus)?;
                    self.push_tool_result(
                        tc,
                        json!({
                            "ok": false,
                            "needs_screenshot": true,
                            "note": "Captured initial screenshot — inspect coordinates and retry."
                        }),
                    );
                    return Ok(StepControl::Continue {
                        captured_new_frame: true,
                    });
                }
                let frame = self.ensure_frame(current_frame, current_focus)?;
                let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let label = args
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let space = self.config.planner.coordinate_space;
                let (nx, ny) = model_point_to_norm(x, y, space, frame.width(), frame.height());
                let (lx, ly) = frame.transform.to_logical_point(nx, ny);
                let logical_w = args.get("width").and_then(|v| v.as_f64()).map(|w| {
                    let (nw, _) = model_point_to_norm(w, 0.0, space, frame.width(), frame.height());
                    nw * frame.transform.logical_width
                });
                let logical_h = args.get("height").and_then(|v| v.as_f64()).map(|h| {
                    let (_, nh) = model_point_to_norm(0.0, h, space, frame.width(), frame.height());
                    nh * frame.transform.logical_height
                });
                let shape = args
                    .get("shape")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let to_pt = match (
                    args.get("to_x").and_then(|v| v.as_f64()),
                    args.get("to_y").and_then(|v| v.as_f64()),
                ) {
                    (Some(tx), Some(ty)) => {
                        let (tnx, tny) =
                            model_point_to_norm(tx, ty, space, frame.width(), frame.height());
                        Some(frame.transform.to_logical_point(tnx, tny))
                    }
                    _ => None,
                };
                let act = PlatformAction::Annotate {
                    x: lx,
                    y: ly,
                    width: logical_w,
                    height: logical_h,
                    label: label.clone(),
                    shape,
                    to_x: to_pt.map(|p| p.0),
                    to_y: to_pt.map(|p| p.1),
                };
                let _ = self.platform.execute(&act);
                let note_summary = format!("annotate({label:?})");
                action_log.push(note_summary.clone());
                self.shared.record_recent_action(&note_summary);
                self.push_tool_result(tc, json!({ "ok": true, "annotated": label }));
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "clear_annotations" => {
                let _ = self.platform.execute(&PlatformAction::ClearAnnotations);
                self.push_tool_result(tc, json!({ "ok": true }));
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
            "wait" => {
                let ms = args
                    .get("ms")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(500)
                    .clamp(50, 5000);
                if !self.sleep_interruptible(ms).await {
                    return Ok(StepControl::Aborted);
                }
                let (next_frame, next_focus) = self.capture_processed()?;
                let diff = current_frame
                    .as_ref()
                    .map(|prev| compute_diff(&prev.rgb, &next_frame.rgb, None))
                    .unwrap_or(DiffMetrics {
                        local_diff_pct: None,
                        global_diff_pct: 100.0,
                    });
                let ax_changed = &next_focus != current_focus;
                *current_frame = Some(next_frame);
                *current_focus = next_focus;
                action_log.push(format!("wait({ms}ms)"));
                self.push_tool_result(
                    tc,
                    json!({
                        "ok": true,
                        "global_diff_pct": round2(diff.global_diff_pct),
                        "ax_changed": ax_changed
                    }),
                );
                Ok(StepControl::Continue {
                    captured_new_frame: true,
                })
            }
            "click" | "drag" | "scroll" | "type_text" | "press_key" | "open_app" => {
                if self.reject_if_coach_mode(
                    tc,
                    "Coach Mode is active (annotate-only). Use annotate(shape='circle'|'arrow'|'box'|'note') to guide the user instead of executing GUI actions.",
                ) {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                // Coordinate-mode pointer tools must NEVER click/drag/scroll blind on a
                // skip_vision turn — capture an initial screenshot first and ask the planner to
                // retry with verified coordinates.
                if matches!(tc.name.as_str(), "click" | "drag" | "scroll") {
                    if current_frame.is_none() && self.grounder.is_none() {
                        let _ = self.ensure_frame(current_frame, current_focus)?;
                        self.push_tool_result(
                            tc,
                            json!({
                                "ok": false,
                                "needs_screenshot": true,
                                "note": "Captured initial screenshot — inspect coordinates and retry."
                            }),
                        );
                        return Ok(StepControl::Continue {
                            captured_new_frame: true,
                        });
                    }
                    let _ = self.ensure_frame(current_frame, current_focus)?;
                }

                // Refresh focus before destructive risk evaluation on press_key/type_text so
                // mail-client archive/trash guards (`in_mail_app`) can never be bypassed on
                // skip_vision turns where `current_focus` started as None.
                if matches!(tc.name.as_str(), "press_key" | "type_text") && current_focus.is_none()
                {
                    let (frame, focus) = self.capture_processed()?;
                    *current_frame = Some(frame);
                    *current_focus = focus;
                }

                let resolved = match self
                    .resolve_platform_action(&tc.name, &args, current_frame.as_ref())
                    .await
                {
                    Ok(r) => r,
                    Err(msg) => {
                        self.push_tool_result(tc, json!({ "ok": false, "error": msg }));
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                };

                let inspected = match (resolved.target_norm, current_frame.as_ref()) {
                    (Some((nx, ny)), Some(frame)) => {
                        self.platform.inspect_point(&frame.transform, nx, ny)
                    }
                    _ => None,
                };

                let mut risk_reason = evaluate_destructive_risk_with_prompt(
                    &resolved.action,
                    inspected.as_ref(),
                    current_focus.as_ref(),
                    user_prompt,
                );
                if risk_reason.is_none()
                    && let Some(gate) = &self.gate
                    && matches!(
                        resolved.action,
                        PlatformAction::Click { .. }
                            | PlatformAction::TypeText { .. }
                            | PlatformAction::PressKey { .. }
                    )
                {
                    let label = inspected.as_ref().map(AxElement::combined_label);
                    let win_title = current_focus.as_ref().map(|f| f.window_title.as_str());
                    risk_reason = gate
                        .assess_action_risk(&resolved.summary, label.as_deref(), win_title)
                        .await;
                }

                if let Some(reason) = risk_reason
                    && !self.confirm_if_risky(
                        tc,
                        &resolved.summary,
                        &reason,
                        inspected.as_ref().map(AxElement::combined_label),
                    )
                {
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                self.platform.set_hud(HudState::Acting {
                    detail: resolved.summary.clone(),
                });

                match self.platform.execute(&resolved.action) {
                    Ok(()) => info!(action = %resolved.summary, "executed GUI action"),
                    Err(PlatformError::Aborted) => {
                        warn!(action = %resolved.summary, "GUI action aborted");
                        return Ok(StepControl::Aborted);
                    }
                    Err(PlatformError::Takeover) => {
                        info!(action = %resolved.summary, "soft takeover paused GUI action");
                        return Ok(self.handle_takeover(tc, current_frame, current_focus).await);
                    }
                    Err(e) => {
                        warn!(action = %resolved.summary, error = %e, "GUI action failed");
                        self.push_tool_result(tc, json!({ "ok": false, "error": e.to_string() }));
                        return Ok(StepControl::Continue {
                            captured_new_frame: false,
                        });
                    }
                }

                action_log.push(resolved.summary.clone());
                self.shared.record_recent_action(&resolved.summary);

                if !capture_after_gui {
                    if self.settle_ms > 0 && !self.sleep_interruptible(40).await {
                        return Ok(StepControl::Aborted);
                    }
                    self.push_tool_result(tc, json!({ "ok": true, "batched": true }));
                    return Ok(StepControl::Continue {
                        captured_new_frame: false,
                    });
                }

                let (next_frame, next_focus) = match self.capture_after_settle().await {
                    Ok(pair) => pair,
                    Err(AgentError::Platform(PlatformError::Aborted)) => {
                        return Ok(StepControl::Aborted);
                    }
                    Err(e) => return Err(e),
                };

                let diff = current_frame
                    .as_ref()
                    .map(|prev| compute_diff(&prev.rgb, &next_frame.rgb, resolved.target_norm))
                    .unwrap_or(DiffMetrics {
                        local_diff_pct: resolved.target_norm.map(|_| 100.0),
                        global_diff_pct: 100.0,
                    });
                let ax_changed = &next_focus != current_focus;
                *current_frame = Some(next_frame);
                *current_focus = next_focus;

                let mut result = json!({
                    "ok": true,
                    "global_diff_pct": round2(diff.global_diff_pct),
                    "ax_changed": ax_changed,
                });
                if let Some(local) = diff.local_diff_pct {
                    result["local_diff_pct"] = json!(round2(local));
                }
                if let Some(elem) = inspected {
                    result["target_element"] = json!(elem.combined_label());
                }
                if resolved.expect_visual_change && is_visually_unchanged(diff, ax_changed) {
                    *consecutive_no_change += 1;
                    result["note"] = json!(
                        "no visible screen or focus change detected near target; verify coordinates or window focus"
                    );
                } else {
                    *consecutive_no_change = 0;
                }

                self.push_tool_result(tc, result);
                Ok(StepControl::Continue {
                    captured_new_frame: true,
                })
            }
            other => {
                self.push_tool_result(
                    tc,
                    json!({ "ok": false, "error": format!("unknown tool '{other}'") }),
                );
                Ok(StepControl::Continue {
                    captured_new_frame: false,
                })
            }
        }
    }

    async fn resolve_platform_action(
        &self,
        name: &str,
        args: &Value,
        frame_opt: Option<&ProcessedFrame>,
    ) -> Result<ResolvedAction, String> {
        let space = self.config.planner.coordinate_space;
        match name {
            "click" => {
                let frame =
                    frame_opt.ok_or_else(|| "missing screen frame for click".to_string())?;
                let button: MouseButton = args
                    .get("button")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let count = args
                    .get("count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1)
                    .clamp(1, 3) as u32;

                let (nx, ny, summary) = if let Some(target) =
                    args.get("target").and_then(|v| v.as_str())
                    && let Some(grounder) = &self.grounder
                {
                    let data_url = frame.jpeg_data_url().map_err(|e| e.to_string())?;
                    let (gx, gy) = grounder
                        .locate(data_url, frame.width(), frame.height(), target)
                        .await
                        .map_err(|e| format!("grounder failed: {e}"))?;
                    (gx, gy, format!("click({target:?})"))
                } else {
                    #[derive(Deserialize)]
                    struct ClickXY {
                        x: f64,
                        y: f64,
                    }
                    let parsed: ClickXY =
                        serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
                    let (nx, ny) = model_point_to_norm(
                        parsed.x,
                        parsed.y,
                        space,
                        frame.width(),
                        frame.height(),
                    );
                    (nx, ny, format!("click({:.0}, {:.0})", parsed.x, parsed.y))
                };

                let (lx, ly) = frame.transform.to_logical_point(nx, ny);
                Ok(ResolvedAction {
                    action: PlatformAction::Click {
                        x: lx,
                        y: ly,
                        button,
                        count,
                    },
                    target_norm: Some((nx, ny)),
                    expect_visual_change: true,
                    summary,
                })
            }
            "drag" => {
                let frame = frame_opt.ok_or_else(|| "missing screen frame for drag".to_string())?;
                let ((nx1, ny1), (nx2, ny2), summary) = if let (Some(from_t), Some(to_t)) = (
                    args.get("from_target").and_then(|v| v.as_str()),
                    args.get("to_target").and_then(|v| v.as_str()),
                ) && let Some(grounder) = &self.grounder
                {
                    let data_url = frame.jpeg_data_url().map_err(|e| e.to_string())?;
                    let p1 = grounder
                        .locate(data_url, frame.width(), frame.height(), from_t)
                        .await
                        .map_err(|e| format!("grounder failed on from_target: {e}"))?;
                    let p2 = grounder
                        .locate(data_url, frame.width(), frame.height(), to_t)
                        .await
                        .map_err(|e| format!("grounder failed on to_target: {e}"))?;
                    (p1, p2, format!("drag({from_t:?}->{to_t:?})"))
                } else {
                    #[derive(Deserialize)]
                    struct DragArgs {
                        x1: f64,
                        y1: f64,
                        x2: f64,
                        y2: f64,
                    }
                    let parsed: DragArgs =
                        serde_json::from_value(args.clone()).map_err(|e| e.to_string())?;
                    let p1 = model_point_to_norm(
                        parsed.x1,
                        parsed.y1,
                        space,
                        frame.width(),
                        frame.height(),
                    );
                    let p2 = model_point_to_norm(
                        parsed.x2,
                        parsed.y2,
                        space,
                        frame.width(),
                        frame.height(),
                    );
                    (
                        p1,
                        p2,
                        format!(
                            "drag({:.0},{:.0}->{:.0},{:.0})",
                            parsed.x1, parsed.y1, parsed.x2, parsed.y2
                        ),
                    )
                };
                let (lx1, ly1) = frame.transform.to_logical_point(nx1, ny1);
                let (lx2, ly2) = frame.transform.to_logical_point(nx2, ny2);
                Ok(ResolvedAction {
                    action: PlatformAction::Drag {
                        x1: lx1,
                        y1: ly1,
                        x2: lx2,
                        y2: ly2,
                    },
                    target_norm: Some((nx2, ny2)),
                    expect_visual_change: true,
                    summary,
                })
            }
            "scroll" => {
                let frame =
                    frame_opt.ok_or_else(|| "missing screen frame for scroll".to_string())?;
                let dx = args.get("dx").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let dy = args.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
                let (nx, ny) = if let Some(target) = args.get("target").and_then(|v| v.as_str())
                    && let Some(grounder) = &self.grounder
                {
                    let data_url = frame.jpeg_data_url().map_err(|e| e.to_string())?;
                    grounder
                        .locate(data_url, frame.width(), frame.height(), target)
                        .await
                        .map_err(|e| format!("grounder failed: {e}"))?
                } else {
                    let x = args
                        .get("x")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "missing 'x'".to_string())?;
                    let y = args
                        .get("y")
                        .and_then(|v| v.as_f64())
                        .ok_or_else(|| "missing 'y'".to_string())?;
                    model_point_to_norm(x, y, space, frame.width(), frame.height())
                };
                let (lx, ly) = frame.transform.to_logical_point(nx, ny);
                Ok(ResolvedAction {
                    action: PlatformAction::Scroll {
                        x: lx,
                        y: ly,
                        dx,
                        dy,
                    },
                    target_norm: Some((nx, ny)),
                    expect_visual_change: true,
                    summary: format!("scroll({dx},{dy})"),
                })
            }
            "type_text" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'text'".to_string())?
                    .to_string();
                let preview: String = text.chars().take(24).collect();
                Ok(ResolvedAction {
                    action: PlatformAction::TypeText { text },
                    target_norm: None,
                    expect_visual_change: false,
                    summary: format!("type_text({preview:?})"),
                })
            }
            "press_key" => {
                let combo = args
                    .get("combo")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'combo'".to_string())?
                    .to_string();
                Ok(ResolvedAction {
                    action: PlatformAction::PressKey {
                        combo: combo.clone(),
                    },
                    target_norm: None,
                    expect_visual_change: false,
                    summary: format!("press_key({combo})"),
                })
            }
            "open_app" => {
                let name = args
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'name'".to_string())?
                    .to_string();
                Ok(ResolvedAction {
                    action: PlatformAction::OpenApp { name: name.clone() },
                    target_norm: None,
                    expect_visual_change: true,
                    summary: format!("open_app({name})"),
                })
            }
            _ => Err(format!("unsupported action '{name}'")),
        }
    }

    fn collect_new_app_notes(&mut self, focus: Option<&AxFocusSummary>) -> String {
        let Some(focus) = focus else {
            return String::new();
        };
        let notes = self.brain.match_app_notes(focus);
        let mut blocks = Vec::new();
        for note in notes {
            let prev = self.injected_app_stamps.get(&note.id).copied();
            if prev != Some(note.stamp) {
                self.injected_app_stamps.insert(note.id.clone(), note.stamp);
                blocks.push(format!("[App Context: apps/{}.md]\n{}", note.id, note.body));
            }
        }
        blocks.join("\n\n")
    }

    fn capture_processed(&self) -> Result<(ProcessedFrame, Option<AxFocusSummary>), AgentError> {
        let raw = self.platform.capture(&self.config.excluded_apps)?;
        let focus = raw.focus.clone();
        let processed = process_frame(&raw, self.config.max_image_width, self.config.jpeg_quality)?;
        Ok((processed, focus))
    }

    /// Captures and settles on raw RGB frames only — lazy JPEG+Base64 encoding never runs on
    /// discarded intermediate settle frames (`frame_a`, or `frame_b` when settling retries).
    async fn capture_after_settle(
        &self,
    ) -> Result<(ProcessedFrame, Option<AxFocusSummary>), AgentError> {
        if self.settle_ms == 0 {
            return self.capture_processed();
        }
        if !self.sleep_interruptible(self.settle_ms).await {
            return Err(AgentError::Platform(PlatformError::Aborted));
        }
        let (frame_a, focus_a) = self.capture_processed()?;

        if !self.sleep_interruptible(self.settle_ms).await {
            return Err(AgentError::Platform(PlatformError::Aborted));
        }
        let (frame_b, focus_b) = self.capture_processed()?;
        let settle_diff = compute_diff(&frame_a.rgb, &frame_b.rgb, None);
        if settle_diff.global_diff_pct > 2.0 {
            if !self.sleep_interruptible(self.settle_ms).await {
                return Err(AgentError::Platform(PlatformError::Aborted));
            }
            return self.capture_processed();
        }
        Ok((frame_b, focus_b.or(focus_a)))
    }

    async fn sleep_interruptible(&self, total_ms: u64) -> bool {
        let mut remaining = total_ms;
        while remaining > 0 {
            if self.platform.is_aborted() {
                return false;
            }
            let slice = remaining.min(50);
            tokio::time::sleep(Duration::from_millis(slice)).await;
            remaining -= slice;
        }
        !self.platform.is_aborted()
    }

    async fn wait_for_takeover_resume(&self) -> bool {
        self.platform.set_hud(HudState::Paused {
            reason: "Takeover — you're in control (pauses until you stop moving or say 'continue'; Esc Esc stops)".into(),
        });
        let max_wait_ms: u64 = 60_000;
        let mut waited: u64 = 0;
        while self.platform.is_takeover_paused() && waited < max_wait_ms {
            if self.platform.is_aborted() {
                self.platform.clear_takeover();
                return false;
            }
            if self.shared.has_steering() {
                self.platform.clear_takeover();
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited += 50;
        }
        self.platform.clear_takeover();
        if self.platform.is_aborted() {
            return false;
        }
        self.platform.set_hud(HudState::Thinking {
            detail: "Resuming after takeover…".into(),
        });
        true
    }

    fn push_tool_result(&mut self, tc: &ToolCall, payload: Value) {
        self.history.push(LlmMessage::Tool {
            tool_call_id: tc.id.clone(),
            name: tc.name.clone(),
            content: payload.to_string(),
        });
    }

    fn finish_turn(
        &mut self,
        turn_start_idx: usize,
        user_prompt: &str,
        action_log: &[String],
        outcome_text: &str,
        spoken_override: Option<&str>,
        hud_state: HudState,
    ) {
        self.compact_turn(turn_start_idx, user_prompt, action_log, outcome_text);
        if self.log_sessions
            && let Err(e) = self
                .brain
                .append_session_entry(user_prompt, action_log, outcome_text)
        {
            warn!(error = %e, "failed to write session log");
        }
        if let Some(cb) = &self.on_speak {
            cb(spoken_override.unwrap_or(outcome_text));
        }
        self.platform.set_hud(hud_state);
    }

    fn compact_turn(
        &mut self,
        turn_start_idx: usize,
        user_prompt: &str,
        action_log: &[String],
        outcome_text: &str,
    ) {
        self.history.truncate(turn_start_idx);
        self.history.push(LlmMessage::User {
            text: user_prompt.to_string(),
            image_data_url: None,
        });
        let summary = if action_log.is_empty() {
            outcome_text.to_string()
        } else {
            format!("[Executed: {}] {outcome_text}", action_log.join(", "))
        };
        self.history.push(LlmMessage::Assistant {
            content: Some(summary),
            tool_calls: Vec::new(),
        });
    }

    fn finish_aborted(&mut self, turn_start_idx: usize, user_prompt: &str, action_log: &[String]) {
        warn!(prompt = %user_prompt, actions = ?action_log, "turn aborted");
        self.compact_turn(
            turn_start_idx,
            user_prompt,
            action_log,
            "Paused/aborted by user before finishing.",
        );
        if self.log_sessions {
            let _ = self
                .brain
                .append_session_entry(user_prompt, action_log, "Aborted by user");
        }
        self.platform.set_hud(HudState::Paused {
            reason: "Aborted by user".into(),
        });
    }

    fn compact_old_intra_turn_images(
        &mut self,
        turn_start_idx: usize,
        trigger_images: usize,
        keep_latest: usize,
    ) {
        let img_indices: Vec<usize> = self.history[turn_start_idx..]
            .iter()
            .enumerate()
            .filter_map(|(offset, msg)| match msg {
                LlmMessage::User {
                    image_data_url: Some(_),
                    ..
                } => Some(turn_start_idx + offset),
                _ => None,
            })
            .collect();

        if img_indices.len() <= trigger_images {
            return;
        }
        let drop_count = img_indices.len().saturating_sub(keep_latest);
        for &idx in &img_indices[..drop_count] {
            if let LlmMessage::User { image_data_url, .. } = &mut self.history[idx] {
                *image_data_url = None;
            }
        }
        debug!(
            dropped = drop_count,
            kept = keep_latest,
            "compacted older intra-turn screenshots"
        );
    }
}

fn compose_system_prompt(
    brain: &mut Brain,
    assistant_name: &str,
    config: &Config,
    enabled: EnabledTools,
) -> String {
    let (tier0, _) = brain.tier0_block();
    format_system_with_tier0(&tier0, assistant_name, config, enabled)
}

fn format_system_with_tier0(
    tier0: &str,
    assistant_name: &str,
    config: &Config,
    enabled: EnabledTools,
) -> String {
    let head =
        BASE_SYSTEM_PROMPT_HEAD.replace("You are Basejump,", &format!("You are {assistant_name},"));
    let mut tool_lines: Vec<String> = Vec::new();
    if enabled.rex {
        let scope = if config.tools.rex_remote_servers.is_empty() {
            "local".to_string()
        } else {
            format!("local & {}", config.tools.rex_remote_servers.join(", "))
        };
        tool_lines.push(format!(
            "   - `rex_control` for all Rex sessions/panes across {scope} (`list_sessions`, `inspect`, `focus`, `capture`, `send`, `scan_waiting`)."
        ));
    }
    if enabled.things {
        tool_lines.push(
            "   - `things_control` for all Things 3 tasks/projects (`list`, `search`, `add`, `complete`, `cancel`, `edit`, `open`).".into(),
        );
    }
    if enabled.imessage {
        tool_lines.push(
            "   - `imessage_control` for reading/searching iMessages (`recent_chats`, `read_chat`, `search`) and Confirm-gated `send`.".into(),
        );
    }
    if enabled.spotify {
        tool_lines.push(
            "   - `spotify_control` for Spotify desktop playback, track status, volume, shuffle/repeat, `play_uri`, and `search_open`.".into(),
        );
    }
    if enabled.chrome {
        tool_lines.push(
            "   - `chrome_focus` & `chrome_tabs` for switching Chrome windows, tabs, URLs, and atomic tab cleanup.".into(),
        );
    }
    if enabled.cua_driver {
        tool_lines.push(
            "   - `cua_apps` + `cua_computer` (Cua Driver, cross-OS macOS & Linux/Hyprland) for background desktop automation with numbered AX controls and batched up-to-12 actions (`set` for instant multi-line text/dropdowns, `click` by row/name) without stealing the user's cursor, plus `cua_browser` for browser-protocol web control.".into(),
        );
    }
    if config.window_manager.enabled {
        tool_lines.push(format!(
            "   - `ui_elements` + batch `ui_act` for quick foreground WCAG actions in Chrome/desktop apps, and `press_key` for workspace chords (`{}+N`, `{}`).",
            config.window_manager.switch_space_modifier, config.window_manager.fullscreen_chord
        ));
    } else {
        tool_lines.push(
            "   - `ui_elements` + batch `ui_act` for quick foreground WCAG actions in Chrome/desktop apps.".into(),
        );
    }
    let base = format!(
        "{head}\n{}\n{BASE_SYSTEM_PROMPT_TAIL}",
        tool_lines.join("\n")
    );
    if tier0.trim().is_empty() {
        base
    } else {
        format!("{base}\n\n{tier0}")
    }
}

enum StepControl {
    Continue {
        captured_new_frame: bool,
    },
    Done {
        reply: String,
        spoken: Option<String>,
    },
    Ask(String),
    Aborted,
}

struct ResolvedAction {
    action: PlatformAction,
    target_norm: Option<(f64, f64)>,
    expect_visual_change: bool,
    summary: String,
}

fn is_gui_action_tool(name: &str) -> bool {
    matches!(
        name,
        "click" | "drag" | "scroll" | "type_text" | "press_key" | "open_app" | "ui_act"
    )
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn is_visually_unchanged(diff: DiffMetrics, ax_changed: bool) -> bool {
    if ax_changed {
        return false;
    }
    let local_unchanged = diff.local_diff_pct.map(|p| p < 0.15).unwrap_or(true);
    local_unchanged && diff.global_diff_pct < 0.15
}

fn format_screen_header(
    frame: Option<&ProcessedFrame>,
    focus: Option<&AxFocusSummary>,
    space: CoordinateSpace,
) -> String {
    let mut parts = Vec::new();
    if let Some(f) = frame {
        let coord_desc = match space {
            CoordinateSpace::Pixels => format!("pixels {}x{}", f.width(), f.height()),
            CoordinateSpace::Norm1000 => "norm1000 (0..1000)".to_string(),
        };
        parts.push(format!("Screen: {coord_desc}"));
    } else {
        parts.push("Screen: deferred (text/CLI turn)".to_string());
    }
    if let Some(now_str) = current_local_datetime_label() {
        parts.push(format!("Now: {now_str}"));
    }
    if let Some(f) = focus {
        if !f.app_name.is_empty() {
            parts.push(format!("App: {}", f.app_name));
        }
        if !f.window_title.is_empty() {
            parts.push(format!("Window: {}", f.window_title));
        }
        if let Some(url) = &f.url {
            parts.push(format!("URL: {url}"));
        }
        if let Some(role) = &f.focused_role {
            let title = f.focused_title.as_deref().unwrap_or("");
            if title.is_empty() {
                parts.push(format!("Focus: {role}"));
            } else {
                parts.push(format!("Focus: {role} \"{title}\""));
            }
        }
    }
    format!("[{}]", parts.join(" | "))
}

/// Non-blocking background subagent using read-only desktop integrations + CLI + Markdown brain
/// tools only (zero GUI input).
#[allow(clippy::too_many_arguments)]
async fn run_background_subagent<L: LlmClient>(
    llm: Arc<L>,
    brain_dir: std::path::PathBuf,
    title: &str,
    task: &str,
    shell_allowlist: &[String],
    cua_driver: Option<Arc<CuaDriverClient>>,
    enabled_tools: EnabledTools,
    rex_remote_servers: &[String],
    work_url_markers: &[String],
) -> String {
    let mut brain = Brain::new(brain_dir);
    let (tier0, _) = brain.tier0_block();
    let system = format!(
        "You are a non-blocking Basejump background worker executing: {title}.\n\
         Rules:\n\
         - You ONLY have read-only desktop integration tools, `run_shell`, and Markdown brain tools — you cannot click or touch the screen.\n\
         - Never run destructive shell commands.\n\
         - Finish with `done(reply)` giving a crisp, directly useful answer (bullet points/links when helpful).\n\n\
         {tier0}"
    );
    let mut messages = vec![
        LlmMessage::System(system),
        LlmMessage::User {
            text: task.to_string(),
            image_data_url: None,
        },
    ];
    let tools =
        background_tool_definitions_for_enabled(shell_allowlist, enabled_tools, rex_remote_servers);
    let never_abort = || false;

    for _step in 1..=15 {
        let resp = match llm.complete(&messages, &tools, &never_abort).await {
            Ok(r) => r,
            Err(e) => return format!("Background task failed: {e}"),
        };
        messages.push(LlmMessage::Assistant {
            content: resp.content.clone(),
            tool_calls: resp.tool_calls.clone(),
        });
        if resp.tool_calls.is_empty() {
            return resp.content.unwrap_or_else(|| "Done.".into());
        }
        for tc in &resp.tool_calls {
            let args: Value = serde_json::from_str(&tc.arguments).unwrap_or(json!({}));
            let tool_out = match tc.name.as_str() {
                "done" => {
                    return args
                        .get("reply")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Done.")
                        .to_string();
                }
                "rex_control" => {
                    let act = args
                        .get("action")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if !matches!(
                        act.as_str(),
                        "list_sessions" | "inspect" | "capture" | "scan_waiting"
                    ) {
                        json!({ "ok": false, "error": "background worker only allows read-only rex_control actions" })
                    } else {
                        match run_rex_control_with_platform(&args, rex_remote_servers, None).await {
                            Ok(mut v) => {
                                if let Some(o) = v.as_object_mut() {
                                    o.insert("ok".into(), json!(true));
                                }
                                v
                            }
                            Err(e) => json!({ "ok": false, "error": e }),
                        }
                    }
                }
                "things_control" => {
                    let act = args
                        .get("action")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if !matches!(act.as_str(), "list" | "search") {
                        json!({ "ok": false, "error": "background worker only allows read-only things_control actions" })
                    } else {
                        match run_things_control(&args).await {
                            Ok(mut v) => {
                                if let Some(o) = v.as_object_mut() {
                                    o.insert("ok".into(), json!(true));
                                }
                                v
                            }
                            Err(e) => json!({ "ok": false, "error": e }),
                        }
                    }
                }
                "chrome_tabs" => {
                    let act = args
                        .get("action")
                        .and_then(|v| v.as_str())
                        .unwrap_or("list")
                        .trim()
                        .to_ascii_lowercase();
                    if act != "list" {
                        json!({ "ok": false, "error": "background worker only allows read-only chrome_tabs(action='list')" })
                    } else {
                        let want_work = match args.get("profile").and_then(|v| v.as_str()) {
                            Some("work") => Some(true),
                            Some("personal") => Some(false),
                            _ => None,
                        };
                        match run_chrome_tabs_list_with_markers(want_work, work_url_markers).await {
                            Ok(tabs) => json!({ "ok": true, "count": tabs.len(), "tabs": tabs }),
                            Err(e) => json!({ "ok": false, "error": e }),
                        }
                    }
                }
                "spotify_control" => {
                    let act = args
                        .get("action")
                        .and_then(|v| v.as_str())
                        .unwrap_or("status")
                        .trim()
                        .to_ascii_lowercase();
                    if act != "status" {
                        json!({ "ok": false, "error": "background worker only allows read-only spotify_control(action='status')" })
                    } else {
                        match run_spotify_control(&args).await {
                            Ok(mut v) => {
                                if let Some(o) = v.as_object_mut() {
                                    o.insert("ok".into(), json!(true));
                                }
                                v
                            }
                            Err(e) => json!({ "ok": false, "error": e }),
                        }
                    }
                }
                "imessage_control" => {
                    let act = args
                        .get("action")
                        .and_then(|v| v.as_str())
                        .unwrap_or("recent_chats")
                        .trim()
                        .to_ascii_lowercase();
                    if !matches!(act.as_str(), "recent_chats" | "read_chat" | "search") {
                        json!({ "ok": false, "error": "background worker only allows read-only imessage_control actions" })
                    } else {
                        match run_imessage_readonly(&args).await {
                            Ok(mut v) => {
                                if let Some(o) = v.as_object_mut() {
                                    o.insert("ok".into(), json!(true));
                                }
                                v
                            }
                            Err(e) => json!({ "ok": false, "error": e }),
                        }
                    }
                }
                "cua_apps" => {
                    if args.get("launch").is_some() || args.get("select").is_some() {
                        json!({ "ok": false, "error": "background worker only allows read-only cua_apps({})" })
                    } else if let Some(client) = &cua_driver {
                        match client
                            .call_tool("apps", json!({}), 1280, 75, &never_abort)
                            .await
                        {
                            Ok(out) => json!({ "ok": !out.is_error, "output": out.text }),
                            Err(e) => json!({ "ok": false, "error": e.to_string() }),
                        }
                    } else {
                        json!({ "ok": false, "error": "cua-driver not available" })
                    }
                }
                "load_skill" => {
                    let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    match brain.load_skill(name) {
                        Ok(body) => json!({ "ok": true, "content": body }),
                        Err(e) => json!({ "ok": false, "error": e.to_string() }),
                    }
                }
                "read_memory" => {
                    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    match brain.read_memory(path) {
                        Ok(body) => json!({ "ok": true, "content": body }),
                        Err(e) => json!({ "ok": false, "error": e.to_string() }),
                    }
                }
                "write_memory" => {
                    let path = args.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                    let append = args
                        .get("append")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    match brain.write_memory(path, content, append) {
                        Ok(_) => json!({ "ok": true }),
                        Err(e) => json!({ "ok": false, "error": e.to_string() }),
                    }
                }
                "run_shell" => {
                    let cmd = args
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim();
                    if cmd.is_empty() {
                        json!({ "ok": false, "error": "empty command" })
                    } else if let Err(reason) = check_shell_allowlist(cmd, shell_allowlist) {
                        json!({ "ok": false, "blocked_by_harness": true, "error": format!("blocked by shell allowlist: {reason}") })
                    } else if let Some(reason) = evaluate_shell_risk(cmd) {
                        json!({ "ok": false, "error": format!("blocked destructive command in background worker: {reason}") })
                    } else if !is_known_readonly_shell(cmd) {
                        json!({ "ok": false, "blocked_by_harness": true, "error": "background worker only allows known read-only shell commands" })
                    } else {
                        match run_shell_command(cmd).await {
                            Ok((code, stdout, stderr)) => json!({
                                "ok": code == 0,
                                "exit_code": code,
                                "stdout": stdout,
                                "stderr": stderr
                            }),
                            Err(e) => json!({ "ok": false, "error": e }),
                        }
                    }
                }
                other => {
                    json!({ "ok": false, "error": format!("unsupported background tool '{other}'") })
                }
            };
            messages.push(LlmMessage::Tool {
                tool_call_id: tc.id.clone(),
                name: tc.name.clone(),
                content: tool_out.to_string(),
            });
        }
    }
    "Background task reached step limit before finishing.".into()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::llm::{BoxFuture, LlmResponse};
    use crate::platform::FakePlatform;

    struct ScriptedLlm {
        responses: Mutex<Vec<LlmResponse>>,
    }

    impl ScriptedLlm {
        fn new(mut responses: Vec<LlmResponse>) -> Self {
            responses.reverse();
            Self {
                responses: Mutex::new(responses),
            }
        }
    }

    impl LlmClient for ScriptedLlm {
        fn complete<'a>(
            &'a self,
            _messages: &'a [LlmMessage],
            _tools: &'a [Value],
            is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
        ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
            Box::pin(async move {
                if is_aborted() {
                    return Err(LlmError::Aborted);
                }
                let resp = self
                    .responses
                    .lock()
                    .unwrap()
                    .pop()
                    .expect("scripted LLM ran out of responses");
                Ok(resp)
            })
        }
    }

    fn test_config_with_brain(brain_dir: &str) -> Config {
        Config::parse_toml(&format!(
            r#"
brain_dir = "{brain_dir}"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
coordinate_space = "pixels"
"#
        ))
        .unwrap()
    }

    fn temp_brain(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("basejump-agent-{label}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn run_turn_without_vision_performs_zero_screen_captures_and_propagates_name_rename() {
        let brain_dir = temp_brain("zero_capture");
        // Empty FakePlatform returns Err(Capture) if capture() is EVER invoked!
        let platform = Arc::new(FakePlatform::new(vec![]));
        let shared = SharedAgentState::new("Orion");

        let llm = Arc::new(ScriptedLlm::new(vec![
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "t1".into(),
                    name: "done".into(),
                    arguments: r#"{"reply":"You have 0 open PRs."}"#.into(),
                }],
            },
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "t2".into(),
                    name: "done".into(),
                    arguments: r#"{"reply":"I'm Nova now."}"#.into(),
                }],
            },
        ]));

        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform,
            llm,
        )
        .with_shared_state(shared.clone())
        .with_settle_ms(0)
        .with_session_logging(false);

        let out = agent
            .run_turn_with_vision("Check my open PRs", false)
            .await
            .expect("zero-capture turn should succeed without calling capture()");
        assert_eq!(out, TurnOutcome::Done("You have 0 open PRs.".into()));
        assert!(matches!(
            &agent.history()[0],
            LlmMessage::System(s) if s.contains("You are Orion,")
        ));

        // Runtime assistant rename propagates into history[0] on next turn!
        shared.set_assistant_name("Nova");
        let out2 = agent
            .run_turn_with_vision("What is your name?", false)
            .await
            .unwrap();
        assert_eq!(out2, TurnOutcome::Done("I'm Nova now.".into()));
        assert!(matches!(
            &agent.history()[0],
            LlmMessage::System(s) if s.contains("You are Nova,")
        ));

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn executes_click_verifies_visual_change_and_compacts_history() {
        let brain_dir = temp_brain("click");
        let f1 = FakePlatform::solid_frame(200, 100, [20, 20, 20, 255], "Inbox");
        let f2 = FakePlatform::solid_frame(200, 100, [200, 200, 200, 255], "Inbox - Selected");
        let platform = Arc::new(FakePlatform::new(vec![f1, f2]));

        let llm = Arc::new(ScriptedLlm::new(vec![
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "click".into(),
                    arguments: r#"{"x":100,"y":50}"#.into(),
                }],
            },
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "done".into(),
                    arguments: r#"{"summary":"Selected email"}"#.into(),
                }],
            },
        ]));

        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform.clone(),
            llm,
        )
        .with_settle_ms(0);

        let outcome = agent.run_turn("Select the USPS email").await.unwrap();
        assert_eq!(outcome, TurnOutcome::Done("Selected email".into()));
        assert_eq!(platform.recorded_actions().len(), 1);
        assert_eq!(agent.history().len(), 3);
        let sessions: Vec<_> = std::fs::read_dir(brain_dir.join("sessions"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(sessions.len(), 1);

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn progressive_disclosure_injects_app_note_and_loads_skill_live() {
        let brain_dir = temp_brain("brain");
        Brain::new(brain_dir.clone())
            .ensure_starter_brain()
            .unwrap();

        let mut frame =
            FakePlatform::solid_frame(200, 100, [25, 25, 25, 255], "Proton Mail - Inbox");
        frame.focus = Some(AxFocusSummary {
            app_name: "Google Chrome".into(),
            app_id: "com.google.Chrome".into(),
            window_title: "Proton Mail - Inbox".into(),
            ..Default::default()
        });
        let platform = Arc::new(FakePlatform::new(vec![frame]));

        struct BrainCheckingLlm {
            step: Mutex<usize>,
            saw_app_note: Mutex<bool>,
            saw_skill_body: Mutex<bool>,
        }
        impl LlmClient for BrainCheckingLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut step = self.step.lock().unwrap();
                    *step += 1;
                    if *step == 1 {
                        let has_app = messages.iter().any(|m| match m {
                            LlmMessage::User { text, .. } => {
                                text.contains("[App Context: apps/chrome.md]")
                            }
                            _ => false,
                        });
                        *self.saw_app_note.lock().unwrap() = has_app;
                        return Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "s1".into(),
                                name: "load_skill".into(),
                                arguments: r#"{"name":"proton-mail"}"#.into(),
                            }],
                        });
                    }
                    let has_skill = messages.iter().any(|m| match m {
                        LlmMessage::Tool { content, .. } => content.contains("Proton Mail Triage"),
                        _ => false,
                    });
                    *self.saw_skill_body.lock().unwrap() = has_skill;
                    Ok(LlmResponse {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "s2".into(),
                            name: "done".into(),
                            arguments: r#"{"summary":"Loaded skill"}"#.into(),
                        }],
                    })
                })
            }
        }

        let llm = Arc::new(BrainCheckingLlm {
            step: Mutex::new(0),
            saw_app_note: Mutex::new(false),
            saw_skill_body: Mutex::new(false),
        });
        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform,
            llm.clone(),
        )
        .with_settle_ms(0);
        agent.run_turn("Archive USPS emails").await.unwrap();
        assert!(*llm.saw_app_note.lock().unwrap());
        assert!(*llm.saw_skill_body.lock().unwrap());

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn denies_destructive_click_when_ax_label_matches() {
        let brain_dir = temp_brain("deny");
        let f1 = FakePlatform::solid_frame(200, 100, [30, 30, 30, 255], "Proton Mail");
        let platform = Arc::new(FakePlatform::new(vec![f1]));
        platform.set_inspected_element(Some(AxElement {
            role: "AXButton".into(),
            title: "Delete Permanently".into(),
            description: String::new(),
        }));

        let llm = Arc::new(ScriptedLlm::new(vec![
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "click".into(),
                    arguments: r#"{"x":100,"y":50}"#.into(),
                }],
            },
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "ask".into(),
                    arguments: r#"{"question":"Should I permanently delete these?"}"#.into(),
                }],
            },
        ]));

        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform.clone(),
            llm,
        )
        .with_settle_ms(0)
        .with_session_logging(false);
        let outcome = agent.run_turn("Delete them permanently").await.unwrap();
        assert_eq!(
            outcome,
            TurnOutcome::Ask("Should I permanently delete these?".into())
        );
        assert!(platform.recorded_actions().is_empty());

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn flags_unchanged_screen_after_click() {
        let brain_dir = temp_brain("unchanged");
        let f1 = FakePlatform::solid_frame(200, 100, [40, 40, 40, 255], "Static");
        let platform = Arc::new(FakePlatform::new(vec![f1.clone(), f1]));

        struct InspectingLlm {
            saw_warning: Mutex<bool>,
            step: Mutex<usize>,
        }
        impl LlmClient for InspectingLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut step = self.step.lock().unwrap();
                    *step += 1;
                    if *step == 1 {
                        return Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "c1".into(),
                                name: "click".into(),
                                arguments: r#"{"x":100,"y":50}"#.into(),
                            }],
                        });
                    }
                    let warned = messages.iter().any(|m| match m {
                        LlmMessage::Tool { content, .. } => {
                            content.contains("no visible screen or focus change")
                        }
                        _ => false,
                    });
                    *self.saw_warning.lock().unwrap() = warned;
                    Ok(LlmResponse {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "c2".into(),
                            name: "done".into(),
                            arguments: r#"{"summary":"Adjusted"}"#.into(),
                        }],
                    })
                })
            }
        }

        let llm = Arc::new(InspectingLlm {
            saw_warning: Mutex::new(false),
            step: Mutex::new(0),
        });
        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform,
            llm.clone(),
        )
        .with_settle_ms(0)
        .with_session_logging(false);
        agent.run_turn("Click button").await.unwrap();
        assert!(*llm.saw_warning.lock().unwrap());

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn batches_chained_gui_actions_and_injects_mid_task_steering() {
        let brain_dir = temp_brain("batch_steer");
        let f1 = FakePlatform::solid_frame(200, 100, [10, 10, 10, 255], "Search");
        let f2 = FakePlatform::solid_frame(200, 100, [200, 200, 200, 255], "Search Results");
        let platform = Arc::new(FakePlatform::new(vec![f1, f2]));

        struct SteeringLlm {
            step: Mutex<usize>,
            steer_queue: Arc<Mutex<Vec<String>>>,
            saw_steering: Mutex<bool>,
            saw_batched: Mutex<usize>,
        }
        impl LlmClient for SteeringLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut step = self.step.lock().unwrap();
                    *step += 1;
                    if *step == 1 {
                        self.steer_queue
                            .lock()
                            .unwrap()
                            .push("only open the second result".into());
                        return Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![
                                ToolCall {
                                    id: "b1".into(),
                                    name: "click".into(),
                                    arguments: r#"{"x":100,"y":50}"#.into(),
                                },
                                ToolCall {
                                    id: "b2".into(),
                                    name: "type_text".into(),
                                    arguments: r#"{"text":"USPS"}"#.into(),
                                },
                                ToolCall {
                                    id: "b3".into(),
                                    name: "press_key".into(),
                                    arguments: r#"{"combo":"Return"}"#.into(),
                                },
                            ],
                        });
                    }
                    let batched_count = messages
                        .iter()
                        .filter(|m| matches!(m, LlmMessage::Tool { content, .. } if content.contains("\"batched\":true")))
                        .count();
                    *self.saw_batched.lock().unwrap() = batched_count;
                    let steered = messages.iter().any(|m| match m {
                        LlmMessage::User { text, .. } => {
                            text.contains("only open the second result")
                        }
                        _ => false,
                    });
                    *self.saw_steering.lock().unwrap() = steered;
                    Ok(LlmResponse {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "b4".into(),
                            name: "done".into(),
                            arguments: r#"{"reply":"Done"}"#.into(),
                        }],
                    })
                })
            }
        }

        let cfg = test_config_with_brain(brain_dir.to_str().unwrap());
        let shared = SharedAgentState::new("Basejump");
        let llm = Arc::new(SteeringLlm {
            step: Mutex::new(0),
            steer_queue: shared.steer_queue.clone(),
            saw_steering: Mutex::new(false),
            saw_batched: Mutex::new(0),
        });
        let mut agent = Agent::new(cfg, platform.clone(), llm.clone())
            .with_shared_state(shared)
            .with_settle_ms(0)
            .with_session_logging(false);

        let outcome = agent.run_turn("Search for USPS").await.unwrap();
        assert_eq!(outcome, TurnOutcome::Done("Done".into()));
        assert_eq!(platform.recorded_actions().len(), 3);
        assert_eq!(*llm.saw_batched.lock().unwrap(), 2);
        assert!(*llm.saw_steering.lock().unwrap());

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn wcag_ui_elements_batch_select_and_destructive_gate() {
        let brain_dir = temp_brain("wcag_ui");
        let f1 = FakePlatform::solid_frame(400, 200, [10, 10, 10, 255], "Proton Mail");
        let f2 = FakePlatform::solid_frame(400, 200, [30, 30, 30, 255], "Proton Mail");
        let platform = Arc::new(FakePlatform::new(vec![f1, f2]));
        platform.set_ui_elements(vec![
            UiElement {
                id: "e1".into(),
                role: "checkbox".into(),
                label: "Select — USPS Informed Delivery: Send notice".into(),
                value: Some("unchecked".into()),
                state: None,
                x: 40.0,
                y: 80.0,
                width: 18.0,
                height: 18.0,
            },
            UiElement {
                id: "e2".into(),
                role: "checkbox".into(),
                label: "Select — USPS Package Delivered".into(),
                value: Some("unchecked".into()),
                state: None,
                x: 40.0,
                y: 120.0,
                width: 18.0,
                height: 18.0,
            },
            UiElement {
                id: "e3".into(),
                role: "button".into(),
                label: "Delete permanently".into(),
                value: None,
                state: None,
                x: 200.0,
                y: 40.0,
                width: 80.0,
                height: 28.0,
            },
        ]);

        struct WcagLlm {
            step: Mutex<usize>,
            saw_denied: Mutex<bool>,
        }
        impl LlmClient for WcagLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut step = self.step.lock().unwrap();
                    *step += 1;
                    match *step {
                        1 => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "u1".into(),
                                name: "ui_elements".into(),
                                arguments: r#"{"query":"usps","role":"checkbox"}"#.into(),
                            }],
                        }),
                        2 => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![
                                ToolCall {
                                    id: "u2".into(),
                                    name: "ui_act".into(),
                                    arguments: r#"{"ids":["e1","e2"],"action":"press"}"#.into(),
                                },
                                ToolCall {
                                    id: "u3".into(),
                                    name: "ui_elements".into(),
                                    arguments: r#"{"role":"button"}"#.into(),
                                },
                            ],
                        }),
                        3 => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "u4".into(),
                                name: "ui_act".into(),
                                arguments: r#"{"ids":["e3"],"action":"press"}"#.into(),
                            }],
                        }),
                        _ => {
                            let denied = messages.iter().any(|m| {
                                matches!(m, LlmMessage::Tool { content, .. } if content.contains("\"denied_by_user\":true"))
                            });
                            *self.saw_denied.lock().unwrap() = denied;
                            Ok(LlmResponse {
                                content: None,
                                tool_calls: vec![ToolCall {
                                    id: "u5".into(),
                                    name: "done".into(),
                                    arguments:
                                        r#"{"reply":"Selected 2 USPS emails; delete was blocked."}"#
                                            .into(),
                                }],
                            })
                        }
                    }
                })
            }
        }

        let llm = Arc::new(WcagLlm {
            step: Mutex::new(0),
            saw_denied: Mutex::new(false),
        });
        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform.clone(),
            llm.clone(),
        )
        .with_settle_ms(0)
        .with_session_logging(false);

        let outcome = agent.run_turn("Select USPS emails").await.unwrap();
        assert!(matches!(outcome, TurnOutcome::Done(_)));
        let acts = platform.recorded_ui_acts();
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0].0, vec!["e1".to_string(), "e2".to_string()]);
        assert!(*llm.saw_denied.lock().unwrap());

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn coach_mode_blocks_clicks_and_allows_rich_annotations() {
        let brain_dir = temp_brain("coach_mode");
        let f1 = FakePlatform::solid_frame(400, 200, [10, 10, 10, 255], "Settings");
        let platform = Arc::new(FakePlatform::new(vec![f1]));

        struct CoachLlm {
            step: Mutex<usize>,
            saw_coach_block: Mutex<bool>,
        }
        impl LlmClient for CoachLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut step = self.step.lock().unwrap();
                    *step += 1;
                    match *step {
                        1 => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![
                                ToolCall {
                                    id: "c1".into(),
                                    name: "click".into(),
                                    arguments: r#"{"x":100,"y":100}"#.into(),
                                },
                                ToolCall {
                                    id: "c2".into(),
                                    name: "annotate".into(),
                                    arguments: r#"{"x":60,"y":60,"to_x":120,"to_y":100,"shape":"arrow","label":"Click here"}"#.into(),
                                },
                            ],
                        }),
                        _ => {
                            let blocked = messages.iter().any(|m| {
                                matches!(m, LlmMessage::Tool { content, .. } if content.contains("\"coach_mode\":true"))
                            });
                            *self.saw_coach_block.lock().unwrap() = blocked;
                            Ok(LlmResponse {
                                content: None,
                                tool_calls: vec![ToolCall {
                                    id: "c3".into(),
                                    name: "done".into(),
                                    arguments: r#"{"reply":"I drew an arrow pointing to the button."}"#.into(),
                                }],
                            })
                        }
                    }
                })
            }
        }

        let llm = Arc::new(CoachLlm {
            step: Mutex::new(0),
            saw_coach_block: Mutex::new(false),
        });
        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform.clone(),
            llm.clone(),
        )
        .with_settle_ms(0)
        .with_session_logging(false);
        agent.set_coach_mode(true);

        let outcome = agent.run_turn("Where is dark mode?").await.unwrap();
        assert!(matches!(outcome, TurnOutcome::Done(_)));
        assert!(*llm.saw_coach_block.lock().unwrap());
        let acts = platform.recorded_actions();
        assert_eq!(acts.len(), 1);
        assert!(matches!(
            &acts[0],
            PlatformAction::Annotate {
                shape: Some(s),
                to_x: Some(_),
                to_y: Some(_),
                ..
            } if s == "arrow"
        ));

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn breaks_stuck_loop_early_instead_of_burning_steps() {
        let brain_dir = temp_brain("stuck_loop");
        let f1 = FakePlatform::solid_frame(200, 100, [40, 40, 40, 255], "Same");
        let platform = Arc::new(FakePlatform::new(vec![f1]));

        struct StuckLlm {
            calls: Mutex<usize>,
        }
        impl LlmClient for StuckLlm {
            fn complete<'a>(
                &'a self,
                _messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    *self.calls.lock().unwrap() += 1;
                    Ok(LlmResponse {
                        content: None,
                        tool_calls: vec![ToolCall {
                            id: "s1".into(),
                            name: "click".into(),
                            arguments: r#"{"x":50,"y":50}"#.into(),
                        }],
                    })
                })
            }
        }

        let mut cfg = test_config_with_brain(brain_dir.to_str().unwrap());
        cfg.max_steps_per_turn = 0;
        let llm = Arc::new(StuckLlm {
            calls: Mutex::new(0),
        });
        let mut agent = Agent::new(cfg, platform, llm.clone())
            .with_settle_ms(0)
            .with_session_logging(false);

        let outcome = agent.run_turn("Click dead spot").await.unwrap();
        assert!(matches!(outcome, TurnOutcome::Ask(msg) if msg.contains("stuck")));
        assert_eq!(*llm.calls.lock().unwrap(), 5);

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn spawn_background_runs_async_and_notifies_without_blocking() {
        let brain_dir = temp_brain("bg_subagent");
        let f1 = FakePlatform::solid_frame(200, 100, [20, 20, 20, 255], "Desktop");
        let platform = Arc::new(FakePlatform::new(vec![f1]));

        struct BgLlm {
            fg_step: Mutex<usize>,
        }
        impl LlmClient for BgLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let is_bg = messages.first().is_some_and(|m| match m {
                        LlmMessage::System(s) => {
                            s.contains("non-blocking Basejump background worker")
                        }
                        _ => false,
                    });
                    if is_bg {
                        return Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "bg1".into(),
                                name: "done".into(),
                                arguments: r#"{"reply":"Found 3 doc links."}"#.into(),
                            }],
                        });
                    }
                    let mut step = self.fg_step.lock().unwrap();
                    *step += 1;
                    if *step == 1 {
                        Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "fg1".into(),
                                name: "spawn_background".into(),
                                arguments: r#"{"title":"Docs lookup","task":"Find 3 docs"}"#.into(),
                            }],
                        })
                    } else {
                        Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "fg2".into(),
                                name: "done".into(),
                                arguments: r#"{"reply":"Started in background."}"#.into(),
                            }],
                        })
                    }
                })
            }
        }

        let got = Arc::new(Mutex::new(None::<(String, String)>));
        let got_cb = got.clone();
        let llm = Arc::new(BgLlm {
            fg_step: Mutex::new(0),
        });
        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform,
            llm,
        )
        .with_settle_ms(0)
        .with_session_logging(false)
        .with_background_done_callback(Arc::new(move |title, res| {
            *got_cb.lock().unwrap() = Some((title.to_string(), res.to_string()));
        }));

        let outcome = agent.run_turn("Look up docs in background").await.unwrap();
        assert_eq!(outcome, TurnOutcome::Done("Started in background.".into()));

        for _ in 0..20 {
            if got.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            got.lock().unwrap().clone(),
            Some(("Docs lookup".into(), "Found 3 doc links.".into()))
        );

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn skip_vision_blocks_blind_coordinate_click_and_annotate_until_screenshot_captured() {
        let brain_dir = temp_brain("skip_vision_no_blind");
        let f1 = FakePlatform::solid_frame(200, 100, [10, 20, 30, 255], "Desktop");
        let f2 = FakePlatform::solid_frame(200, 100, [90, 90, 90, 255], "Desktop");
        let platform = Arc::new(FakePlatform::new(vec![f1, f2]));

        let llm = Arc::new(ScriptedLlm::new(vec![
            // Step 1 (no screenshot yet): tries blind coordinate click -> must be rejected with needs_screenshot=true!
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "click".into(),
                    arguments: r#"{"x":100,"y":50}"#.into(),
                }],
            },
            // Step 2 (now has screenshot): retries click -> succeeds!
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "click".into(),
                    arguments: r#"{"x":100,"y":50}"#.into(),
                }],
            },
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "d1".into(),
                    name: "done".into(),
                    arguments: r#"{"reply":"Clicked after inspecting screenshot."}"#.into(),
                }],
            },
        ]));

        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform.clone(),
            llm,
        )
        .with_settle_ms(0)
        .with_session_logging(false);

        let outcome = agent
            .run_turn_with_vision("Click the button", false)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            TurnOutcome::Done("Clicked after inspecting screenshot.".into())
        );
        // Only ONE click executed (the blind first attempt was blocked!).
        assert_eq!(platform.recorded_actions().len(), 1);

        // Verify annotate also refuses blind placement on skip_vision turns.
        let platform_ann = Arc::new(FakePlatform::new(vec![FakePlatform::solid_frame(
            200,
            100,
            [10, 20, 30, 255],
            "Desktop",
        )]));
        let llm_ann = Arc::new(ScriptedLlm::new(vec![
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "a1".into(),
                    name: "annotate".into(),
                    arguments: r#"{"x":50,"y":50,"label":"Look here"}"#.into(),
                }],
            },
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "a2".into(),
                    name: "annotate".into(),
                    arguments: r#"{"x":50,"y":50,"label":"Look here"}"#.into(),
                }],
            },
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "d2".into(),
                    name: "done".into(),
                    arguments: r#"{"reply":"Annotated."}"#.into(),
                }],
            },
        ]));
        let mut agent_ann = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform_ann.clone(),
            llm_ann,
        )
        .with_settle_ms(0)
        .with_session_logging(false);
        let outcome_ann = agent_ann
            .run_turn_with_vision("Point out the button", false)
            .await
            .unwrap();
        assert_eq!(outcome_ann, TurnOutcome::Done("Annotated.".into()));
        assert_eq!(platform_ann.recorded_actions().len(), 1);

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn skip_vision_press_key_captures_focus_and_enforces_mail_archive_confirmation() {
        let brain_dir = temp_brain("skip_vision_mail_safety");
        let mail_frame = FakePlatform::solid_frame(
            200,
            100,
            [25, 25, 25, 255],
            "Inbox | alice@example.com | Proton Mail",
        );
        let platform = Arc::new(FakePlatform::new(vec![mail_frame]));

        struct DenyConfirm {
            prompts: Mutex<Vec<String>>,
        }
        impl ConfirmationHandler for DenyConfirm {
            fn confirm(&self, req: &ConfirmRequest) -> ConfirmDecision {
                self.prompts
                    .lock()
                    .unwrap()
                    .push(format!("{} ({})", req.action_summary, req.reason));
                ConfirmDecision::Deny
            }
        }
        let confirm = Arc::new(DenyConfirm {
            prompts: Mutex::new(Vec::new()),
        });

        let llm = Arc::new(ScriptedLlm::new(vec![
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "k1".into(),
                    name: "press_key".into(),
                    arguments: r#"{"combo":"a"}"#.into(),
                }],
            },
            LlmResponse {
                content: None,
                tool_calls: vec![ToolCall {
                    id: "d1".into(),
                    name: "done".into(),
                    arguments: r#"{"reply":"Did not press archive."}"#.into(),
                }],
            },
        ]));

        let mut agent = Agent::new(
            test_config_with_brain(brain_dir.to_str().unwrap()),
            platform.clone(),
            llm,
        )
        .with_settle_ms(0)
        .with_session_logging(false)
        .with_confirmation_handler(confirm.clone());

        // Turn starts with skip_vision (include_initial_screenshot = false) and NO "archive" in prompt.
        let outcome = agent
            .run_turn_with_vision("Check my email status", false)
            .await
            .unwrap();
        assert_eq!(outcome, TurnOutcome::Done("Did not press archive.".into()));
        // Confirmation MUST have fired and blocked executing 'a'!
        assert_eq!(confirm.prompts.lock().unwrap().len(), 1);
        assert!(confirm.prompts.lock().unwrap()[0].contains("archive"));
        assert!(
            platform.recorded_actions().is_empty(),
            "mail archive key 'a' must NOT execute when denied"
        );

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn background_subagent_rejects_chrome_tabs_close_and_non_readonly_shell() {
        let brain_dir = temp_brain("bg_readonly_contract");

        struct InspectBgLlm {
            step: Mutex<usize>,
            seen_tool_results: Mutex<Vec<String>>,
        }
        impl LlmClient for InspectBgLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut st = self.step.lock().unwrap();
                    *st += 1;
                    for m in messages {
                        if let LlmMessage::Tool { content, .. } = m {
                            self.seen_tool_results.lock().unwrap().push(content.clone());
                        }
                    }
                    match *st {
                        1 => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![
                                ToolCall {
                                    id: "t1".into(),
                                    name: "chrome_tabs".into(),
                                    arguments: r#"{"action":"close","tab_ids":["w1t1"]}"#.into(),
                                },
                                ToolCall {
                                    id: "t2".into(),
                                    name: "run_shell".into(),
                                    arguments: r#"{"command":"gh pr merge 42"}"#.into(),
                                },
                            ],
                        }),
                        _ => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "t3".into(),
                                name: "done".into(),
                                arguments: r#"{"reply":"Verified blocks."}"#.into(),
                            }],
                        }),
                    }
                })
            }
        }

        let llm = Arc::new(InspectBgLlm {
            step: Mutex::new(0),
            seen_tool_results: Mutex::new(Vec::new()),
        });
        let allow = crate::config::default_shell_allowlist();
        let reply = run_background_subagent(
            llm.clone(),
            brain_dir.clone(),
            "Audit",
            "Test",
            &allow,
            None,
            EnabledTools::all(false),
            &[],
            &[],
        )
        .await;
        assert_eq!(reply, "Verified blocks.");

        let results = llm.seen_tool_results.lock().unwrap();
        assert!(
            results
                .iter()
                .any(|r| r.contains("read-only chrome_tabs(action='list')")),
            "expected chrome_tabs(close) rejection in {results:?}"
        );
        assert!(
            results
                .iter()
                .any(|r| r.contains("only allows known read-only shell commands")),
            "expected non-readonly run_shell rejection in {results:?}"
        );

        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn imessage_send_always_requires_confirmation_and_blocks_on_deny() {
        let brain_dir = temp_brain("imessage_confirm");
        let platform = Arc::new(FakePlatform::new(vec![]));
        let seen_results = Arc::new(Mutex::new(Vec::<String>::new()));

        struct InspectConfirmLlm {
            step: Mutex<usize>,
            seen: Arc<Mutex<Vec<String>>>,
        }
        impl LlmClient for InspectConfirmLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut st = self.step.lock().unwrap();
                    *st += 1;
                    for m in messages {
                        if let LlmMessage::Tool { content, .. } = m {
                            self.seen.lock().unwrap().push(content.clone());
                        }
                    }
                    match *st {
                        1 => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "im1".into(),
                                name: "imessage_control".into(),
                                arguments:
                                    r#"{"action":"send","contact":"Alex","text":"On my way!"}"#
                                        .into(),
                            }],
                        }),
                        _ => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "im2".into(),
                                name: "done".into(),
                                arguments: r#"{"reply":"Okay, didn't send it."}"#.into(),
                            }],
                        }),
                    }
                })
            }
        }

        let llm = Arc::new(InspectConfirmLlm {
            step: Mutex::new(0),
            seen: seen_results.clone(),
        });
        let cfg = test_config_with_brain(brain_dir.to_str().unwrap());
        // Default ConfirmationHandler is DenyAllConfirm.
        let mut agent = Agent::new(cfg, platform.clone(), llm).with_session_logging(false);
        let outcome = agent
            .run_turn_with_vision("Text Alex on my way", false)
            .await
            .unwrap();
        assert_eq!(outcome, TurnOutcome::Done("Okay, didn't send it.".into()));

        let results = seen_results.lock().unwrap();
        assert!(
            results
                .iter()
                .any(|r| r.contains("\"denied_by_user\":true")),
            "imessage_control(send) MUST be denied when ConfirmationHandler denies: {results:?}"
        );
        let _ = std::fs::remove_dir_all(brain_dir);
    }

    #[tokio::test]
    async fn cua_computer_enforces_confirmation_and_coach_mode() {
        let brain_dir = temp_brain("cua_safety");
        let platform = Arc::new(FakePlatform::new(vec![]));
        let seen_results = Arc::new(Mutex::new(Vec::<String>::new()));

        struct CuaTestLlm {
            step: Mutex<usize>,
            seen: Arc<Mutex<Vec<String>>>,
        }
        impl LlmClient for CuaTestLlm {
            fn complete<'a>(
                &'a self,
                messages: &'a [LlmMessage],
                _tools: &'a [Value],
                _is_aborted: &'a (dyn Fn() -> bool + Send + Sync),
            ) -> BoxFuture<'a, Result<LlmResponse, LlmError>> {
                Box::pin(async move {
                    let mut st = self.step.lock().unwrap();
                    *st += 1;
                    for m in messages {
                        if let LlmMessage::Tool { content, .. } = m {
                            self.seen.lock().unwrap().push(content.clone());
                        }
                    }
                    match *st {
                        1 => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "c1".into(),
                                name: "cua_computer".into(),
                                arguments: r#"{"view":1,"actions":[{"click":{"name":"Send"}}]}"#
                                    .into(),
                            }],
                        }),
                        _ => Ok(LlmResponse {
                            content: None,
                            tool_calls: vec![ToolCall {
                                id: "c2".into(),
                                name: "done".into(),
                                arguments: r#"{"reply":"Blocked send cleanly."}"#.into(),
                            }],
                        }),
                    }
                })
            }
        }

        let llm = Arc::new(CuaTestLlm {
            step: Mutex::new(0),
            seen: seen_results.clone(),
        });
        let cfg = test_config_with_brain(brain_dir.to_str().unwrap());
        let dummy_cua = Arc::new(CuaDriverClient::with_binary(
            std::path::PathBuf::from("/nonexistent/cua-driver"),
            false,
        ));
        let mut agent = Agent::new(cfg, platform, llm)
            .with_cua_driver(Some(dummy_cua))
            .with_session_logging(false);
        let outcome = agent
            .run_turn_with_vision("Draft an email", false)
            .await
            .unwrap();
        assert_eq!(outcome, TurnOutcome::Done("Blocked send cleanly.".into()));

        let results = seen_results.lock().unwrap();
        assert!(
            results
                .iter()
                .any(|r| r.contains("\"denied_by_user\":true")),
            "cua_computer destructive click MUST require confirmation: {results:?}"
        );
        let _ = std::fs::remove_dir_all(brain_dir);
    }
}
