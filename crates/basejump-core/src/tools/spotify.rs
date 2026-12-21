use std::time::Duration;

use serde_json::{Value, json};

use super::chrome::url_encode_query;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpotifyQuickAction {
    Status,
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
}

pub fn spotify_control_tool_def(readonly_only: bool) -> Value {
    let actions = if readonly_only {
        json!(["status"])
    } else {
        json!([
            "status",
            "play",
            "pause",
            "playpause",
            "next",
            "previous",
            "volume",
            "shuffle",
            "repeat",
            "play_uri",
            "search_open"
        ])
    };
    let desc = if readonly_only {
        "Read current Spotify desktop app playback state, track, artist, album, position, and volume in ONE call (~30ms) without launching Spotify."
    } else {
        "Control the macOS Spotify desktop app in ONE call (~30ms, windowless) via native AppleScript/URI: status, play, pause, playpause, next, previous, volume (0-100), shuffle, repeat, play_uri ('spotify:track:...' / 'spotify:playlist:...'), and search_open (opens Spotify search directly). Prefer this over clicking playback controls."
    };
    json!({
        "type": "function",
        "function": {
            "name": "spotify_control",
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "Spotify action to run"
                    },
                    "level": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 100,
                        "description": "Volume 0-100 (for action='volume')"
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "On/off toggle (for action='shuffle' or 'repeat')"
                    },
                    "uri": {
                        "type": "string",
                        "description": "Spotify URI such as 'spotify:track:...' or 'spotify:playlist:...' (for action='play_uri')"
                    },
                    "context_uri": {
                        "type": "string",
                        "description": "Optional Spotify album/playlist context URI (for action='play_uri')"
                    },
                    "query": {
                        "type": "string",
                        "description": "Search query to open inside the Spotify desktop app (for action='search_open')"
                    }
                },
                "required": ["action"]
            }
        }
    })
}

fn escape_applescript_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

async fn is_spotify_running() -> bool {
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = tokio::process::Command::new("/usr/bin/pgrep");
        cmd.args(["-x", "Spotify"]).kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(2), cmd.status()).await {
            Ok(Ok(st)) => st.success(),
            _ => false,
        }
    }
}

