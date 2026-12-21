use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse TOML config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid endpoint URL for [{slot}] ({url}): {reason}")]
    InvalidUrl {
        slot: String,
        url: String,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    #[default]
    Off,
    Low,
    Medium,
    High,
}

impl ReasoningEffort {
    pub fn as_api_str(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CoordinateSpace {
    #[default]
    Pixels,
    Norm1000,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointConfig {
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Optional inline API key for chmod-600 local config files (`api_key_env` takes precedence).
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub coordinate_space: CoordinateSpace,
    #[serde(default)]
    pub voice: Option<String>,
    /// Optional explicit on/off toggle (used by `[tts]`, which defaults to `false` / off at launch).
    #[serde(default)]
    pub enabled: Option<bool>,
}

impl EndpointConfig {
    /// Resolves the API key from `api_key_env` first, then optional inline `api_key`.
    /// Keyless local endpoints (e.g. Ollama, local Whisper, local oMLX) return `None`.
    pub fn resolve_api_key(&self) -> Option<String> {
        if let Some(env_name) = self.api_key_env.as_deref()
            && let Ok(v) = std::env::var(env_name)
        {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    }

    pub fn chat_completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url.trim_end_matches('/'))
    }

    pub fn transcriptions_url(&self) -> String {
        format!(
            "{}/audio/transcriptions",
            self.base_url.trim_end_matches('/')
        )
    }

    pub fn speech_url(&self) -> String {
        format!("{}/audio/speech", self.base_url.trim_end_matches('/'))
    }

    /// Returns the OpenAI Decisions API URL (`/v1/decisions`) used by H2O-Lightning-4B System-1.
    pub fn decisions_url(&self) -> String {
        format!("{}/decisions", self.base_url.trim_end_matches('/'))
    }

    pub fn uses_decisions_api(&self) -> bool {
        self.model.to_ascii_lowercase().contains("lightning")
            || self.base_url.contains("systemone")
            || self.base_url.contains("decisions")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceConfig {
    /// Optional wake phrase (e.g. "hey basejump"). When set, opens an active conversation window
    /// for `active_window_secs` so follow-up turns don't require repeating the wake phrase.
    #[serde(default)]
    pub wake_word: Option<String>,
    #[serde(default = "default_active_window_secs")]
    pub active_window_secs: u64,
    #[serde(default = "default_session_timeout_secs")]
    pub session_timeout_secs: u64,
    #[serde(default = "default_vad_threshold")]
    pub vad_threshold: f32,
    #[serde(default = "default_silence_ms")]
    pub silence_ms: u64,
    /// Tighter silence cutoff while an agent turn is actively running so mid-task
    /// voice stop/steering lands rapidly (~600ms instead of 1400ms).
    #[serde(default = "default_mid_task_silence_ms")]
    pub mid_task_silence_ms: u64,
    /// Only enable hardware VoiceProcessingIO AEC when `[tts]` is configured to avoid forcing
    /// Bluetooth headphones into HFP mono unnecessarily.
    #[serde(default = "default_true")]
    pub aec_when_tts: bool,
    /// Case-insensitive word-boundary STT vocabulary fixups applied right after transcription
    /// (e.g. `"super base" = "Supabase"`, `"my app" = "MyApp"`).
    #[serde(default)]
    pub stt_replacements: BTreeMap<String, String>,
    /// Case-insensitive phrases or names that should always be treated as background room chatter
    /// (e.g. pet names or housemates' names) so active-conversation command rescue never triggers on them.
    #[serde(default)]
    pub ignore_chatter_phrases: Vec<String>,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            wake_word: None,
            active_window_secs: default_active_window_secs(),
            session_timeout_secs: default_session_timeout_secs(),
            vad_threshold: default_vad_threshold(),
            silence_ms: default_silence_ms(),
            mid_task_silence_ms: default_mid_task_silence_ms(),
            aec_when_tts: true,
            stt_replacements: BTreeMap::new(),
            ignore_chatter_phrases: Vec::new(),
        }
    }
}

fn default_active_window_secs() -> u64 {
    45
}

fn default_session_timeout_secs() -> u64 {
    120
}

fn default_vad_threshold() -> f32 {
    0.018
}

fn default_silence_ms() -> u64 {
    1400
}

fn default_mid_task_silence_ms() -> u64 {
    600
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellConfig {
    /// Executables permitted in `run_shell` (checked for every command in a pipeline/chain).
    #[serde(default = "default_shell_allowlist")]
    pub allowlist: Vec<String>,
    /// When false (default), unlisted commands are immediately blocked by the harness.
    /// When true, unlisted commands prompt the user via the Confirm card.
    #[serde(default)]
    pub ask_on_unlisted: bool,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            allowlist: default_shell_allowlist(),
            ask_on_unlisted: false,
        }
    }
}

pub fn default_shell_allowlist() -> Vec<String> {
    [
        "osascript",
        "open",
        "pbcopy",
        "pbpaste",
        "jq",
        "head",
        "tail",
        "grep",
        "gh",
        "git",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Optional browser profile & webmail/calendar routing configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserConfig {
    /// Substrings matched against open Chrome tab URLs to classify a window as the `"work"`
    /// profile (e.g. `["mail.google.com", "linear.app", "company.example.com"]`).
    #[serde(default)]
    pub work_url_markers: Vec<String>,
    /// Case-insensitive spoken aliases for the work profile (e.g. `["work", "acme"]`).
    #[serde(default = "default_work_aliases")]
    pub work_aliases: Vec<String>,
    /// Inbox URL opened for generic `"email"` / `"personal email"` voice reflexes.
    #[serde(default = "default_personal_mail_url")]
    pub personal_mail_url: String,
    /// Calendar URL opened for `"personal calendar"` voice reflexes.
    #[serde(default = "default_personal_calendar_url")]
    pub personal_calendar_url: String,
    /// Inbox URL opened for `"work email"` / `"<work_alias> email"` voice reflexes.
    #[serde(default = "default_work_mail_url")]
    pub work_mail_url: String,
    /// Calendar URL opened for `"work calendar"` / `"<work_alias> calendar"` voice reflexes.
    #[serde(default = "default_work_calendar_url")]
    pub work_calendar_url: String,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            work_url_markers: Vec::new(),
            work_aliases: default_work_aliases(),
            personal_mail_url: default_personal_mail_url(),
            personal_calendar_url: default_personal_calendar_url(),
            work_mail_url: default_work_mail_url(),
            work_calendar_url: default_work_calendar_url(),
        }
    }
}

impl BrowserConfig {
    pub fn host_of(url: &str) -> Option<String> {
        Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
    }

