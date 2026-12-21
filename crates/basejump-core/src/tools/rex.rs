use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::platform::{Platform, PlatformAction};
use crate::tools::{expanded_cli_path, truncate_output};

const SCAN_WAITING_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RexSessionInfo {
    pub session_id: String,
    pub label: String,
    /// `"local"` or a configured remote host label (e.g. `"dev-box"`).
    pub server: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RexSessionsResult {
    pub sessions: Vec<RexSessionInfo>,
    pub warnings: Vec<String>,
}

pub fn rex_control_tool_def(readonly_only: bool, remote_servers: &[String]) -> Value {
    let actions = if readonly_only {
        json!(["list_sessions", "inspect", "capture", "scan_waiting"])
    } else {
        json!([
            "list_sessions",
            "inspect",
            "focus",
            "capture",
            "send",
            "scan_waiting"
        ])
    };
    let scope_label = if remote_servers.is_empty() {
        "local Rex server".to_string()
    } else {
        format!("local + remote Rex servers ({})", remote_servers.join(", "))
    };
    let desc = if readonly_only {
        format!(
            "Read-only Rex terminal multiplexer inspector across {scope_label} in ONE call (~70ms). Handles JSON schemas automatically — never write `rex | jq` pipelines."
        )
    } else {
        format!(
            "Deep 1-call Rex terminal multiplexer controller across {scope_label} (list_sessions, inspect, focus, capture, send, scan_waiting). Auto-resolves local vs remote sessions and the connected Rex app client ID — prefer this over load_skill('rex') + run_shell."
        )
    };
    let server_desc = if remote_servers.is_empty() {
        "Optional server override: 'local' or a remote Rex host name (auto-resolved if omitted)"
            .to_string()
    } else {
        format!(
            "Optional server override: 'local' or one of [{}] (auto-resolved if omitted)",
            remote_servers.join(", ")
        )
    };

    json!({
        "type": "function",
        "function": {
            "name": "rex_control",
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "'list_sessions': parallel local + configured remote session list; 'inspect': windows/blocks of a session; 'focus': switch Rex app to session/window/block and bring Rex forward; 'capture': read tail lines of active/named block; 'send': send text (+ optional enter) to a terminal block; 'scan_waiting': capture active block tails across sessions to see which agents are waiting on user input"
                    },
                    "session": {
                        "type": "string",
                        "description": "Fuzzy session name or exact session_id (required for inspect, focus, capture, send)"
                    },
                    "server": {
                        "type": "string",
                        "description": server_desc
                    },
                    "window": {
                        "type": "string",
                        "description": "Optional window label or ID (for focus, capture, send)"
                    },
                    "block": {
                        "type": "string",
                        "description": "Optional block label or ID (for focus, capture, send)"
                    },
                    "lines": {
                        "type": "integer",
                        "minimum": 5,
                        "maximum": 300,
                        "description": "Tail line count for capture (default 60) or scan_waiting (default 15)"
                    },
                    "text": {
                        "type": "string",
                        "description": "Text to send to the terminal block when action='send'"
                    },
                    "enter": {
                        "type": "boolean",
                        "description": "Press Enter after sending text when action='send' (default true)"
                    }
                },
                "required": ["action"]
            }
        }
    })
}

async fn run_rex_cli(
    server: Option<&str>,
    args: &[&str],
    timeout_secs: u64,
) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("rex");
    cmd.env("PATH", expanded_cli_path());
    cmd.kill_on_drop(true);
    if let Some(srv) = server
        && !srv.is_empty()
        && !srv.eq_ignore_ascii_case("local")
    {
        cmd.arg("-S").arg(srv);
    }
    cmd.args(args);

    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output())
        .await
        .map_err(|_| format!("rex {:?} timed out after {timeout_secs}s", args))?
        .map_err(|e| format!("failed to run rex: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "rex exited {}: {detail}",
            out.status.code().unwrap_or(-1)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parses verified `rex [-S host] ls --json` output:
/// `{"sessions": [{"session_id": "session:...", "label": "..."}]}`
pub fn parse_rex_sessions_json(raw: &str, server: &str) -> Result<Vec<RexSessionInfo>, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid rex ls JSON ({server}): {e}"))?;
    let arr = val
        .get("sessions")
        .and_then(|v| v.as_array())
        .ok_or_else(|| format!("rex ls JSON ({server}) missing 'sessions' array"))?;

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let session_id = item
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if session_id.is_empty() {
            continue;
        }
        let label = item
            .get("label")
            .and_then(|v| v.as_str())
            .unwrap_or(&session_id)
            .to_string();
        out.push(RexSessionInfo {
            session_id,
            label,
            server: server.to_string(),
        });
    }
    Ok(out)
}