async fn run_osascript(script: &str) -> Result<String, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = script;
        Err("spotify_control is currently implemented for macOS Spotify.app".into())
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = tokio::process::Command::new("/usr/bin/osascript");
        cmd.arg("-e").arg(script).kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(5), cmd.output())
            .await
            .map_err(|_| "osascript timed out after 5s communicating with Spotify".to_string())?
            .map_err(|e| format!("failed to launch osascript: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

pub fn parse_spotify_status_line(raw: &str) -> Value {
    let parts: Vec<&str> = raw.split('\t').collect();
    if parts.len() < 9 {
        return json!({ "running": true, "raw": raw });
    }
    let pos_sec = parts[5].trim().parse::<f64>().unwrap_or(0.0).round() as u64;
    let dur_ms = parts[6].trim().parse::<f64>().unwrap_or(0.0).round() as u64;
    let dur_sec = dur_ms / 1000;
    let volume = parts[7].trim().parse::<u8>().unwrap_or(0);
    let shuffling = parts[8].trim().eq_ignore_ascii_case("true");
    let repeating = parts
        .get(9)
        .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"));
    let url = parts.get(10).map(|s| s.trim()).unwrap_or("");
    json!({
        "running": true,
        "state": parts[0].trim(),
        "track": parts[1].trim(),
        "artist": parts[2].trim(),
        "album": parts[3].trim(),
        "starred": parts[4].trim().eq_ignore_ascii_case("true"),
        "position_sec": pos_sec,
        "duration_sec": dur_sec,
        "volume": volume,
        "shuffling": shuffling,
        "repeating": repeating,
        "spotify_url": url,
    })
}

pub fn format_spotify_status_reply(st: &Value) -> String {
    if !st.get("running").and_then(|v| v.as_bool()).unwrap_or(false) {
        return "Spotify isn't running right now.".into();
    }
    let state = st
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("stopped");
    let track = st.get("track").and_then(|v| v.as_str()).unwrap_or("");
    let artist = st.get("artist").and_then(|v| v.as_str()).unwrap_or("");
    if track.is_empty() {
        return format!("Spotify is {state} (no active track).");
    }
    let label = if state.eq_ignore_ascii_case("playing") {
        "Playing"
    } else if state.eq_ignore_ascii_case("paused") {
        "Paused on"
    } else {
        "Spotify"
    };
    if artist.is_empty() {
        format!("{label} **{track}**.")
    } else {
        format!("{label} **{track}** by {artist}.")
    }
}

pub async fn get_spotify_status() -> Result<Value, String> {
    if !is_spotify_running().await {
        return Ok(json!({ "running": false, "state": "not_running" }));
    }
    let script = r#"tell application "Spotify"
  set sep to character id 9
  set pState to player state as text
  set pVol to sound volume as text
  set pShuf to shuffling as text
  set pRep to repeating as text
  set pPos to player position as text
  set tName to ""
  set tArt to ""
  set tAlb to ""
  set tStar to "false"
  set tDur to "0"
  set tUrl to ""
  try
    set tName to name of current track
    set tArt to artist of current track
    set tAlb to album of current track
    set tStar to (starred of current track) as text
    set tDur to (duration of current track) as text
    set tUrl to spotify url of current track
  end try
  return pState & sep & tName & sep & tArt & sep & tAlb & sep & tStar & sep & pPos & sep & tDur & sep & pVol & sep & pShuf & sep & pRep & sep & tUrl
end tell"#;
    let out = run_osascript(script).await?;
    Ok(parse_spotify_status_line(&out))
}

/// Executes a fast windowless Spotify playback reflex (~25–50 ms, never touches focus).
pub async fn run_spotify_quick_action(action: SpotifyQuickAction) -> Result<String, String> {
    if action == SpotifyQuickAction::Status {
        let st = get_spotify_status().await?;
        return Ok(format_spotify_status_reply(&st));
    }
    if !is_spotify_running().await {
        if action == SpotifyQuickAction::Play || action == SpotifyQuickAction::PlayPause {
            let _ = run_osascript(r#"tell application "Spotify" to play"#).await?;
            return Ok("Resumed Spotify.".into());
        }
        return Ok("Spotify isn't running.".into());
    }
    match action {
        SpotifyQuickAction::Play => {
            run_osascript(r#"tell application "Spotify" to play"#).await?;
            let st = get_spotify_status().await.ok();
            Ok(st
                .map(|v| format_spotify_status_reply(&v))
                .unwrap_or_else(|| "Playing Spotify.".into()))
        }
        SpotifyQuickAction::Pause => {
            run_osascript(r#"tell application "Spotify" to pause"#).await?;
            Ok("Paused Spotify.".into())
        }
        SpotifyQuickAction::PlayPause => {
            run_osascript(r#"tell application "Spotify" to playpause"#).await?;
            let st = get_spotify_status().await.ok();
            Ok(st
                .map(|v| format_spotify_status_reply(&v))
                .unwrap_or_else(|| "Toggled Spotify.".into()))
        }
        SpotifyQuickAction::Next => {
            run_osascript(r#"tell application "Spotify" to next track"#).await?;
            tokio::time::sleep(Duration::from_millis(120)).await;
            let st = get_spotify_status().await.ok();
            Ok(st
                .map(|v| format_spotify_status_reply(&v))
                .unwrap_or_else(|| "Skipped to next track.".into()))
        }
        SpotifyQuickAction::Previous => {
            run_osascript(r#"tell application "Spotify" to previous track"#).await?;
            tokio::time::sleep(Duration::from_millis(120)).await;
            let st = get_spotify_status().await.ok();
            Ok(st
                .map(|v| format_spotify_status_reply(&v))
                .unwrap_or_else(|| "Went back a track.".into()))
        }
        SpotifyQuickAction::Status => unreachable!(),
    }
}

/// Deep 1-call `spotify_control` tool covering playback, track metadata, volume, shuffle/repeat,
/// direct `spotify:` URI playback, and instant search navigation.
pub async fn run_spotify_control(args: &Value) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();

    match action.as_str() {
        "status" => get_spotify_status().await,
        "play" => {
            let reply = run_spotify_quick_action(SpotifyQuickAction::Play).await?;
            Ok(json!({ "ok": true, "action": "play", "summary": reply }))
        }
        "pause" => {
            let reply = run_spotify_quick_action(SpotifyQuickAction::Pause).await?;
            Ok(json!({ "ok": true, "action": "pause", "summary": reply }))
        }
        "playpause" => {
            let reply = run_spotify_quick_action(SpotifyQuickAction::PlayPause).await?;
            Ok(json!({ "ok": true, "action": "playpause", "summary": reply }))
        }
        "next" => {
            let reply = run_spotify_quick_action(SpotifyQuickAction::Next).await?;
            Ok(json!({ "ok": true, "action": "next", "summary": reply }))
        }
        "previous" => {
            let reply = run_spotify_quick_action(SpotifyQuickAction::Previous).await?;
            Ok(json!({ "ok": true, "action": "previous", "summary": reply }))
        }
        "volume" => {
            if !is_spotify_running().await {
                return Err("Spotify is not running".into());
            }
            let level = args
                .get("level")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| {
                    "spotify_control(action='volume') requires integer 'level' (0-100)".to_string()
                })?
                .min(100);
            run_osascript(&format!(
                r#"tell application "Spotify" to set sound volume to {level}"#
            ))
            .await?;
            Ok(json!({ "ok": true, "action": "volume", "level": level }))
        }
        "shuffle" => {
            if !is_spotify_running().await {
                return Err("Spotify is not running".into());
            }
            let enabled = args
                .get("enabled")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| {
                    "spotify_control(action='shuffle') requires boolean 'enabled'".to_string()
                })?;
            run_osascript(&format!(
                r#"tell application "Spotify" to set shuffling to {enabled}"#
            ))
            .await?;
            Ok(json!({ "ok": true, "action": "shuffle", "enabled": enabled }))
        }
        "repeat" => {
            if !is_spotify_running().await {
                return Err("Spotify is not running".into());
            }
            let enabled = args
                .get("enabled")
                .and_then(|v| v.as_bool())
                .ok_or_else(|| {
                    "spotify_control(action='repeat') requires boolean 'enabled'".to_string()
                })?;
            run_osascript(&format!(
                r#"tell application "Spotify" to set repeating to {enabled}"#
            ))
            .await?;
            Ok(json!({ "ok": true, "action": "repeat", "enabled": enabled }))
        }
        "play_uri" => {
            let uri = args
                .get("uri")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| s.starts_with("spotify:"))
                .ok_or_else(|| {
                    "spotify_control(action='play_uri') requires a 'spotify:...' URI".to_string()
                })?;
            let esc_uri = escape_applescript_str(uri);
            let script = if let Some(ctx) = args
                .get("context_uri")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| s.starts_with("spotify:"))
            {
                let esc_ctx = escape_applescript_str(ctx);
                format!(
                    r#"tell application "Spotify" to play track "{esc_uri}" in context "{esc_ctx}""#
                )
            } else {
                format!(r#"tell application "Spotify" to play track "{esc_uri}""#)
            };
            run_osascript(&script).await?;
            Ok(json!({ "ok": true, "action": "play_uri", "uri": uri }))
        }
        "search_open" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "spotify_control(action='search_open') requires non-empty 'query'".to_string()
                })?;
            let uri = format!("spotify:search:{}", url_encode_query(query));
            #[cfg(target_os = "macos")]
            {
                let mut cmd = tokio::process::Command::new("/usr/bin/open");
                cmd.arg(&uri).kill_on_drop(true);
                let out = tokio::time::timeout(Duration::from_secs(5), cmd.output())
                    .await
                    .map_err(|_| "open spotify:search timed out".to_string())?
                    .map_err(|e| format!("failed to launch open: {e}"))?;
                if !out.status.success() {
                    return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
                }
            }
            Ok(json!({ "ok": true, "action": "search_open", "query": query, "uri": uri }))
        }
        other => Err(format!(
            "unsupported spotify_control action '{other}' (expected status|play|pause|playpause|next|previous|volume|shuffle|repeat|play_uri|search_open)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_spotify_status_line() {
        let raw = "playing\tPeople Look East\tChoir of King's College\tAdvent Carols\ttrue\t42.7\t185000\t75\tfalse\ttrue\tspotify:track:123";
        let st = parse_spotify_status_line(raw);
        assert_eq!(st["running"], true);
        assert_eq!(st["state"], "playing");
        assert_eq!(st["track"], "People Look East");
        assert_eq!(st["artist"], "Choir of King's College");
        assert_eq!(st["position_sec"], 43);
        assert_eq!(st["duration_sec"], 185);
        assert_eq!(st["volume"], 75);
        assert_eq!(st["shuffling"], false);
        assert_eq!(st["repeating"], true);
        assert_eq!(
            format_spotify_status_reply(&st),
            "Playing **People Look East** by Choir of King's College."
        );
    }

    #[test]
    fn formats_not_running_status() {
        assert_eq!(
            format_spotify_status_reply(&json!({ "running": false })),
            "Spotify isn't running right now."
        );
    }
}
