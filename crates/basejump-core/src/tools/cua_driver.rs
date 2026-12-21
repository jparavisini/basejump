use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};

use crate::config::CuaDriverConfig;
use crate::policy::evaluate_shell_risk;
use crate::tools::truncate_output;

#[derive(Debug, Error)]
pub enum CuaDriverError {
    #[error("cua-driver binary not found")]
    NotInstalled,
    #[error("cua-driver action aborted")]
    Aborted,
    #[error("cua-driver timed out after {0}s")]
    Timeout(u64),
    #[error("cua-driver process error: {0}")]
    Process(String),
    #[error("cua-driver protocol error: {0}")]
    Protocol(String),
}

#[derive(Debug, Clone)]
pub struct CuaToolOutput {
    pub text: String,
    pub images: Vec<String>,
    pub is_error: bool,
}

struct McpStdioProcess {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

/// Persistent cross-OS async stdio MCP client for `cua-driver` (trycua/cua v0.81+).
///
/// Owns process lifecycle, MCP `2025-06-18` handshake, automatic reconnect on broken pipe,
/// abort-aware RPC waiting, PNG->JPEG image downscaling, and active target app tracking so
/// Basejump's destructive-action safety gates apply uniformly to `cua_apps`, `cua_computer`,
/// and `cua_browser` on macOS, Windows, and Linux (including Omarchy/Hyprland).
pub struct CuaDriverClient {
    binary: PathBuf,
    foreground: bool,
    process: AsyncMutex<Option<McpStdioProcess>>,
    selected_app: StdMutex<Option<String>>,
}

impl CuaDriverClient {
    pub fn from_config(cfg: &CuaDriverConfig) -> Option<Self> {
        if !cfg.enabled {
            return None;
        }
        let binary = resolve_cua_driver_binary(cfg.binary.as_deref())?;
        info!(binary = %binary.display(), foreground = cfg.foreground, "cua-driver MCP backend enabled");
        Some(Self {
            binary,
            foreground: cfg.foreground,
            process: AsyncMutex::new(None),
            selected_app: StdMutex::new(None),
        })
    }

    #[cfg(test)]
    pub fn with_binary(binary: PathBuf, foreground: bool) -> Self {
        Self {
            binary,
            foreground,
            process: AsyncMutex::new(None),
            selected_app: StdMutex::new(None),
        }
    }

    pub fn binary_path(&self) -> &Path {
        &self.binary
    }

    pub fn selected_app_name(&self) -> Option<String> {
        self.selected_app.lock().ok().and_then(|g| g.clone())
    }

    fn record_selected_app_from_text(&self, text: &str) {
        if let Some(app) = parse_selected_app_name(text)
            && let Ok(mut slot) = self.selected_app.lock()
        {
            *slot = Some(app);
        }
    }

