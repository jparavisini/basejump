use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use basejump_core::platform::{
    AxElement, AxFocusSummary, CoordinateTransform, HudState, MouseButton, PixelFormat, Platform,
    PlatformAction, PlatformError, RawFrame, Rect,
};
use serde::Deserialize;
use tracing::debug;

/// Omarchy (Arch + Hyprland/Wayland) Platform Adapter.
/// Phase 1 implementation uses Hyprland IPC (`hyprctl`), `grim` capture, window-rect privacy
/// redaction for excluded classes, and `ydotool` / `hyprctl dispatch` input.
pub struct HyprlandPlatform {
    aborted: AtomicBool,
}

impl HyprlandPlatform {
    pub fn new() -> Self {
        Self {
            aborted: AtomicBool::new(false),
        }
    }
}

impl Default for HyprlandPlatform {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Deserialize)]
struct HyprMonitor {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
    focused: bool,
    #[serde(rename = "activeWorkspace")]
    active_workspace: HyprWorkspaceRef,
}

#[derive(Debug, Deserialize)]
struct HyprWorkspaceRef {
    id: i32,
}

#[derive(Debug, Deserialize)]
struct HyprWindow {
    #[serde(default)]
    class: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    at: [i32; 2],
    #[serde(default)]
    size: [i32; 2],
    #[serde(default)]
    mapped: bool,
    #[serde(default)]
    hidden: bool,
    workspace: Option<HyprWorkspaceRef>,
}

