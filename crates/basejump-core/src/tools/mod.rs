pub mod chrome;
pub mod cua_driver;
pub mod imessage;
pub mod rex;
pub mod spotify;
pub mod things;

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::{CoordinateSpace, ToolsConfig};

pub use chrome::{
    run_chrome_focus, run_chrome_focus_with_markers, run_chrome_go_to_inbox,
    run_chrome_go_to_inbox_with_config, run_chrome_tabs_close, run_chrome_tabs_list,
    run_chrome_tabs_list_with_markers, run_chrome_web_search, run_chrome_web_search_with_markers,
    url_encode_query,
};
pub use cua_driver::{
    CuaDriverClient, CuaDriverError, CuaToolOutput, evaluate_cua_browser_risk,
    evaluate_cua_computer_risk, is_cua_action_mutating, resolve_cua_driver_binary,
};
pub use imessage::{
    format_imessage_recent_briefing, list_recent_imessage_chats, run_imessage_readonly,
    send_imessage,
};
pub use rex::{
    RexSessionInfo, RexSessionsResult, focus_rex_session, list_all_rex_sessions,
    list_rex_sessions_with_warnings, run_rex_control, run_rex_control_with_platform,
};
pub use spotify::{
    SpotifyQuickAction, get_spotify_status, run_spotify_control, run_spotify_quick_action,
};
pub use things::{
    ThingsItem, ThingsView, format_things_briefing, list_things_view, run_things_control,
};

fn tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters
        }
    })
}

/// Resolved set of optional built-in desktop integrations enabled on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnabledTools {
    pub chrome: bool,
    pub rex: bool,
    pub things: bool,
    pub spotify: bool,
    pub imessage: bool,
    pub cua_driver: bool,
}

impl EnabledTools {
    /// Resolves each optional integration from explicit `[tools]` config overrides or local
    /// installation auto-detection so users only expose tools that actually exist on their system.
    pub fn resolve(cfg: &ToolsConfig, cua_driver_available: bool) -> Self {
        let is_macos = cfg!(target_os = "macos");
        let chrome = cfg
            .chrome
            .unwrap_or_else(|| is_macos && Path::new("/Applications/Google Chrome.app").exists());
        let rex = cfg.rex.unwrap_or_else(|| cli_binary_exists("rex"));
        let things = cfg
            .things
            .unwrap_or_else(|| is_macos && cli_binary_exists("things"));
        let spotify = cfg
            .spotify
            .unwrap_or_else(|| is_macos && Path::new("/Applications/Spotify.app").exists());
        let imessage = cfg.imessage.unwrap_or_else(|| {
            is_macos
                && dirs::home_dir()
                    .map(|h| h.join("Library/Messages").is_dir())
                    .unwrap_or(false)
        });
        Self {
            chrome,
            rex,
            things,
            spotify,
            imessage,
            cua_driver: cua_driver_available,
        }
    }

    /// Convenience helper enabling all built-in desktop tools (useful in tests).
    pub fn all(cua_driver: bool) -> Self {
        Self {
            chrome: true,
            rex: true,
            things: true,
            spotify: true,
            imessage: true,
            cua_driver,
        }
    }
}

fn cli_binary_exists(name: &str) -> bool {
    for dir in std::env::split_paths(&expanded_cli_path()) {
        if dir.join(name).is_file() {
            return true;
        }
    }
    false
}

/// Generates the strict OpenAI function-calling schema co-located with tool implementations.
/// Mode-switches pointer tools between raw coordinates and semantic `target` descriptions
/// when a dedicated `[grounder]` is configured, eliminating schema ambiguity.
pub fn tool_definitions(
    grounder_enabled: bool,
    cua_driver_enabled: bool,
    space: CoordinateSpace,
    shell_allowlist: &[String],
) -> Vec<Value> {
    tool_definitions_for_enabled(
        grounder_enabled,
        EnabledTools::all(cua_driver_enabled),
        space,
        shell_allowlist,
        &[],
    )
}