    pub fn personal_mail_host(&self) -> Option<String> {
        Self::host_of(&self.personal_mail_url)
    }

    pub fn personal_calendar_host(&self) -> Option<String> {
        Self::host_of(&self.personal_calendar_url)
    }

    pub fn work_mail_host(&self) -> Option<String> {
        Self::host_of(&self.work_mail_url)
    }

    pub fn work_calendar_host(&self) -> Option<String> {
        Self::host_of(&self.work_calendar_url)
    }
}

fn default_work_aliases() -> Vec<String> {
    vec!["work".to_string()]
}

fn default_personal_mail_url() -> String {
    "https://mail.google.com/mail/u/0/#inbox".to_string()
}

fn default_personal_calendar_url() -> String {
    "https://calendar.google.com".to_string()
}

fn default_work_mail_url() -> String {
    "https://mail.google.com/mail/u/0/#inbox".to_string()
}

fn default_work_calendar_url() -> String {
    "https://calendar.google.com".to_string()
}

/// Optional tiling window manager hotkey configuration (e.g. OmniWM, AeroSpace, Hyprland).
/// Disabled by default so standard desktop users don't accidentally trigger workspace chords.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowManagerConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Modifier prefix for switching to workspace N (e.g. `"opt"` -> `"opt+3"`, `"super"` -> `"super+3"`).
    #[serde(default = "default_switch_space_modifier")]
    pub switch_space_modifier: String,
    /// Modifier prefix for moving the active window to workspace N (e.g. `"opt+shift"` -> `"opt+shift+3"`).
    #[serde(default = "default_move_space_modifier")]
    pub move_space_modifier: String,
    /// Key chord to toggle fullscreen (e.g. `"opt+f"` or `"super+f"`).
    #[serde(default = "default_fullscreen_chord")]
    pub fullscreen_chord: String,
}

impl Default for WindowManagerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            switch_space_modifier: default_switch_space_modifier(),
            move_space_modifier: default_move_space_modifier(),
            fullscreen_chord: default_fullscreen_chord(),
        }
    }
}

fn default_switch_space_modifier() -> String {
    "opt".to_string()
}

fn default_move_space_modifier() -> String {
    "opt+shift".to_string()
}