    async fn spawn_and_handshake(&self) -> Result<McpStdioProcess, CuaDriverError> {
        let mut cmd = Command::new(&self.binary);
        cmd.arg("mcp");
        if self.foreground {
            cmd.arg("--foreground");
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            CuaDriverError::Process(format!("failed to spawn {}: {e}", self.binary.display()))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CuaDriverError::Process("missing child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CuaDriverError::Process("missing child stdout".into()))?;

        let mut proc = McpStdioProcess {
            _child: child,
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 1,
        };

        let init_req = json!({
            "jsonrpc": "2.0",
            "id": proc.next_id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {
                    "name": "basejump",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        });
        proc.next_id += 1;

        let resp = send_rpc_line(&mut proc, &init_req, Duration::from_secs(10), &|| false).await?;
        if let Some(err) = resp.get("error") {
            return Err(CuaDriverError::Protocol(format!("initialize error: {err}")));
        }

        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        write_json_line(&mut proc.stdin, &notif).await?;
        debug!(binary = %self.binary.display(), "cua-driver MCP stdio session initialized");
        Ok(proc)
    }

    /// Invokes a `cua-driver` MCP tool (`apps`, `computer`, or `browser`) with abort monitoring,
    /// one automatic reconnect on broken pipe, and PNG->JPEG downscaling of returned images.
    pub async fn call_tool(
        &self,
        mcp_tool_name: &str,
        arguments: Value,
        max_image_width: u32,
        jpeg_quality: u8,
        is_aborted: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<CuaToolOutput, CuaDriverError> {
        if is_aborted() {
            return Err(CuaDriverError::Aborted);
        }

        let mut guard = self.process.lock().await;
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(self.spawn_and_handshake().await?);
            }
            let proc = guard.as_mut().unwrap();
            let req_id = proc.next_id;
            proc.next_id += 1;
            let req = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/call",
                "params": {
                    "name": mcp_tool_name,
                    "arguments": arguments,
                }
            });

            match send_rpc_line(proc, &req, Duration::from_secs(25), is_aborted).await {
                Ok(resp) => {
                    if let Some(err) = resp.get("error") {
                        return Err(CuaDriverError::Protocol(format!(
                            "RPC error from {mcp_tool_name}: {err}"
                        )));
                    }
                    let result = resp.get("result").cloned().unwrap_or(Value::Null);
                    let parsed = parse_mcp_tool_result(&result, max_image_width, jpeg_quality);
                    if mcp_tool_name == "apps" && !parsed.is_error {
                        self.record_selected_app_from_text(&parsed.text);
                    }
                    return Ok(parsed);
                }
                Err(CuaDriverError::Aborted) => return Err(CuaDriverError::Aborted),
                Err(e) if attempt == 0 => {
                    warn!(tool = mcp_tool_name, error = %e, "cua-driver stdio session failed; reconnecting once");
                    *guard = None;
                }
                Err(e) => {
                    *guard = None;
                    return Err(e);
                }
            }
        }
        Err(CuaDriverError::Process(
            "cua-driver reconnect failed".into(),
        ))
    }
}

async fn write_json_line(stdin: &mut ChildStdin, payload: &Value) -> Result<(), CuaDriverError> {
    let mut bytes = serde_json::to_vec(payload)
        .map_err(|e| CuaDriverError::Protocol(format!("serialize JSON-RPC: {e}")))?;
    bytes.push(b'\n');
    stdin
        .write_all(&bytes)
        .await
        .map_err(|e| CuaDriverError::Process(format!("stdin write failed: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| CuaDriverError::Process(format!("stdin flush failed: {e}")))?;
    Ok(())
}

async fn send_rpc_line(
    proc: &mut McpStdioProcess,
    req: &Value,
    timeout: Duration,
    is_aborted: &(dyn Fn() -> bool + Send + Sync),
) -> Result<Value, CuaDriverError> {
    let expected_id = req.get("id").cloned();
    write_json_line(&mut proc.stdin, req).await?;

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if is_aborted() {
            return Err(CuaDriverError::Aborted);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(CuaDriverError::Timeout(timeout.as_secs()));
        }
        let slice = (deadline - now).min(Duration::from_millis(50));
        let mut line = String::new();
        match tokio::time::timeout(slice, proc.stdout.read_line(&mut line)).await {
            Err(_) => continue,
            Ok(Err(e)) => {
                return Err(CuaDriverError::Process(format!("stdout read failed: {e}")));
            }
            Ok(Ok(0)) => {
                return Err(CuaDriverError::Process(
                    "cua-driver MCP server exited unexpectedly (EOF)".into(),
                ));
            }
            Ok(Ok(_)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let parsed: Value = serde_json::from_str(trimmed)
                    .map_err(|e| CuaDriverError::Protocol(format!("invalid JSON-RPC line: {e}")))?;
                // Skip asynchronous server notifications (no `id` field).
                if parsed.get("id").is_none() {
                    continue;
                }
                if expected_id.is_some() && parsed.get("id") != expected_id.as_ref() {
                    continue;
                }
                return Ok(parsed);
            }
        }
    }
}

fn parse_mcp_tool_result(result: &Value, max_image_width: u32, jpeg_quality: u8) -> CuaToolOutput {
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let mut texts = Vec::new();
    let mut images = Vec::new();

    if let Some(items) = result.get("content").and_then(|v| v.as_array()) {
        for item in items {
            match item.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str())
                        && !t.trim().is_empty()
                    {
                        texts.push(t.trim().to_string());
                    }
                }
                Some("image") => {
                    if let Some(b64) = item.get("data").and_then(|v| v.as_str()) {
                        let mime = item
                            .get("mimeType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png");
                        match compact_mcp_image_to_jpeg_data_url(
                            b64,
                            mime,
                            max_image_width,
                            jpeg_quality,
                        ) {
                            Ok(url) => images.push(url),
                            Err(e) => {
                                warn!(error = %e, "failed to compact cua-driver image; passing raw data URL");
                                images.push(format!("data:{mime};base64,{b64}"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let joined = if texts.is_empty() {
        result.to_string()
    } else {
        texts.join("\n")
    };
    CuaToolOutput {
        text: truncate_output(&joined, 10_000),
        images,
        is_error,
    }
}

/// Converts a base64 PNG/JPEG from `cua-driver` into a downscaled JPEG data URL so the vision
/// planner stays fast and within token budgets.
pub fn compact_mcp_image_to_jpeg_data_url(
    b64: &str,
    mime: &str,
    max_width: u32,
    jpeg_quality: u8,
) -> Result<String, String> {
    let raw_bytes = BASE64
        .decode(b64.trim())
        .map_err(|e| format!("base64 decode failed: {e}"))?;
    let dyn_img = image::load_from_memory(&raw_bytes)
        .map_err(|e| format!("image decode ({mime}) failed: {e}"))?;
    let resized = if max_width > 0 && dyn_img.width() > max_width {
        let new_h = ((dyn_img.height() as f64) * (max_width as f64 / dyn_img.width() as f64))
            .round()
            .max(1.0) as u32;
        dyn_img.resize_exact(max_width, new_h, FilterType::Triangle)
    } else {
        dyn_img
    };
    let rgb = resized.to_rgb8();
    let mut out = Cursor::new(Vec::new());
    let mut enc = JpegEncoder::new_with_quality(&mut out, jpeg_quality.clamp(40, 95));
    enc.encode_image(&rgb)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(format!(
        "data:image/jpeg;base64,{}",
        BASE64.encode(out.into_inner())
    ))
}

fn parse_selected_app_name(text: &str) -> Option<String> {
    // Matches "Selected Google Chrome (pid 15805)." or "Launched and selected Slack (pid 123)."
    for prefix in ["Selected ", "Launched and selected "] {
        if let Some(rest) = text.strip_prefix(prefix) {
            let name = rest.split(" (pid ").next().unwrap_or("").trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

/// Discovers the installed `cua-driver` binary across user overrides, standard install paths,
/// macOS app bundles, and `PATH`.
pub fn resolve_cua_driver_binary(explicit: Option<&str>) -> Option<PathBuf> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let expanded = expand_tilde(raw);
        if expanded.is_file() {
            return Some(expanded);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/bin/cua-driver"));
        candidates.push(home.join(".cargo/bin/cua-driver"));
    }
    #[cfg(target_os = "macos")]
    {
        candidates.push(PathBuf::from(
            "/Applications/CuaDriver.app/Contents/MacOS/cua-driver",
        ));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/cua-driver"));
    candidates.push(PathBuf::from("/usr/local/bin/cua-driver"));
    candidates.push(PathBuf::from("/usr/bin/cua-driver"));

    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.push(dir.join("cua-driver"));
        }
    }

    candidates.into_iter().find(|p| p.is_file())
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Returns true if a `cua_*` tool call mutates desktop/browser state (blocked in Coach Mode).
pub fn is_cua_action_mutating(tool_name: &str, args: &Value) -> bool {
    match tool_name {
        "cua_apps" => args
            .get("launch")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.trim().is_empty()),
        "cua_computer" => {
            args.get("actions")
                .and_then(|v| v.as_array())
                .is_some_and(|arr| !arr.is_empty())
                || args.get("replay").is_some()
        }
        "cua_browser" => {
            let act = args
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            !matches!(act, "get_browser_state" | "page")
        }
        _ => false,
    }
}

/// Inspects a batched `cua_computer` call against Basejump's destructive-action safety rules
/// (dangerous button/menu names, quit shortcuts, messaging Enter/Return send keys, dangerous text).
pub fn evaluate_cua_computer_risk(
    args: &Value,
    selected_app: Option<&str>,
    user_prompt: &str,
) -> Option<String> {
    let actions = args.get("actions").and_then(|v| v.as_array())?;
    let prompt_lower = user_prompt.to_ascii_lowercase();
    let app_lower = selected_app.unwrap_or("").to_ascii_lowercase();
    let in_messaging = matches!(app_lower.as_str(), "messages" | "slack" | "signal");
    let explicit_send_intent = prompt_lower.contains("send")
        || prompt_lower.contains("reply")
        || prompt_lower.contains("respond")
        || prompt_lower.starts_with("text ")
        || prompt_lower.contains(" text ")
        || prompt_lower.starts_with("message ")
        || prompt_lower.starts_with("tell ")
        || prompt_lower.contains(" tell ");

    let always_confirm_labels = [
        "delete permanently",
        "empty trash",
        "erase",
        "pay now",
        "place order",
        "submit payment",
        "wire transfer",
        "archive all",
        "move all",
        "unsubscribe",
        "mark as spam",
        "report spam",
        "confirm",
        "send",
        "delete",
    ];

    for act in actions {
        let Some(obj) = act.as_object() else {
            continue;
        };
        for kind in ["click", "double_click", "right_click"] {
            if let Some(name) = obj
                .get(kind)
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
            {
                let lower = name.to_ascii_lowercase();
                for kw in always_confirm_labels {
                    if lower.contains(kw) {
                        return Some(format!(
                            "cua_computer {kind} on destructive control '{name}'"
                        ));
                    }
                }
                if lower.contains("archive") && !prompt_lower.contains("archive") {
                    return Some(format!(
                        "cua_computer {kind} on '{name}' without explicit 'archive' instruction"
                    ));
                }
            }
        }
        if let Some(menu) = obj.get("menu") {
            let menu_str = menu.to_string().to_ascii_lowercase();
            for kw in ["quit", "delete", "erase", "empty trash", "send"] {
                if menu_str.contains(kw) {
                    return Some(format!("cua_computer invoking destructive menu '{kw}'"));
                }
            }
        }
        if let Some(sc) = obj.get("shortcut") {
            let sc_str = sc.to_string().to_ascii_lowercase();
            if (sc_str.contains("cmd") || sc_str.contains("super") || sc_str.contains("command"))
                && (sc_str.contains("\"q\"") || sc_str.contains("+q"))
            {
                return Some("cua_computer quitting application via Cmd+Q".into());
            }
            if in_messaging
                && !explicit_send_intent
                && (sc_str.contains("return") || sc_str.contains("enter"))
            {
                return Some(format!(
                    "cua_computer pressing Return/Enter in {} without explicit send/reply instruction",
                    selected_app.unwrap_or("messaging app")
                ));
            }
        }
        if let Some(key) = obj.get("key").and_then(|v| v.as_str()) {
            let k = key.to_ascii_lowercase();
            if in_messaging && !explicit_send_intent && matches!(k.as_str(), "return" | "enter") {
                return Some(format!(
                    "cua_computer pressing '{key}' in {} without explicit send/reply instruction",
                    selected_app.unwrap_or("messaging app")
                ));
            }
        }
        for text_key in ["type", "set", "insert"] {
            if let Some(val) = obj.get(text_key) {
                let txt = val
                    .as_str()
                    .or_else(|| val.get("value").and_then(|v| v.as_str()))
                    .or_else(|| val.get("text").and_then(|v| v.as_str()))
                    .unwrap_or("");
                if let Some(reason) = evaluate_shell_risk(txt) {
                    return Some(reason);
                }
            }
        }
    }
    None
}

/// Inspects a `cua_browser` call against Basejump's destructive-action safety rules.
pub fn evaluate_cua_browser_risk(args: &Value, _user_prompt: &str) -> Option<String> {
    let act = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    match act {
        "browser_download" => Some("downloading a file via cua_browser".into()),
        "browser_set_input_files" => Some("uploading local file(s) via cua_browser".into()),
        "browser_dialog" => {
            let dlg = args
                .get("arguments")
                .and_then(|v| v.get("action"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if dlg.eq_ignore_ascii_case("accept") {
                Some("accepting browser confirmation dialog via cua_browser".into())
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn cua_apps_tool_def(readonly_only: bool) -> Value {
    let desc = if readonly_only {
        "List running desktop applications with visible windows and their PIDs via cua-driver (cross-OS macOS & Linux/Hyprland, read-only)."
    } else {
        "Cua Driver (cross-OS macOS & Linux/Hyprland): list apps with visible windows ({}), select an app by PID for `cua_computer` ({select: PID}), or launch and select an app ({launch: 'Name'}) in the background without stealing focus."
    };
    let props = if readonly_only {
        json!({})
    } else {
        json!({
            "select": {
                "type": "integer",
                "minimum": 1,
                "description": "Process ID from cua_apps({}) to target with cua_computer"
            },
            "launch": {
                "type": "string",
                "minLength": 1,
                "description": "App name to launch and select in the background"
            }
        })
    };
    json!({
        "type": "function",
        "function": {
            "name": "cua_apps",
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": props
            }
        }
    })
}

pub fn cua_computer_tool_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "cua_computer",
            "description": "Cua Driver live background control of the app selected with `cua_apps`. Call with `{}` (or `{window, query}`) to observe a window screenshot + numbered AX controls (`[0]`, `[1]`, ...). Then submit up to 12 batched actions with the returned single-use `view` ID: e.g. `{view: 1, actions: [{set: {row: 0, value: 'multi-line text'}}, {click: {row: 2}}]}`. Prefer `set` for replacing text/dropdowns (instant AX write, ideal for emails/forms/editors) and `click` by `row` or `name` over fragile pixel clicks.",
            "parameters": {
                "type": "object",
                "properties": {
                    "window": {
                        "type": "integer",
                        "description": "Optional window_id to observe when the app has multiple windows"
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional filter query for accessibility controls in the observed window"
                    },
                    "view": {
                        "type": "integer",
                        "description": "Single-use view number returned by the latest cua_computer observation (required when sending actions)"
                    },
                    "actions": {
                        "type": "array",
                        "maxItems": 12,
                        "description": "Ordered batch of up to 12 actions (each object has ONE key: click, double_click, right_click, hover, drag, scroll, set, type, insert, key, shortcut, menu, expect)",
                        "items": { "type": "object" }
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 10000,
                        "description": "Optional settle wait before observing"
                    },
                    "wait_for": {
                        "type": "object",
                        "description": "Optional condition to wait for before observing"
                    },
                    "image_only": {
                        "type": "boolean",
                        "description": "Return only the screenshot without the control tree"
                    }
                }
            }
        }
    })
}

pub fn cua_browser_tool_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "cua_browser",
            "description": "Cua Driver live browser protocol (CDP) automation for web apps (email, docs, dashboards, etc.). Pass `action` and `arguments`: e.g. `browser_prepare`, `get_browser_state`, `browser_navigate`, `browser_click`, `browser_type`, `browser_select`, `browser_pointer`, `browser_dialog`, `page`.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "page",
                            "get_browser_state",
                            "browser_prepare",
                            "browser_navigate",
                            "browser_motion_policy",
                            "browser_click",
                            "browser_type",
                            "browser_select",
                            "browser_dialog",
                            "browser_set_input_files",
                            "browser_download",
                            "browser_pointer"
                        ]
                    },
                    "arguments": {
                        "type": "object",
                        "description": "Arguments for the selected browser action"
                    }
                },
                "required": ["action"]
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_selected_app_and_evaluates_cua_risks() {
        assert_eq!(
            parse_selected_app_name("Selected Slack (pid 63848). Observe it with computer({})."),
            Some("Slack".to_string())
        );
        assert_eq!(
            parse_selected_app_name("Launched and selected Messages (pid 123)."),
            Some("Messages".to_string())
        );

        // Destructive button clicks require confirmation.
        assert!(
            evaluate_cua_computer_risk(
                &json!({ "view": 1, "actions": [{ "click": { "name": "Send" } }] }),
                Some("Google Chrome"),
                "draft the email"
            )
            .is_some()
        );
        // Pressing Return in Slack without explicit send/reply intent requires confirmation.
        assert!(
            evaluate_cua_computer_risk(
                &json!({ "view": 1, "actions": [{ "key": "Return" }] }),
                Some("Slack"),
                "read the latest message from Garrett"
            )
            .is_some()
        );
        // Allowed when user explicitly asked to reply.
        assert!(
            evaluate_cua_computer_risk(
                &json!({ "view": 1, "actions": [{ "key": "Return" }] }),
                Some("Slack"),
                "reply to Garrett saying sounds good"
            )
            .is_none()
        );
        // Dangerous shell text in set/type requires confirmation.
        assert!(
            evaluate_cua_computer_risk(
                &json!({ "view": 1, "actions": [{ "set": { "row": 0, "value": "rm -rf /tmp/data" } }] }),
                Some("Rex"),
                "clean up"
            )
            .is_some()
        );
        // Normal observation / safe click passes.
        assert!(evaluate_cua_computer_risk(&json!({}), Some("Slack"), "check slack").is_none());
        assert!(
            evaluate_cua_computer_risk(
                &json!({ "view": 1, "actions": [{ "click": { "name": "New message" } }] }),
                Some("Google Chrome"),
                "start a new message"
            )
            .is_none()
        );

        // Browser risk checks.
        assert!(
            evaluate_cua_browser_risk(
                &json!({ "action": "browser_download", "arguments": {} }),
                ""
            )
            .is_some()
        );
        assert!(
            evaluate_cua_browser_risk(
                &json!({ "action": "get_browser_state", "arguments": {} }),
                ""
            )
            .is_none()
        );
    }

    #[test]
    fn compacts_png_base64_to_jpeg_data_url() {
        let img = image::RgbImage::from_fn(32, 16, |x, y| {
            image::Rgb([(x * 8) as u8, (y * 16) as u8, 128])
        });
        let mut png_bytes = Cursor::new(Vec::new());
        img.write_to(&mut png_bytes, image::ImageFormat::Png)
            .unwrap();
        let b64 = BASE64.encode(png_bytes.into_inner());
        let data_url = compact_mcp_image_to_jpeg_data_url(&b64, "image/png", 16, 80).unwrap();
        assert!(data_url.starts_with("data:image/jpeg;base64,"));
        let decoded_jpg = BASE64
            .decode(data_url.strip_prefix("data:image/jpeg;base64,").unwrap())
            .unwrap();
        let loaded = image::load_from_memory(&decoded_jpg).unwrap();
        assert_eq!(loaded.width(), 16);
        assert_eq!(loaded.height(), 8);
    }

    #[tokio::test]
    async fn stdio_mcp_client_handshakes_and_calls_mock_server() {
        let dir = std::env::temp_dir().join(format!(
            "basejump-cua-mock-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script_path = dir.join("mock-cua-driver");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}}\n'
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"Selected Slack (pid 999). Observe it with computer({})."}]}}\n'
      ;;
  esac
done
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let client = CuaDriverClient::with_binary(script_path, false);
        let out = client
            .call_tool("apps", json!({ "select": 999 }), 1280, 75, &|| false)
            .await
            .unwrap();
        assert!(!out.is_error);
        assert!(out.text.contains("Selected Slack (pid 999)"));
        assert_eq!(client.selected_app_name().as_deref(), Some("Slack"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
