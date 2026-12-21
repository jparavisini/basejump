use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("screen capture failed: {0}")]
    Capture(String),
    #[error("input execution failed: {0}")]
    Input(String),
    #[error("aborted by user kill switch or manual input")]
    Aborted,
    #[error("paused for user manual takeover")]
    Takeover,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PixelFormat {
    Rgba8,
    Bgra8,
}

/// Rectangle in normalized [0.0, 1.0] coordinates relative to the captured frame.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Maps normalized [0.0, 1.0] frame coordinates to global OS logical points
/// (Quartz points on macOS, Wayland compositor logical coordinates on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CoordinateTransform {
    pub display_origin_x: f64,
    pub display_origin_y: f64,
    pub logical_width: f64,
    pub logical_height: f64,
    pub raw_width: u32,
    pub raw_height: u32,
}

impl CoordinateTransform {
    /// Converts a normalized `[0.0, 1.0]` point into global logical coordinates.
    pub fn to_logical_point(&self, norm_x: f64, norm_y: f64) -> (f64, f64) {
        let nx = norm_x.clamp(0.0, 1.0);
        let ny = norm_y.clamp(0.0, 1.0);
        (
            self.display_origin_x + nx * self.logical_width,
            self.display_origin_y + ny * self.logical_height,
        )
    }

    /// Converts a global logical rectangle into normalized `[0.0, 1.0]` coordinates
    /// clipped to the captured display. Returns `None` if completely off-display.
    pub fn logical_rect_to_normalized(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Option<Rect> {
        if self.logical_width <= 0.0 || self.logical_height <= 0.0 {
            return None;
        }
        let x1 = ((x - self.display_origin_x) / self.logical_width).clamp(0.0, 1.0);
        let y1 = ((y - self.display_origin_y) / self.logical_height).clamp(0.0, 1.0);
        let x2 = ((x + width - self.display_origin_x) / self.logical_width).clamp(0.0, 1.0);
        let y2 = ((y + height - self.display_origin_y) / self.logical_height).clamp(0.0, 1.0);
        if x2 <= x1 || y2 <= y1 {
            return None;
        }
        Some(Rect {
            x: x1,
            y: y1,
            width: x2 - x1,
            height: y2 - y1,
        })
    }
}

/// Compact frontmost-window metadata captured alongside a frame.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AxFocusSummary {
    pub app_name: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub window_title: String,
    #[serde(default)]
    pub focused_role: Option<String>,
    #[serde(default)]
    pub focused_title: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// Accessibility element metadata at a specific screen point (optional; macOS provides this in ~1ms).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxElement {
    pub role: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
}

impl AxElement {
    pub fn combined_label(&self) -> String {
        [
            self.role.as_str(),
            self.title.as_str(),
            self.description.as_str(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
    }
}

/// Interactive WCAG / Accessibility element returned by `Platform::query_ui_elements`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiElement {
    pub id: String,
    pub role: String,
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Center X in global OS logical points.
    pub x: f64,
    /// Center Y in global OS logical points.
    pub y: f64,
    #[serde(default)]
    pub width: f64,
    #[serde(default)]
    pub height: f64,
}

impl UiElement {
    pub fn combined_label(&self) -> String {
        let mut parts = vec![self.role.as_str()];
        if !self.label.is_empty() {
            parts.push(self.label.as_str());
        }
        if let Some(v) = &self.value
            && !v.is_empty()
        {
            parts.push(v.as_str());
        }
        parts.join(" ")
    }
}

fn default_ui_limit() -> usize {
    80
}

/// Query filter for `Platform::query_ui_elements`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default = "default_ui_limit")]
    pub limit: usize,
}

impl Default for UiQuery {
    fn default() -> Self {
        Self {
            role: None,
            query: None,
            limit: default_ui_limit(),
        }
    }
}