fn default_fullscreen_chord() -> String {
    "opt+f".to_string()
}

/// Optional built-in desktop app integrations. Leave unset (`None`) to auto-detect whether
/// the corresponding app/CLI is installed on this machine, or set `true`/`false` explicitly.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolsConfig {
    #[serde(default)]
    pub chrome: Option<bool>,
    #[serde(default)]
    pub rex: Option<bool>,
    /// Optional remote Rex hostnames queried alongside `"local"` (e.g. `["dev-box"]`).
    #[serde(default)]
    pub rex_remote_servers: Vec<String>,
    #[serde(default)]
    pub things: Option<bool>,
    #[serde(default)]
    pub spotify: Option<bool>,
    #[serde(default)]
    pub imessage: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CuaDriverConfig {
    /// Enable integration with `cua-driver` (trycua/cua v0.81+ cross-OS MCP driver).
    /// Auto-activates whenever the `cua-driver` binary is installed; gracefully skipped otherwise.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional explicit path to the `cua-driver` executable (auto-discovers PATH / ~/.local/bin /
    /// /Applications/CuaDriver.app/Contents/MacOS/cua-driver when omitted).
    #[serde(default)]
    pub binary: Option<String>,
    /// Allow `cua_computer` to switch focus and move the real pointer (`--foreground`).
    /// Defaults to false (background delivery with animated Agent Cursor overlay).
    #[serde(default)]
    pub foreground: bool,
}

impl Default for CuaDriverConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            binary: None,
            foreground: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Configurable display name & soft wake-word for the assistant (default `"Basejump"`).
    #[serde(default = "default_assistant_name")]
    pub assistant_name: String,
    #[serde(default = "default_brain_dir")]
    pub brain_dir: String,
    #[serde(default = "default_true")]
    pub allow_tailscale_http: bool,
    /// Allow plain `http://` to private RFC1918 LAN hosts (10/8, 172.16/12, 192.168/16, `.local`).
    /// Loopback (`localhost` / `127.0.0.1` / `::1`, e.g. local Ollama) is ALWAYS allowed.
    #[serde(default)]
    pub allow_local_network_http: bool,
    #[serde(default = "default_max_image_width")]
    pub max_image_width: u32,
    #[serde(default = "default_jpeg_quality")]
    pub jpeg_quality: u8,
    #[serde(default = "default_max_steps")]
    pub max_steps_per_turn: usize,
    #[serde(default = "default_excluded_apps")]
    pub excluded_apps: Vec<String>,
    pub planner: EndpointConfig,
    #[serde(default)]
    pub grounder: Option<EndpointConfig>,
    #[serde(default)]
    pub stt: Option<EndpointConfig>,
    #[serde(default)]
    pub tts: Option<EndpointConfig>,
    #[serde(default)]
    pub gate: Option<EndpointConfig>,
    #[serde(default)]
    pub voice: VoiceConfig,
    #[serde(default)]
    pub shell: ShellConfig,
    #[serde(default)]
    pub cua_driver: CuaDriverConfig,
    #[serde(default)]
    pub browser: BrowserConfig,
    #[serde(default)]
    pub window_manager: WindowManagerConfig,
    #[serde(default)]
    pub tools: ToolsConfig,
}

fn default_assistant_name() -> String {
    "Basejump".to_string()
}

fn default_brain_dir() -> String {
    "~/brain".to_string()
}

fn default_true() -> bool {
    true
}

fn default_max_image_width() -> u32 {
    1280
}

fn default_jpeg_quality() -> u8 {
    80
}

fn default_max_steps() -> usize {
    200
}

fn default_excluded_apps() -> Vec<String> {
    vec![
        "com.1password.1password".into(),
        "com.agilebits.onepassword7".into(),
        "com.apple.keychainaccess".into(),
        "1Password".into(),
        "Bitwarden".into(),
        "org.keepassxc.KeePassXC".into(),
    ]
}