/// Parses verified `rex [-S host] client ls --json` output:
/// `{"clients": [{"client_id": "client:...", "info": {"kind": "app"|"cli", ...}, "connection_state": "connected", ...}]}`
/// Returns the connected `kind == "app"` client ID (falling back to any `kind == "app"` client).
pub fn parse_rex_app_client_id(raw: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw).ok()?;
    let clients = val.get("clients")?.as_array()?;
    let mut fallback: Option<String> = None;
    for c in clients {
        let kind = c
            .get("info")
            .and_then(|i| i.get("kind"))
            .and_then(|k| k.as_str())
            .unwrap_or("");
        if kind != "app" {
            continue;
        }
        let Some(cid) = c.get("client_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let connected = c
            .get("connection_state")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("connected"));
        if connected {
            return Some(cid.to_string());
        }
        if fallback.is_none() {
            fallback = Some(cid.to_string());
        }
    }
    fallback
}

/// Parses verified `rex [-S host] session inspect <ID> --json` into compact summary JSON.
pub fn parse_rex_inspect_json(raw: &str, server: &str) -> Result<Value, String> {
    let val: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid rex session inspect JSON: {e}"))?;
    let session_id = val.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
    let label = val.get("label").and_then(|v| v.as_str()).unwrap_or("");
    let active_window_id = val
        .get("active_window_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut windows_out = Vec::new();
    if let Some(windows) = val.get("windows").and_then(|v| v.as_array()) {
        for w in windows {
            let wid = w.get("window_id").and_then(|v| v.as_str()).unwrap_or("");
            let wlabel = w.get("label").and_then(|v| v.as_str()).unwrap_or("");
            let focused_block_id = w
                .get("focused_block_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let mut blocks_out = Vec::new();
            if let Some(layers) = w.get("layers").and_then(|v| v.as_array()) {
                for layer in layers {
                    if let Some(blocks) = layer.get("blocks").and_then(|v| v.as_array()) {
                        for b in blocks {
                            let bid = b.get("block_id").and_then(|v| v.as_str()).unwrap_or("");
                            let blabel = b.get("label").and_then(|v| v.as_str()).unwrap_or("");
                            let flavor = b.get("flavor").and_then(|v| v.as_str()).unwrap_or("");
                            blocks_out.push(json!({
                                "block_id": bid,
                                "label": blabel,
                                "flavor": flavor,
                                "focused": !focused_block_id.is_empty() && bid == focused_block_id,
                            }));
                        }
                    }
                }
            }
            windows_out.push(json!({
                "window_id": wid,
                "label": wlabel,
                "active": !active_window_id.is_empty() && wid == active_window_id,
                "focused_block_id": focused_block_id,
                "blocks": blocks_out,
            }));
        }
    }

    Ok(json!({
        "server": server,
        "session_id": session_id,
        "label": label,
        "active_window_id": active_window_id,
        "windows": windows_out,
    }))
}

fn norm_tokens(s: &str) -> Vec<String> {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(ToOwned::to_owned)
        .collect()
}

/// Fuzzy-matches a user session query (exact ID, exact label, prefix, substring, or token overlap).
pub fn match_rex_session<'a>(
    sessions: &'a [RexSessionInfo],
    query: &str,
) -> Option<&'a RexSessionInfo> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let q_lower = q.to_ascii_lowercase();
    if let Some(s) = sessions.iter().find(|s| s.session_id == q) {
        return Some(s);
    }
    if let Some(s) = sessions
        .iter()
        .find(|s| s.label.to_ascii_lowercase() == q_lower)
    {
        return Some(s);
    }
    let q_norm = norm_tokens(q).join(" ");
    if q_norm.is_empty() {
        return None;
    }
    if let Some(s) = sessions
        .iter()
        .find(|s| norm_tokens(&s.label).join(" ") == q_norm)
    {
        return Some(s);
    }
    if let Some(s) = sessions
        .iter()
        .find(|s| norm_tokens(&s.label).join(" ").starts_with(&q_norm))
    {
        return Some(s);
    }
    if let Some(s) = sessions
        .iter()
        .find(|s| s.label.to_ascii_lowercase().contains(&q_lower))
    {
        return Some(s);
    }
    let q_toks = norm_tokens(q);
    let mut best: Option<(usize, &RexSessionInfo)> = None;
    for s in sessions {
        let s_toks = norm_tokens(&s.label);
        let hits = q_toks
            .iter()
            .filter(|qt| {
                s_toks
                    .iter()
                    .any(|st| st == *qt || st.contains(qt.as_str()))
            })
            .count();
        if hits > 0 && best.is_none_or(|(b, _)| hits > b) {
            best = Some((hits, s));
        }
    }
    best.map(|(_, s)| s)
}