/// Result for one element inside a batch `Platform::act_ui_elements` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiActItemResult {
    pub id: String,
    pub ok: bool,
    /// Method used: "ax_press", "click_fallback", "click", "ax_focus", or "error".
    #[serde(default)]
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_after: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Raw frame returned by a `Platform` adapter.
/// Excluded apps must already be omitted by the compositor or included in `redact_rects`.
#[derive(Debug, Clone)]
pub struct RawFrame {
    pub pixels: Vec<u8>,
    pub format: PixelFormat,
    pub transform: CoordinateTransform,
    /// Additional normalized rects to black out in core (e.g. focused AXSecureTextField or Hyprland excluded windows).
    pub redact_rects: Vec<Rect>,
    pub focus: Option<AxFocusSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlatformAction {
    Click {
        x: f64,
        y: f64,
        button: MouseButton,
        count: u32,
    },
    Drag {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    Scroll {
        x: f64,
        y: f64,
        dx: i32,
        dy: i32,
    },
    TypeText {
        text: String,
    },
    PressKey {
        combo: String,
    },
    OpenApp {
        name: String,
    },
    Annotate {
        x: f64,
        y: f64,
        width: Option<f64>,
        height: Option<f64>,
        label: String,
        #[serde(default)]
        shape: Option<String>,
        #[serde(default)]
        to_x: Option<f64>,
        #[serde(default)]
        to_y: Option<f64>,
    },
    ClearAnnotations,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HudState {
    Idle,
    Listening,
    Thinking { detail: String },
    Acting { detail: String },
    Confirm { prompt: String },
    Paused { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub action_summary: String,
    pub reason: String,
    pub target_label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmDecision {
    Allow,
    Deny,
}

pub trait ConfirmationHandler: Send + Sync {
    fn confirm(&self, request: &ConfirmRequest) -> ConfirmDecision;
}

/// Default fail-safe confirmation handler that always denies destructive actions.
pub struct DenyAllConfirm;

impl ConfirmationHandler for DenyAllConfirm {
    fn confirm(&self, _request: &ConfirmRequest) -> ConfirmDecision {
        ConfirmDecision::Deny
    }
}

/// The single narrow Seam between `basejump-core` and every OS Adapter (macOS Swift, Omarchy Linux, FakePlatform).
pub trait Platform: Send + Sync {
    fn capture(&self, excluded_apps: &[String]) -> Result<RawFrame, PlatformError>;

    fn inspect_point(
        &self,
        transform: &CoordinateTransform,
        norm_x: f64,
        norm_y: f64,
    ) -> Option<AxElement>;

    /// Snapshot visible interactive WCAG/Accessibility elements in the frontmost window.
    /// Adapters that do not yet expose an accessibility tree return an empty list.
    fn query_ui_elements(&self, _query: &UiQuery) -> Result<Vec<UiElement>, PlatformError> {
        Ok(Vec::new())
    }

    /// Act on a batch of element IDs from the most recent `query_ui_elements` snapshot
    /// (`action`: `"press"`, `"click"`, or `"focus"`).
    fn act_ui_elements(
        &self,
        _ids: &[String],
        _action: &str,
    ) -> Result<Vec<UiActItemResult>, PlatformError> {
        Err(PlatformError::Input(
            "native accessibility actions are not implemented on this platform".into(),
        ))
    }

    fn execute(&self, action: &PlatformAction) -> Result<(), PlatformError>;

    fn is_aborted(&self) -> bool;

    fn clear_abort(&self);

    /// True while the user has temporarily taken over mouse/keyboard (soft pause, resumable).
    fn is_takeover_paused(&self) -> bool {
        false
    }

    fn clear_takeover(&self) {}

    fn set_hud(&self, state: HudState);
}

/// Deterministic in-memory adapter for unit and integration tests.
pub struct FakePlatform {
    frames: Mutex<Vec<RawFrame>>,
    frame_cursor: Mutex<usize>,
    pub actions: Mutex<Vec<PlatformAction>>,
    pub hud_states: Mutex<Vec<HudState>>,
    pub inspected_element: Mutex<Option<AxElement>>,
    pub ui_elements: Mutex<Vec<UiElement>>,
    pub ui_acts: Mutex<Vec<(Vec<String>, String)>>,
    aborted: AtomicBool,
}

impl FakePlatform {
    pub fn new(frames: Vec<RawFrame>) -> Self {
        Self {
            frames: Mutex::new(frames),
            frame_cursor: Mutex::new(0),
            actions: Mutex::new(Vec::new()),
            hud_states: Mutex::new(Vec::new()),
            inspected_element: Mutex::new(None),
            ui_elements: Mutex::new(Vec::new()),
            ui_acts: Mutex::new(Vec::new()),
            aborted: AtomicBool::new(false),
        }
    }

    pub fn solid_frame(width: u32, height: u32, rgba: [u8; 4], title: &str) -> RawFrame {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            pixels.extend_from_slice(&rgba);
        }
        RawFrame {
            pixels,
            format: PixelFormat::Rgba8,
            transform: CoordinateTransform {
                display_origin_x: 0.0,
                display_origin_y: 0.0,
                logical_width: width as f64,
                logical_height: height as f64,
                raw_width: width,
                raw_height: height,
            },
            redact_rects: Vec::new(),
            focus: Some(AxFocusSummary {
                app_name: "TestApp".into(),
                app_id: "com.test.app".into(),
                window_title: title.into(),
                focused_role: Some("AXWindow".into()),
                focused_title: Some(title.into()),
                url: None,
            }),
        }
    }

    pub fn trigger_abort(&self) {
        self.aborted.store(true, Ordering::SeqCst);
    }

    pub fn set_inspected_element(&self, elem: Option<AxElement>) {
        *self.inspected_element.lock().unwrap() = elem;
    }

    pub fn set_ui_elements(&self, elems: Vec<UiElement>) {
        *self.ui_elements.lock().unwrap() = elems;
    }

    pub fn recorded_ui_acts(&self) -> Vec<(Vec<String>, String)> {
        self.ui_acts.lock().unwrap().clone()
    }

    pub fn recorded_actions(&self) -> Vec<PlatformAction> {
        self.actions.lock().unwrap().clone()
    }
}

impl Platform for FakePlatform {
    fn capture(&self, _excluded_apps: &[String]) -> Result<RawFrame, PlatformError> {
        if self.is_aborted() {
            return Err(PlatformError::Aborted);
        }
        let frames = self.frames.lock().unwrap();
        if frames.is_empty() {
            return Err(PlatformError::Capture("no fake frames configured".into()));
        }
        let mut cursor = self.frame_cursor.lock().unwrap();
        let idx = (*cursor).min(frames.len() - 1);
        *cursor += 1;
        Ok(frames[idx].clone())
    }

    fn inspect_point(
        &self,
        _transform: &CoordinateTransform,
        _norm_x: f64,
        _norm_y: f64,
    ) -> Option<AxElement> {
        self.inspected_element.lock().unwrap().clone()
    }

    fn query_ui_elements(&self, query: &UiQuery) -> Result<Vec<UiElement>, PlatformError> {
        if self.is_aborted() {
            return Err(PlatformError::Aborted);
        }
        let elems = self.ui_elements.lock().unwrap();
        let role_filter = query.role.as_deref().map(|s| s.to_ascii_lowercase());
        let query_tokens: Vec<String> = query
            .query
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        let out = elems
            .iter()
            .filter(|el| {
                if let Some(rf) = &role_filter
                    && el.role.to_ascii_lowercase() != *rf
                {
                    return false;
                }
                if !query_tokens.is_empty() {
                    let hay = format!(
                        "{} {} {}",
                        el.role,
                        el.label,
                        el.value.as_deref().unwrap_or("")
                    )
                    .to_ascii_lowercase();
                    if !query_tokens.iter().all(|tok| hay.contains(tok)) {
                        return false;
                    }
                }
                true
            })
            .take(query.limit.clamp(1, 200))
            .cloned()
            .collect();
        Ok(out)
    }

    fn act_ui_elements(
        &self,
        ids: &[String],
        action: &str,
    ) -> Result<Vec<UiActItemResult>, PlatformError> {
        if self.is_aborted() {
            return Err(PlatformError::Aborted);
        }
        self.ui_acts
            .lock()
            .unwrap()
            .push((ids.to_vec(), action.to_string()));
        Ok(ids
            .iter()
            .map(|id| UiActItemResult {
                id: id.clone(),
                ok: true,
                method: "ax_press".into(),
                value_after: Some("checked".into()),
                error: None,
            })
            .collect())
    }

    fn execute(&self, action: &PlatformAction) -> Result<(), PlatformError> {
        if self.is_aborted() {
            return Err(PlatformError::Aborted);
        }
        self.actions.lock().unwrap().push(action.clone());
        Ok(())
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    fn clear_abort(&self) {
        self.aborted.store(false, Ordering::SeqCst);
    }

    fn set_hud(&self, state: HudState) {
        self.hud_states.lock().unwrap().push(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_monitor_negative_origin_transform() {
        let tf = CoordinateTransform {
            display_origin_x: -1920.0,
            display_origin_y: 0.0,
            logical_width: 1920.0,
            logical_height: 1080.0,
            raw_width: 3840,
            raw_height: 2160,
        };
        let (x, y) = tf.to_logical_point(0.5, 0.25);
        assert!((x - (-960.0)).abs() < 1e-6);
        assert!((y - 270.0).abs() < 1e-6);

        let rect = tf
            .logical_rect_to_normalized(-1440.0, 270.0, 480.0, 270.0)
            .expect("on-screen rect");
        assert!((rect.x - 0.25).abs() < 1e-6);
        assert!((rect.y - 0.25).abs() < 1e-6);
        assert!((rect.width - 0.25).abs() < 1e-6);
        assert!((rect.height - 0.25).abs() < 1e-6);
    }
}