fn hyprctl_json<T: for<'de> Deserialize<'de>>(subcmd: &str) -> Result<T, PlatformError> {
    let out = Command::new("hyprctl")
        .args([subcmd, "-j"])
        .output()
        .map_err(|e| PlatformError::Capture(format!("failed to run hyprctl {subcmd}: {e}")))?;
    if !out.status.success() {
        return Err(PlatformError::Capture(format!(
            "hyprctl {subcmd} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| PlatformError::Capture(format!("invalid hyprctl {subcmd} JSON: {e}")))
}

impl Platform for HyprlandPlatform {
    fn capture(&self, excluded_apps: &[String]) -> Result<RawFrame, PlatformError> {
        if self.is_aborted() {
            return Err(PlatformError::Aborted);
        }

        let monitors: Vec<HyprMonitor> = hyprctl_json("monitors")?;
        let mon = monitors
            .iter()
            .find(|m| m.focused)
            .or_else(|| monitors.first())
            .ok_or_else(|| PlatformError::Capture("no Hyprland monitors found".into()))?;

        let logical_w = (mon.width as f64) / mon.scale.max(0.1);
        let logical_h = (mon.height as f64) / mon.scale.max(0.1);

        // Capture focused output via `grim -o <name> -t png -`
        let out = Command::new("grim")
            .args(["-o", &mon.name, "-t", "png", "-"])
            .output()
            .map_err(|e| PlatformError::Capture(format!("failed to run grim: {e}")))?;
        if !out.status.success() {
            return Err(PlatformError::Capture(format!(
                "grim failed: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }

        let img = image::load_from_memory_with_format(&out.stdout, image::ImageFormat::Png)
            .map_err(|e| PlatformError::Capture(format!("failed to decode grim PNG: {e}")))?
            .to_rgba8();
        let (raw_width, raw_height) = img.dimensions();

        let transform = CoordinateTransform {
            display_origin_x: mon.x as f64,
            display_origin_y: mon.y as f64,
            logical_width: logical_w,
            logical_height: logical_h,
            raw_width,
            raw_height,
        };

        // Black out excluded apps visible on the active workspace using Hyprland client geometry.
        let mut redact_rects: Vec<Rect> = Vec::new();
        if let Ok(clients) = hyprctl_json::<Vec<HyprWindow>>("clients") {
            for win in clients {
                if !win.mapped || win.hidden {
                    continue;
                }
                let on_active_ws = win
                    .workspace
                    .as_ref()
                    .map(|w| w.id == mon.active_workspace.id)
                    .unwrap_or(false);
                if !on_active_ws {
                    continue;
                }
                let excluded = excluded_apps.iter().any(|ex| {
                    win.class.eq_ignore_ascii_case(ex)
                        || win
                            .class
                            .to_ascii_lowercase()
                            .contains(&ex.to_ascii_lowercase())
                });
                if excluded
                    && let Some(rect) = transform.logical_rect_to_normalized(
                        win.at[0] as f64,
                        win.at[1] as f64,
                        win.size[0] as f64,
                        win.size[1] as f64,
                    )
                {
                    redact_rects.push(rect);
                }
            }
        }

        let focus = hyprctl_json::<HyprWindow>("activewindow")
            .ok()
            .map(|w| AxFocusSummary {
                app_name: w.class.clone(),
                app_id: w.class,
                window_title: w.title,
                focused_role: None,
                focused_title: None,
                url: None,
            });

        Ok(RawFrame {
            pixels: img.into_raw(),
            format: PixelFormat::Rgba8,
            transform,
            redact_rects,
            focus,
        })
    }

    fn inspect_point(
        &self,
        _transform: &CoordinateTransform,
        _norm_x: f64,
        _norm_y: f64,
    ) -> Option<AxElement> {
        // Wayland compositors do not reliably expose point-level AX labels.
        // Basejump-core gracefully degrades to window title + action rules + optional [gate].
        None
    }

    fn execute(&self, action: &PlatformAction) -> Result<(), PlatformError> {
        if self.is_aborted() {
            return Err(PlatformError::Aborted);
        }

        match action {
            PlatformAction::Click {
                x,
                y,
                button,
                count,
            } => {
                run_cmd(
                    "ydotool",
                    &[
                        "mousemove",
                        "--absolute",
                        "-x",
                        &format!("{}", *x as i32),
                        "-y",
                        &format!("{}", *y as i32),
                    ],
                )?;
                let btn_code = match button {
                    MouseButton::Left => "0xC0",
                    MouseButton::Right => "0xC1",
                    MouseButton::Middle => "0xC2",
                };
                for _ in 0..(*count).max(1) {
                    run_cmd("ydotool", &["click", btn_code])?;
                }
                Ok(())
            }
            PlatformAction::Drag { x1, y1, x2, y2 } => {
                run_cmd(
                    "ydotool",
                    &[
                        "mousemove",
                        "--absolute",
                        "-x",
                        &format!("{}", *x1 as i32),
                        "-y",
                        &format!("{}", *y1 as i32),
                    ],
                )?;
                run_cmd("ydotool", &["click", "0x40"])?; // left down
                run_cmd(
                    "ydotool",
                    &[
                        "mousemove",
                        "--absolute",
                        "-x",
                        &format!("{}", *x2 as i32),
                        "-y",
                        &format!("{}", *y2 as i32),
                    ],
                )?;
                run_cmd("ydotool", &["click", "0x80"])?; // left up
                Ok(())
            }
            PlatformAction::Scroll { x, y, dx, dy } => {
                run_cmd(
                    "ydotool",
                    &[
                        "mousemove",
                        "--absolute",
                        "-x",
                        &format!("{}", *x as i32),
                        "-y",
                        &format!("{}", *y as i32),
                    ],
                )?;
                run_cmd(
                    "ydotool",
                    &[
                        "mousemove",
                        "--wheel",
                        "-x",
                        &dx.to_string(),
                        "-y",
                        &dy.to_string(),
                    ],
                )
            }
            PlatformAction::TypeText { text } => run_cmd("ydotool", &["type", "--", text]),
            PlatformAction::PressKey { combo } => {
                debug!(combo, "pressing key combo via hyprctl/ydotool");
                run_cmd("wtype", &["-k", combo])
            }
            PlatformAction::OpenApp { name } => run_cmd("hyprctl", &["dispatch", "exec", name]),
            PlatformAction::Annotate { x, y, label, .. } => {
                debug!(x, y, label, "annotate (no-op on Linux Phase 1)");
                Ok(())
            }
            PlatformAction::ClearAnnotations => Ok(()),
        }
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }

    fn clear_abort(&self) {
        self.aborted.store(false, Ordering::SeqCst);
    }

    fn set_hud(&self, state: HudState) {
        debug!(?state, "hud state");
    }
}

fn run_cmd(program: &str, args: &[&str]) -> Result<(), PlatformError> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| PlatformError::Input(format!("failed to spawn {program}: {e}")))?;
    if !out.status.success() {
        return Err(PlatformError::Input(format!(
            "{program} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(())
}