impl Config {
    pub fn default_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return PathBuf::from(xdg).join("basejump").join("config.toml");
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("basejump")
            .join("config.toml")
    }

    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse_toml(&raw)
    }

    pub fn parse_toml(raw: &str) -> Result<Self, ConfigError> {
        let cfg: Self = toml::from_str(raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn resolved_brain_dir(&self) -> PathBuf {
        expand_tilde(&self.brain_dir)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_endpoint_url_with_policy(
            "planner",
            &self.planner.base_url,
            self.allow_tailscale_http,
            self.allow_local_network_http,
        )?;
        if let Some(ep) = &self.grounder {
            validate_endpoint_url_with_policy(
                "grounder",
                &ep.base_url,
                self.allow_tailscale_http,
                self.allow_local_network_http,
            )?;
        }
        if let Some(ep) = &self.stt {
            validate_endpoint_url_with_policy(
                "stt",
                &ep.base_url,
                self.allow_tailscale_http,
                self.allow_local_network_http,
            )?;
        }
        if let Some(ep) = &self.tts {
            validate_endpoint_url_with_policy(
                "tts",
                &ep.base_url,
                self.allow_tailscale_http,
                self.allow_local_network_http,
            )?;
        }
        if let Some(ep) = &self.gate {
            validate_endpoint_url_with_policy(
                "gate",
                &ep.base_url,
                self.allow_tailscale_http,
                self.allow_local_network_http,
            )?;
        }
        Ok(())
    }
}

pub fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    } else if path == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    PathBuf::from(path)
}

/// Enforces the transport URL policy:
/// - `https://` is always allowed (e.g. OpenAI, OpenRouter, hosted inference).
/// - `http://` is ALWAYS allowed for loopback (`localhost`, `127.0.0.1`, `::1` — e.g. local Ollama).
/// - `http://` is allowed for Tailscale hosts when `allow_tailscale_http` is true.
/// - `http://` is allowed for private LAN hosts (RFC1918 / `.local`) when `allow_local_network_http` is true.
pub fn validate_endpoint_url(
    slot: &str,
    raw_url: &str,
    allow_tailscale_http: bool,
) -> Result<(), ConfigError> {
    validate_endpoint_url_with_policy(slot, raw_url, allow_tailscale_http, false)
}

pub fn validate_endpoint_url_with_policy(
    slot: &str,
    raw_url: &str,
    allow_tailscale_http: bool,
    allow_local_network_http: bool,
) -> Result<(), ConfigError> {
    let parsed = Url::parse(raw_url).map_err(|e| ConfigError::InvalidUrl {
        slot: slot.into(),
        url: raw_url.into(),
        reason: e.to_string(),
    })?;

    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host_str().ok_or_else(|| ConfigError::InvalidUrl {
                slot: slot.into(),
                url: raw_url.into(),
                reason: "missing host".into(),
            })?;

            if is_loopback_host(host) {
                return Ok(());
            }

            if allow_tailscale_http && is_tailscale_host(host) {
                return Ok(());
            }

            if allow_local_network_http && is_private_lan_host(host) {
                return Ok(());
            }

            Err(ConfigError::InvalidUrl {
                slot: slot.into(),
                url: raw_url.into(),
                reason: "plain http:// is only allowed for loopback (localhost/127.0.0.1/::1), Tailscale hosts (allow_tailscale_http = true), or private LAN hosts (allow_local_network_http = true)".into(),
            })
        }
        scheme => Err(ConfigError::InvalidUrl {
            slot: slot.into(),
            url: raw_url.into(),
            reason: format!("unsupported scheme '{scheme}'"),
        }),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let normalized = host.trim_matches(['[', ']']);
    if normalized.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match normalized.parse::<IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

fn is_tailscale_host(host: &str) -> bool {
    let normalized = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if normalized.ends_with(".ts.net") {
        return true;
    }
    match normalized.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => is_tailscale_ipv4(v4),
        Ok(IpAddr::V6(v6)) => is_tailscale_ipv6(v6),
        Err(_) => false,
    }
}