pub fn tool_definitions_for_enabled(
    grounder_enabled: bool,
    enabled: EnabledTools,
    space: CoordinateSpace,
    shell_allowlist: &[String],
    rex_remote_servers: &[String],
) -> Vec<Value> {
    let coord_hint = match space {
        CoordinateSpace::Pixels => "X/Y pixel coordinate in the latest screenshot image",
        CoordinateSpace::Norm1000 => "Normalized coordinate on a 0..1000 scale",
    };

    let mut tools = Vec::new();
    if grounder_enabled {
        tools.push(tool(
            "click",
            "Click a UI element described visually.",
            json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string", "description": "Visual description of the UI element to click" },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "count": { "type": "integer", "minimum": 1, "maximum": 3 }
                },
                "required": ["target"]
            }),
        ));
        tools.push(tool(
            "drag",
            "Drag from one visual UI target to another.",
            json!({
                "type": "object",
                "properties": {
                    "from_target": { "type": "string" },
                    "to_target": { "type": "string" }
                },
                "required": ["from_target", "to_target"]
            }),
        ));
        tools.push(tool(
            "scroll",
            "Scroll at a visual UI target.",
            json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "dx": { "type": "integer" },
                    "dy": { "type": "integer", "description": "Negative scrolls down, positive scrolls up" }
                },
                "required": ["target", "dx", "dy"]
            }),
        ));
    } else {
        tools.push(tool(
            "click",
            &format!("Click at a screen coordinate ({coord_hint})."),
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": coord_hint },
                    "y": { "type": "number", "description": coord_hint },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "count": { "type": "integer", "minimum": 1, "maximum": 3 }
                },
                "required": ["x", "y"]
            }),
        ));
        tools.push(tool(
            "drag",
            &format!("Click and drag between two coordinates ({coord_hint})."),
            json!({
                "type": "object",
                "properties": {
                    "x1": { "type": "number" },
                    "y1": { "type": "number" },
                    "x2": { "type": "number" },
                    "y2": { "type": "number" }
                },
                "required": ["x1", "y1", "x2", "y2"]
            }),
        ));
        tools.push(tool(
            "scroll",
            &format!("Scroll at a coordinate ({coord_hint})."),
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "dx": { "type": "integer" },
                    "dy": { "type": "integer", "description": "Negative scrolls down, positive scrolls up" }
                },
                "required": ["x", "y", "dx", "dy"]
            }),
        ));
    }

    tools.extend([
        tool(
            "type_text",
            "Type literal text into the currently focused element.",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }),
        ),
        tool(
            "press_key",
            "Press a key or chord (e.g. 'Return', 'Escape', 'cmd+l', 'ctrl+c', 'shift+tab').",
            json!({
                "type": "object",
                "properties": {
                    "combo": { "type": "string" }
                },
                "required": ["combo"]
            }),
        ),
        tool(
            "open_app",
            "Launch or focus an application by name.",
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string" }
                },
                "required": ["name"]
            }),
        ),
        tool(
            "ui_elements",
            "Inspect visible interactive WCAG/Accessibility elements (checkboxes, buttons, links, tabs, textboxes, menuitems, rows) in the frontmost window — including Chrome web pages — returning compact IDs (`e1`, `e2`, ...), ARIA labels, and checked/selected states. Prefer this over guessing pixel clicks when selecting multiple items or clicking buttons in Chrome or desktop apps.",
            json!({
                "type": "object",
                "properties": {
                    "role": {
                        "type": "string",
                        "enum": ["checkbox", "button", "link", "textbox", "tab", "menuitem", "radio", "switch", "combobox", "row"],
                        "description": "Optional WCAG role filter"
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive filter matched against element labels/text (e.g. 'USPS' or 'Archive')"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "description": "Max elements to return (default 80)"
                    }
                }
            }),
        ),
        tool(
            "ui_act",
            "Act on one or more element IDs from the latest `ui_elements` snapshot in a single fast batch (e.g. toggle 8 checkboxes at once). Uses native AXPress with automatic exact-center click fallback.",
            json!({
                "type": "object",
                "properties": {
                    "ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Element IDs from the latest ui_elements result (e.g. ['e1', 'e2', 'e3'])"
                    },
                    "action": {
                        "type": "string",
                        "enum": ["press", "click", "focus"],
                        "description": "Default 'press' (native AXPress with click fallback); use 'click' to force a real click at the element's exact center"
                    }
                },
                "required": ["ids"]
            }),
        ),
    ]);

    if enabled.chrome {
        tools.push(chrome::chrome_focus_tool_def());
        tools.push(chrome::chrome_tabs_tool_def(false));
    }
    if enabled.rex {
        tools.push(rex::rex_control_tool_def(false, rex_remote_servers));
    }
    if enabled.things {
        tools.push(things::things_control_tool_def(false));
    }
    if enabled.spotify {
        tools.push(spotify::spotify_control_tool_def(false));
    }
    if enabled.imessage {
        tools.push(imessage::imessage_control_tool_def(false));
    }
    if enabled.cua_driver {
        tools.push(cua_driver::cua_apps_tool_def(false));
        tools.push(cua_driver::cua_computer_tool_def());
        tools.push(cua_driver::cua_browser_tool_def());
    }

    tools.extend([
        tool(
            "spawn_background",
            "Launch a non-blocking background subagent (CLI & web/brain tools only — never touches mouse or keyboard) for slow research, PDF parsing, multi-item lookups, or batch shell work so you can reply immediately and stay free while it finishes.",
            json!({
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Short 2-5 word label shown in the HUD notification when done (e.g. 'Docs lookup')"
                    },
                    "task": {
                        "type": "string",
                        "description": "Complete self-contained instructions for the background worker including any URLs, file paths, or queries"
                    }
                },
                "required": ["title", "task"]
            }),
        ),
        tool(
            "run_shell",
            &format!(
                "Run a fast local CLI command and return stdout/stderr. Harness-enforced allowlist ONLY: [{}]. Prefer dedicated built-in tools when available. Any other executable is blocked.",
                shell_allowlist.join(", ")
            ),
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command using only allowlisted executables" }
                },
                "required": ["command"]
            }),
        ),
        tool(
            "annotate",
            &format!("Draw a visual highlight, circle, directional arrow, or pinned coaching note directly on screen ({coord_hint}) to point out a UI element or guide the user without clicking."),
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "description": coord_hint },
                    "y": { "type": "number", "description": coord_hint },
                    "width": { "type": "number", "description": "Optional box/circle width in same coordinate space" },
                    "height": { "type": "number", "description": "Optional box/circle height in same coordinate space" },
                    "shape": {
                        "type": "string",
                        "enum": ["box", "circle", "arrow", "note"],
                        "description": "Visual style: 'box' (default frame), 'circle' (highlight ring), 'arrow' (pointer from x,y to to_x,to_y), or 'note' (pinned text card)"
                    },
                    "to_x": { "type": "number", "description": "Arrow tip X coordinate (for shape='arrow')" },
                    "to_y": { "type": "number", "description": "Arrow tip Y coordinate (for shape='arrow')" },
                    "label": { "type": "string", "description": "Short callout or coaching note to display" }
                },
                "required": ["x", "y", "label"]
            }),
        ),
        tool(
            "clear_annotations",
            "Clear all on-screen visual annotations.",
            json!({
                "type": "object",
                "properties": {}
            }),
        ),
        tool(
            "wait",
            "Wait for UI/network activity and capture a fresh screenshot.",
            json!({
                "type": "object",
                "properties": {
                    "ms": { "type": "integer", "minimum": 100, "maximum": 5000 }
                },
                "required": ["ms"]
            }),
        ),
        tool(
            "load_skill",
            "Load full instructions for a skill listed in AVAILABLE SKILLS.",
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Skill name from the catalog" }
                },
                "required": ["name"]
            }),
        ),
        tool(
            "read_memory",
            "Read a Markdown note inside brain_dir (e.g. 'memory/workflows.md' or 'apps/chrome.md').",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                },
                "required": ["path"]
            }),
        ),
        tool(
            "write_memory",
            "Write or append a Markdown note strictly inside brain_dir (.md files only).",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "append": { "type": "boolean" }
                },
                "required": ["path", "content"]
            }),
        ),
        tool(
            "say",
            "Share a brief progress update with the user while continuing the task.",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" }
                },
                "required": ["text"]
            }),
        ),
        tool(
            "ask",
            "Ask the user a clarifying question and pause waiting for their reply.",
            json!({
                "type": "object",
                "properties": {
                    "question": { "type": "string" }
                },
                "required": ["question"]
            }),
        ),
        tool(
            "done",
            "Finish the current turn and reply directly TO the user in natural first-person speech (e.g. \"Hey, yeah I'm here.\" or \"Done — archived all 4 USPS emails.\"). Never write third-person logs or internal thoughts. When `reply` includes a multi-line breakdown or list of work done for the screen, also pass a brief `spoken` string (e.g. \"Done.\" or \"Archived those.\") so voice playback stays crisp instead of reading the whole list aloud.",
            json!({
                "type": "object",
                "properties": {
                    "reply": {
                        "type": "string",
                        "description": "Direct, natural first-person response shown on screen (may include concise bullet breakdowns)"
                    },
                    "spoken": {
                        "type": "string",
                        "description": "Optional ultra-brief spoken version (1–6 words, e.g. 'Done.' or 'Archived 4 emails.') when `reply` is a long summary or list"
                    }
                },
                "required": ["reply"]
            }),
        ),
    ]);

    tools
}