fn merge_rex_server_results(
    results: Vec<(String, Result<Vec<RexSessionInfo>, String>)>,
) -> Result<RexSessionsResult, String> {
    let mut sessions = Vec::new();
    let mut warnings = Vec::new();
    for (server, res) in results {
        match res {
            Ok(mut items) => sessions.append(&mut items),
            Err(e) => warnings.push(format!("{server}: {e}")),
        }
    }
    if sessions.is_empty() && !warnings.is_empty() {
        return Err(warnings.join("; "));
    }
    Ok(RexSessionsResult { sessions, warnings })
}

/// Lists Rex sessions honoring `server_hint` (`local` vs remote host) before querying local +
/// all configured `remote_servers` in parallel, returning partial-failure warnings instead of
/// silently dropping remote errors.
pub async fn list_rex_sessions_with_warnings(
    server_hint: Option<&str>,
    remote_servers: &[String],
) -> Result<RexSessionsResult, String> {
    match server_hint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(srv) if srv.eq_ignore_ascii_case("local") => {
            let raw = run_rex_cli(None, &["ls", "--json"], 6).await?;
            let sessions = parse_rex_sessions_json(&raw, "local")?;
            Ok(RexSessionsResult {
                sessions,
                warnings: Vec::new(),
            })
        }
        Some(srv) => {
            let raw = run_rex_cli(Some(srv), &["ls", "--json"], 6).await?;
            let sessions = parse_rex_sessions_json(&raw, srv)?;
            Ok(RexSessionsResult {
                sessions,
                warnings: Vec::new(),
            })
        }
        None => {
            let mut targets: Vec<Option<String>> = vec![None];
            for srv in remote_servers {
                let s = srv.trim();
                if !s.is_empty() && !s.eq_ignore_ascii_case("local") {
                    targets.push(Some(s.to_string()));
                }
            }
            let futs = targets.into_iter().map(|target| async move {
                let label = target.clone().unwrap_or_else(|| "local".to_string());
                let res = run_rex_cli(target.as_deref(), &["ls", "--json"], 6)
                    .await
                    .and_then(|raw| parse_rex_sessions_json(&raw, &label));
                (label, res)
            });
            let results = futures_util::future::join_all(futs).await;
            merge_rex_server_results(results)
        }
    }
}

/// Lists all Rex sessions across local and configured remote servers in parallel.
pub async fn list_all_rex_sessions(
    remote_servers: &[String],
) -> Result<Vec<RexSessionInfo>, String> {
    list_rex_sessions_with_warnings(None, remote_servers)
        .await
        .map(|r| r.sessions)
}

async fn resolve_session(
    query: &str,
    server_hint: Option<&str>,
    remote_servers: &[String],
) -> Result<RexSessionInfo, String> {
    let sessions = list_rex_sessions_with_warnings(server_hint, remote_servers)
        .await?
        .sessions;
    match_rex_session(&sessions, query).cloned().ok_or_else(|| {
        let names: Vec<String> = sessions
            .iter()
            .map(|s| format!("{} ({})", s.label, s.server))
            .collect();
        format!(
            "no Rex session matching '{query}'. Available: [{}]",
            names.join(", ")
        )
    })
}

fn server_arg(server: &str) -> Option<&str> {
    if server.eq_ignore_ascii_case("local") {
        None
    } else {
        Some(server)
    }
}

