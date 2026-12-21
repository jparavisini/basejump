pub mod agent;
pub mod brain;
pub mod config;
pub mod http;
pub mod image_ops;
pub mod llm;
pub mod platform;
pub mod policy;
pub mod reflex;
pub mod tools;
pub mod voice;
pub mod voice_session;

pub use agent::{
    Agent, AgentError, BackgroundDoneCallback, TurnOutcome, run_chrome_focus,
    run_chrome_go_to_inbox, run_chrome_tabs_close, run_chrome_tabs_list, run_chrome_web_search,
};
pub use brain::{AppNote, Brain, BrainError, SkillIndexEntry};
pub use config::{
    BrowserConfig, Config, ConfigError, CoordinateSpace, CuaDriverConfig, EndpointConfig,
    ReasoningEffort, ShellConfig, ToolsConfig, VoiceConfig, WindowManagerConfig,
    validate_endpoint_url, validate_endpoint_url_with_policy,
};
pub use http::{build_http_client, build_shared_tailscale_client};
pub use llm::{
    GrounderClient, LlmClient, OpenAiClient, SttClient, SystemOneGateClient, SystemOneRoute,
    TtsClient, extract_web_search_query,
};
pub use platform::{
    AxElement, AxFocusSummary, ConfirmDecision, ConfirmRequest, CoordinateTransform, HudState,
    MouseButton, PixelFormat, Platform, PlatformAction, RawFrame, Rect, UiActItemResult, UiElement,
    UiQuery,
};
pub use reflex::{
    ReflexConfig, current_local_datetime_label, match_deterministic_reflex,
    match_deterministic_reflex_with_config, validate_fast_reflex, validate_fast_reflex_with_config,
};
pub use tools::{
    CuaDriverClient, EnabledTools, RexSessionInfo, SpotifyQuickAction, ThingsItem, ThingsView,
    run_imessage_readonly, run_rex_control, run_spotify_control, run_things_control,
};
pub use voice::{ConversationWindow, TranscriptDecision, UtteranceFramer, VadEvent};
pub use voice_session::{SharedAgentState, VoiceOutput, VoiceSession, sanitize_for_speech};