/// Non-GUI tool subset for `spawn_background` subagents (read-only desktop integrations +
/// CLI, brain, and `done` — never touches mouse, keyboard, or window focus).
pub fn background_tool_definitions(
    shell_allowlist: &[String],
    cua_driver_enabled: bool,
) -> Vec<Value> {
    background_tool_definitions_for_enabled(
        shell_allowlist,
        EnabledTools::all(cua_driver_enabled),
        &[],
    )
}

pub fn background_tool_definitions_for_enabled(
    shell_allowlist: &[String],
    enabled: EnabledTools,
    rex_remote_servers: &[String],
) -> Vec<Value> {
    let mut tools = Vec::new();
    if enabled.rex {
        tools.push(rex::rex_control_tool_def(true, rex_remote_servers));
    }
    if enabled.things {
        tools.push(things::things_control_tool_def(true));
    }
    if enabled.chrome {
        tools.push(chrome::chrome_tabs_tool_def(true));
    }
    if enabled.spotify {
        tools.push(spotify::spotify_control_tool_def(true));
    }
    if enabled.imessage {
        tools.push(imessage::imessage_control_tool_def(true));
    }
    if enabled.cua_driver {
        tools.push(cua_driver::cua_apps_tool_def(true));
    }
    tools.extend([
        tool(
            "run_shell",
            &format!(
                "Run a fast local CLI command. Harness-enforced allowlist ONLY: [{}]. Never run destructive commands.",
                shell_allowlist.join(", ")
            ),
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" }
                },
                "required": ["command"]
            }),
        ),
        tool(
            "load_skill",
            "Load full instructions for a skill in brain_dir.",
            json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            }),
        ),
        tool(
            "read_memory",
            "Read a Markdown file inside brain_dir.",
            json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"]
            }),
        ),
        tool(
            "write_memory",
            "Write or append a Markdown note strictly inside brain_dir.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "append": { "type": "boolean" }
                },
                "required": ["path", "content"]
            }),
        ),
        tool(
            "done",
            "Return the concise final answer to display to the user.",
            json!({
                "type": "object",
                "properties": {
                    "reply": { "type": "string" }
                },
                "required": ["reply"]
            }),
        ),
    ]);
    tools
}