/// Switches the connected Rex desktop app client to a matched session (auto-resolving local vs
/// configured remote hosts and each server's distinct `kind == "app"` client ID) and brings Rex forward.
pub async fn focus_rex_session(
    query: &str,
    server_hint: Option<&str>,
    remote_servers: &[String],
    window: Option<&str>,
    block: Option<&str>,
    platform: Option<&dyn Platform>,
) -> Result<Value, String> {
    let target = resolve_session(query, server_hint, remote_servers).await?;
    let srv = server_arg(&target.server);

    let clients_raw = run_rex_cli(srv, &["client", "ls", "--json"], 6).await?;
    let client_id = parse_rex_app_client_id(&clients_raw).ok_or_else(|| {
        format!(
            "no connected Rex desktop app client found on {}",
            target.server
        )
    })?;

    let sel_arg = format!("session_id={}", target.session_id);
    run_rex_cli(
        srv,
        &["-C", &client_id, "do", "session.select", &sel_arg],
        6,
    )
    .await?;

    if let Some(blk) = block.filter(|s| !s.trim().is_empty()) {
        let _ = run_rex_cli(srv, &["focus", "-s", &target.session_id, "-b", blk], 5).await;
    } else if let Some(win) = window.filter(|s| !s.trim().is_empty()) {
        let _ = run_rex_cli(srv, &["focus", "-s", &target.session_id, "-w", win], 5).await;
    }

    if let Some(plat) = platform {
        let _ = plat.execute(&PlatformAction::OpenApp {
            name: "Rex".to_string(),
        });
    } else {
        #[cfg(target_os = "macos")]
        {
            let mut open_cmd = tokio::process::Command::new("/usr/bin/open");
            open_cmd.args(["-a", "Rex"]).kill_on_drop(true);
            let _ = tokio::time::timeout(Duration::from_secs(5), open_cmd.output()).await;
        }
    }

    Ok(json!({
        "focused": true,
        "session_id": target.session_id,
        "label": target.label,
        "server": target.server,
        "client_id": client_id,
    }))
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    truncate_output(&lines[start..].join("\n"), 3600)
}

fn looks_waiting_for_input(tail: &str) -> bool {
    let last_nonempty: Vec<&str> = tail
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .rev()
        .take(5)
        .collect();
    for line in last_nonempty {
        let lower = line.to_ascii_lowercase();
        if line.ends_with('?')
            || lower.contains("[y/n]")
            || lower.contains("(y/n)")
            || lower.contains("approve")
            || lower.contains("allow?")
            || lower.contains("continue?")
            || lower.contains("proceed")
            || lower.contains("waiting for")
            || lower.contains("press enter")
            || lower.contains("do you want")
        {
            return true;
        }
    }
    false
}

pub async fn run_rex_control(args: &Value, remote_servers: &[String]) -> Result<Value, String> {
    run_rex_control_with_platform(args, remote_servers, None).await
}