fn is_private_lan_host(host: &str) -> bool {
    let normalized = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if normalized.ends_with(".local") || normalized.ends_with(".lan") {
        return true;
    }
    match normalized.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => v4.is_private() || v4.is_link_local(),
        Ok(IpAddr::V6(v6)) => {
            // IPv6 Unique Local (fc00::/7) or link-local (fe80::/10)
            let seg0 = v6.segments()[0];
            (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

fn is_tailscale_ipv4(ip: Ipv4Addr) -> bool {
    // Tailscale CGNAT range: 100.64.0.0/10 (100.64.0.0 - 100.127.255.255)
    let [a, b, _, _] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

fn is_tailscale_ipv6(ip: Ipv6Addr) -> bool {
    // Tailscale ULA prefix: fd7a:115c:a1e0::/48
    let segs = ip.segments();
    segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_loopback_ollama_frontier_https_tailscale_and_opt_in_lan() {
        // Local Ollama / loopback HTTP is always allowed even with network HTTP disabled.
        assert!(validate_endpoint_url("planner", "http://127.0.0.1:11434/v1", false).is_ok());
        assert!(validate_endpoint_url("planner", "http://localhost:11434/v1", false).is_ok());
        assert!(validate_endpoint_url("planner", "http://[::1]:11434/v1", false).is_ok());
        // Frontier OpenAI-compatible HTTPS APIs are always allowed.
        assert!(validate_endpoint_url("planner", "https://api.openai.com/v1", false).is_ok());
        assert!(validate_endpoint_url("planner", "https://openrouter.ai/api/v1", false).is_ok());
        // Tailscale HTTP when allow_tailscale_http = true.
        assert!(
            validate_endpoint_url(
                "planner",
                "http://gpu-server.example-tailnet.ts.net:8000/v1",
                true
            )
            .is_ok()
        );
        assert!(validate_endpoint_url("planner", "http://100.101.42.5:8000/v1", true).is_ok());
        assert!(
            validate_endpoint_url("planner", "http://[fd7a:115c:a1e0::1]:8000/v1", true).is_ok()
        );
        // Private LAN HTTP when allow_local_network_http = true.
        assert!(
            validate_endpoint_url_with_policy(
                "planner",
                "http://192.168.1.50:11434/v1",
                false,
                true
            )
            .is_ok()
        );
        assert!(
            validate_endpoint_url_with_policy("planner", "http://10.0.0.25:8000/v1", false, true)
                .is_ok()
        );
        assert!(
            validate_endpoint_url_with_policy(
                "planner",
                "http://gpu-box.local:11434/v1",
                false,
                true
            )
            .is_ok()
        );
    }

    #[test]
    fn rejects_public_or_disallowed_http() {
        assert!(validate_endpoint_url("planner", "http://example.com/v1", true).is_err());
        assert!(
            validate_endpoint_url_with_policy("planner", "http://example.com/v1", true, true)
                .is_err()
        );
        assert!(validate_endpoint_url("planner", "http://192.168.1.50:8000/v1", true).is_err());
        assert!(
            validate_endpoint_url(
                "planner",
                "http://gpu-server.example-tailnet.ts.net:8000/v1",
                false
            )
            .is_err()
        );
    }

    #[test]
    fn parses_local_ollama_config_without_api_key() {
        let raw = r#"
[planner]
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5vl:7b"
"#;
        let cfg = Config::parse_toml(raw).expect("valid Ollama config");
        assert_eq!(cfg.assistant_name, "Basejump");
        assert_eq!(cfg.planner.model, "qwen2.5vl:7b");
        assert_eq!(cfg.planner.reasoning_effort, ReasoningEffort::Off);
        assert!(cfg.planner.resolve_api_key().is_none());
        assert!(!cfg.window_manager.enabled);
        assert!(cfg.browser.work_url_markers.is_empty());
        assert!(cfg.tools.rex_remote_servers.is_empty());
        assert!(cfg.voice.ignore_chatter_phrases.is_empty());
    }

    #[test]
    fn parses_frontier_and_network_configs() {
        let raw = r#"
brain_dir = "~/brain"
allow_tailscale_http = true
allow_local_network_http = true

[planner]
base_url = "https://api.openai.com/v1"
model = "gpt-4o"
api_key_env = "OPENAI_API_KEY"
coordinate_space = "pixels"

[gate]
base_url = "http://192.168.1.50:11434/v1"
model = "llama3.2:3b"
"#;
        let cfg = Config::parse_toml(raw).expect("valid hybrid config");
        assert_eq!(cfg.planner.model, "gpt-4o");
        assert_eq!(cfg.max_image_width, 1280);
        assert_eq!(cfg.planner.coordinate_space, CoordinateSpace::Pixels);
        assert!(cfg.grounder.is_none());
        assert!(cfg.gate.is_some());
    }

    #[test]
    fn parses_repo_config_example_toml() {
        let example = include_str!("../../../config.example.toml");
        let cfg = Config::parse_toml(example).expect("config.example.toml must parse and validate");
        assert_eq!(cfg.assistant_name, "Basejump");
        assert_eq!(cfg.planner.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(cfg.planner.reasoning_effort, ReasoningEffort::Off);
        assert!(cfg.planner.resolve_api_key().is_none());
    }
}