pub fn expanded_cli_path() -> String {
    let mut path_entries: Vec<String> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        path_entries.push(
            home.join("Library/Application Support/com.superlogical.rex/RexServer/Versions/Current/Rex Server.app/Contents/MacOS")
                .to_string_lossy()
                .into_owned(),
        );
        path_entries.push(home.join(".local/bin").to_string_lossy().into_owned());
    }
    path_entries.push("/opt/homebrew/bin".into());
    path_entries.push("/usr/local/bin".into());
    if let Ok(existing) = std::env::var("PATH") {
        path_entries.push(existing);
    }
    path_entries.join(":")
}

pub async fn run_shell_command(command: &str) -> Result<(i32, String, String), String> {
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(command)
        .env("PATH", expanded_cli_path())
        .kill_on_drop(true);

    let output = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| "command timed out after 10s".to_string())?
        .map_err(|e| format!("failed to spawn shell: {e}"))?;

    let code = output.status.code().unwrap_or(-1);
    let stdout = truncate_output(&String::from_utf8_lossy(&output.stdout), 4000);
    let stderr = truncate_output(&String::from_utf8_lossy(&output.stderr), 1000);
    Ok((code, stdout, stderr))
}

pub fn truncate_output(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars).collect();
        format!("{head}\n...[truncated {} chars]", count - max_chars)
    }
}