pub async fn run_rex_control_with_platform(
    args: &Value,
    remote_servers: &[String],
    platform: Option<&dyn Platform>,
) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let server_hint = args
        .get("server")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let session_q = args
        .get("session")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or("");
    let window = args
        .get("window")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let block = args
        .get("block")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    match action.as_str() {
        "list_sessions" => {
            let res = list_rex_sessions_with_warnings(server_hint, remote_servers).await?;
            let local_count = res.sessions.iter().filter(|s| s.server == "local").count();
            let remote_count = res.sessions.len() - local_count;
            let mut payload = json!({
                "count": res.sessions.len(),
                "local_count": local_count,
                "remote_count": remote_count,
                "sessions": res.sessions,
            });
            if !res.warnings.is_empty() {
                payload["warnings"] = json!(res.warnings);
            }
            Ok(payload)
        }
        "inspect" => {
            if session_q.is_empty() {
                return Err("rex_control(inspect) requires 'session'".into());
            }
            let target = resolve_session(session_q, server_hint, remote_servers).await?;
            let raw = run_rex_cli(
                server_arg(&target.server),
                &["session", "inspect", &target.session_id, "--json"],
                6,
            )
            .await?;
            parse_rex_inspect_json(&raw, &target.server)
        }
        "focus" => {
            if session_q.is_empty() {
                return Err("rex_control(focus) requires 'session'".into());
            }
            focus_rex_session(
                session_q,
                server_hint,
                remote_servers,
                window,
                block,
                platform,
            )
            .await
        }
        "capture" => {
            if session_q.is_empty() {
                return Err("rex_control(capture) requires 'session'".into());
            }
            let lines = args
                .get("lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(60)
                .clamp(5, 300) as usize;
            let target = resolve_session(session_q, server_hint, remote_servers).await?;
            let mut cli_args: Vec<&str> = vec!["capture", "-s", &target.session_id, "--trim"];
            if let Some(w) = window {
                cli_args.extend(["-w", w]);
            }
            if let Some(b) = block {
                cli_args.extend(["-b", b]);
            }
            let raw = run_rex_cli(server_arg(&target.server), &cli_args, 6).await?;
            let tail = tail_lines(&raw, lines);
            Ok(json!({
                "session_id": target.session_id,
                "label": target.label,
                "server": target.server,
                "waiting_hint": looks_waiting_for_input(&tail),
                "output": tail,
            }))
        }
        "send" => {
            if session_q.is_empty() {
                return Err("rex_control(send) requires 'session'".into());
            }
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if text.is_empty() {
                return Err("rex_control(send) requires non-empty 'text'".into());
            }
            let enter = args.get("enter").and_then(|v| v.as_bool()).unwrap_or(true);
            let target = resolve_session(session_q, server_hint, remote_servers).await?;
            let srv = server_arg(&target.server);

            let mut send_args: Vec<&str> = vec!["send", "-s", &target.session_id];
            if let Some(w) = window {
                send_args.extend(["-w", w]);
            }
            if let Some(b) = block {
                send_args.extend(["-b", b]);
            }
            send_args.push("--");
            send_args.push(text);
            run_rex_cli(srv, &send_args, 6).await?;

            if enter {
                let mut key_args: Vec<&str> = vec!["send-key", "-s", &target.session_id];
                if let Some(w) = window {
                    key_args.extend(["-w", w]);
                }
                if let Some(b) = block {
                    key_args.extend(["-b", b]);
                }
                key_args.push("enter");
                run_rex_cli(srv, &key_args, 6).await?;
            }

            Ok(json!({
                "sent": true,
                "session_id": target.session_id,
                "label": target.label,
                "server": target.server,
                "enter": enter,
            }))
        }
        "scan_waiting" => {
            let lines = args
                .get("lines")
                .and_then(|v| v.as_u64())
                .unwrap_or(15)
                .clamp(5, 60) as usize;
            let res = list_rex_sessions_with_warnings(server_hint, remote_servers).await?;
            let sem = Arc::new(Semaphore::new(SCAN_WAITING_CONCURRENCY));
            let unreachable = Arc::new(Mutex::new(HashSet::<String>::new()));

            let futs = res.sessions.into_iter().map(|s| {
                let sem = sem.clone();
                let unreachable = unreachable.clone();
                async move {
                    let _permit = sem.acquire_owned().await.ok();
                    let already_down = unreachable
                        .lock()
                        .map(|set| set.contains(&s.server))
                        .unwrap_or(false);
                    if already_down {
                        return json!({
                            "session_id": s.session_id,
                            "label": s.label,
                            "server": s.server,
                            "waiting": false,
                            "error": format!("skipped: server '{}' timed out earlier", s.server),
                        });
                    }
                    let cap = run_rex_cli(
                        server_arg(&s.server),
                        &["capture", "-s", &s.session_id, "--trim"],
                        5,
                    )
                    .await;
                    match cap {
                        Ok(raw) => {
                            let tail = tail_lines(&raw, lines);
                            let waiting = looks_waiting_for_input(&tail);
                            json!({
                                "session_id": s.session_id,
                                "label": s.label,
                                "server": s.server,
                                "waiting": waiting,
                                "tail": tail,
                            })
                        }
                        Err(e) => {
                            if e.contains("timed out")
                                && let Ok(mut set) = unreachable.lock()
                            {
                                set.insert(s.server.clone());
                            }
                            json!({
                                "session_id": s.session_id,
                                "label": s.label,
                                "server": s.server,
                                "waiting": false,
                                "error": e,
                            })
                        }
                    }
                }
            });
            let results: Vec<Value> = futures_util::future::join_all(futs).await;
            let waiting_count = results
                .iter()
                .filter(|r| r.get("waiting").and_then(|v| v.as_bool()).unwrap_or(false))
                .count();
            let mut payload = json!({
                "scanned": results.len(),
                "waiting_count": waiting_count,
                "sessions": results,
            });
            if !res.warnings.is_empty() {
                payload["warnings"] = json!(res.warnings);
            }
            Ok(payload)
        }
        other => Err(format!(
            "unsupported rex_control action '{other}' (allowed: list_sessions, inspect, focus, capture, send, scan_waiting)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verified_rex_ls_and_client_and_inspect_schemas() {
        let ls_json = r#"{"sessions":[{"session_id":"session:01a","label":"Acme Ops"},{"session_id":"session:01b","label":"homelab"}]}"#;
        let sessions = parse_rex_sessions_json(ls_json, "dev-box").unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "session:01a");
        assert_eq!(sessions[0].label, "Acme Ops");
        assert_eq!(sessions[0].server, "dev-box");

        // Fuzzy session lookup
        assert_eq!(
            match_rex_session(&sessions, "acme ops").unwrap().session_id,
            "session:01a"
        );
        assert_eq!(
            match_rex_session(&sessions, "Homelab").unwrap().session_id,
            "session:01b"
        );
        assert_eq!(
            match_rex_session(&sessions, "acme").unwrap().session_id,
            "session:01a"
        );

        // Verified client ls schema picks connected kind=="app" over cli
        let clients_json = r#"{
            "clients": [
                {"client_id": "client:cli1", "info": {"kind": "cli", "name": "rex"}, "connection_state": "connected"},
                {"client_id": "client:old", "info": {"kind": "app", "name": "Rex"}, "connection_state": "disconnected"},
                {"client_id": "client:01a2920c", "info": {"kind": "app", "name": "Rex", "label": "workstation"}, "connection_state": "connected", "session_ids": ["session:01a"]}
            ]
        }"#;
        assert_eq!(
            parse_rex_app_client_id(clients_json),
            Some("client:01a2920c".to_string())
        );

        // Verified session inspect schema
        let inspect_json = r#"{
            "session_id": "session:01b",
            "label": "homelab",
            "active_window_id": "win:1",
            "windows": [{
                "window_id": "win:1",
                "label": "main",
                "focused_block_id": "blk:2",
                "layers": [{"blocks": [
                    {"block_id": "blk:1", "label": "logs", "flavor": "terminal"},
                    {"block_id": "blk:2", "label": "agent", "flavor": "terminal"}
                ]}]
            }]
        }"#;
        let summary = parse_rex_inspect_json(inspect_json, "dev-box").unwrap();
        assert_eq!(summary["label"], "homelab");
        assert_eq!(summary["windows"][0]["active"], true);
        assert_eq!(summary["windows"][0]["blocks"][1]["focused"], true);
    }

    #[test]
    fn rex_control_schema_omits_kill_action() {
        let def = rex_control_tool_def(false, &["dev-box".to_string()]);
        let actions = def["function"]["parameters"]["properties"]["action"]["enum"]
            .as_array()
            .unwrap();
        assert!(!actions.iter().any(|v| v.as_str() == Some("kill")));
    }

    #[test]
    fn detects_waiting_terminal_prompts() {
        assert!(looks_waiting_for_input("Building...\nAllow command? [y/N]"));
        assert!(looks_waiting_for_input("Should I deploy to staging?"));
        assert!(!looks_waiting_for_input(
            "Compiling basejump-core v0.1.0\nFinished dev profile"
        ));
    }

    #[test]
    fn surfaces_remote_failure_as_warning_instead_of_silently_reporting_zero() {
        let local = Ok(vec![RexSessionInfo {
            session_id: "session:1".into(),
            label: "basejump".into(),
            server: "local".into(),
        }]);
        let remote = Err("rex [\"ls\", \"--json\"] timed out after 6s".into());
        let merged =
            merge_rex_server_results(vec![("local".into(), local), ("dev-box".into(), remote)])
                .expect("partial success");
        assert_eq!(merged.sessions.len(), 1);
        assert_eq!(merged.warnings.len(), 1);
        assert!(merged.warnings[0].contains("dev-box"));

        // Both failing returns Err.
        let both_err = merge_rex_server_results(vec![
            ("local".into(), Err("local down".into())),
            ("dev-box".into(), Err("remote down".into())),
        ]);
        assert!(both_err.is_err());
    }
}
