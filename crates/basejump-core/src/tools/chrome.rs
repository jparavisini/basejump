#[cfg(target_os = "macos")]
use std::time::Duration;

use serde_json::{Value, json};

use crate::config::BrowserConfig;

#[cfg(target_os = "macos")]
const OSASCRIPT_TIMEOUT_SECS: u64 = 5;

pub fn chrome_focus_tool_def() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "chrome_focus",
            "description": "Instantly focus Work or Personal Google Chrome, jump to a matching open tab by title/URL keyword, or open/navigate to a URL in ONE fast call (~80ms). Prefer this over multi-step osascript or clicking Chrome tabs.",
            "parameters": {
                "type": "object",
                "properties": {
                    "profile": {
                        "type": "string",
                        "enum": ["personal", "work"],
                        "description": "Which Chrome profile window: 'personal' or 'work' (classified using configured [browser].work_url_markers)"
                    },
                    "tab_query": {
                        "type": "string",
                        "description": "Optional case-insensitive substring to match against open tab URLs or titles (e.g. 'mail.google.com', 'Spotify', 'Linear')"
                    },
                    "url": {
                        "type": "string",
                        "description": "Optional URL to open if no matching tab exists, OR to navigate the matched tab to when navigate_existing=true"
                    },
                    "navigate_existing": {
                        "type": "boolean",
                        "description": "If true and a tab matching tab_query is found, navigate that tab directly to `url` (e.g. jump webmail back to its inbox URL)"
                    }
                }
            }
        }
    })
}

pub fn chrome_tabs_tool_def(readonly_only: bool) -> Value {
    let actions = if readonly_only {
        json!(["list"])
    } else {
        json!(["list", "close"])
    };
    let desc = if readonly_only {
        "List all open Google Chrome tabs across Work and Personal windows (~40ms)."
    } else {
        "List all open Google Chrome tabs across Work and Personal windows (~40ms) OR atomically close multiple tabs by ID in ONE call (e.g. closing dead OAuth callbacks or duplicate tabs). Prefer this over writing AppleScript loops."
    };
    json!({
        "type": "function",
        "function": {
            "name": "chrome_tabs",
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "'list' returns every tab's id (e.g. 'w1t4'), profile ('work'|'personal'), active flag, title, and URL; 'close' closes all tab_ids safely in reverse order in one atomic step"
                    },
                    "profile": {
                        "type": "string",
                        "enum": ["personal", "work"],
                        "description": "Optional filter for action='list'"
                    },
                    "tab_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Tab IDs from action='list' (e.g. ['w1t3', 'w1t7']) to close when action='close'"
                    }
                },
                "required": ["action"]
            }
        }
    })
}

#[cfg(any(target_os = "macos", test))]
fn escape_applescript_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], " ")
}

#[cfg(target_os = "macos")]
async fn run_osascript(script: &str) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("/usr/bin/osascript");
    cmd.arg("-e").arg(script).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(OSASCRIPT_TIMEOUT_SECS), cmd.output())
        .await
        .map_err(|_| format!("osascript timed out after {OSASCRIPT_TIMEOUT_SECS}s"))?
        .map_err(|e| format!("failed to launch osascript: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(any(target_os = "macos", test))]
fn build_tab_match_condition(query_raw: &str) -> String {
    let trimmed = query_raw.trim();
    if trimmed.is_empty() {
        return "false".to_string();
    }
    let words: Vec<String> = trimmed
        .split_whitespace()
        .map(escape_applescript_str)
        .filter(|w| !w.is_empty())
        .collect();
    if words.len() <= 1 {
        return "(u contains q or tt contains q)".to_string();
    }
    let word_clauses: Vec<String> = words
        .iter()
        .map(|w| format!("(u contains \"{w}\" or tt contains \"{w}\")"))
        .collect();
    format!(
        "(u contains q or tt contains q or ({}))",
        word_clauses.join(" and ")
    )
}

#[cfg(any(target_os = "macos", test))]
fn build_work_url_condition(work_url_markers: &[String]) -> Option<String> {
    let clauses: Vec<String> = work_url_markers
        .iter()
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .map(|m| format!("u contains \"{}\"", escape_applescript_str(m)))
        .collect();
    if clauses.is_empty() {
        None
    } else {
        Some(clauses.join(" or "))
    }
}

#[cfg(any(target_os = "macos", test))]
fn build_chrome_focus_script(
    want_work: Option<bool>,
    tab_query: Option<&str>,
    url: Option<&str>,
    navigate_existing: bool,
    work_url_markers: &[String],
) -> String {
    let want_work_mode = match want_work {
        Some(true) => "work",
        Some(false) => "personal",
        None => "auto",
    };
    let query_raw = tab_query.unwrap_or("").trim();
    let query = escape_applescript_str(query_raw);
    let target_url = escape_applescript_str(url.unwrap_or("").trim());
    let nav_flag = if navigate_existing { "true" } else { "false" };
    let match_cond = build_tab_match_condition(query_raw);
    let work_check_block = match build_work_url_condition(work_url_markers) {
        Some(cond) => format!(
            "      repeat with t from 1 to tabCount\n        set u to item t of urls\n        if {cond} then\n          set isWorkWin to true\n          exit repeat\n        end if\n      end repeat"
        ),
        None => String::new(),
    };

    format!(
        r#"tell application "Google Chrome"
  set profileMode to "{want_work_mode}"
  set q to "{query}"
  set targetUrl to "{target_url}"
  set navExisting to {nav_flag}
  if (count of windows) is 0 then
    if q is not "" and targetUrl is "" then
      return "tab_not_found"
    end if
    activate
    return "no_windows"
  end if
  set targetWin to 0
  set targetTab to 0
  set workWin to 0
  set personalWin to 0

  repeat with w from 1 to count of windows
    set isWorkWin to false
    set tabCount to count of tabs of window w
    if tabCount > 0 then
      set urls to URL of tabs of window w
      set titles to title of tabs of window w
{work_check_block}
      if q is not "" and targetWin is 0 then
        set profileMatch to (profileMode is "auto") or (profileMode is "work" and isWorkWin) or (profileMode is "personal" and not isWorkWin)
        if profileMatch then
          repeat with t from 1 to tabCount
            set u to item t of urls
            set tt to item t of titles
            if {match_cond} then
              set targetWin to w
              set targetTab to t
              exit repeat
            end if
          end repeat
        end if
      end if
    end if
    if isWorkWin and workWin is 0 then
      set workWin to w
    else if (not isWorkWin) and personalWin is 0 then
      set personalWin to w
    end if
  end repeat

  if targetWin > 0 then
    set active tab index of window targetWin to targetTab
    if navExisting and targetUrl is not "" then
      set URL of tab targetTab of window targetWin to targetUrl
    end if
    set index of window targetWin to 1
    activate
    return "focused_tab:" & (title of tab targetTab of window targetWin)
  end if

  if q is not "" and targetUrl is "" then
    return "tab_not_found"
  end if

  if profileMode is "work" then
    set chosenWin to workWin
  else if profileMode is "personal" then
    set chosenWin to personalWin
  else
    set chosenWin to 1
  end if
  if chosenWin is 0 then set chosenWin to 1

  if targetUrl is not "" then
    tell window chosenWin
      make new tab with properties {{URL:targetUrl}}
    end tell
  end if
  set index of window chosenWin to 1
  activate
  return "focused_window:" & (title of window chosenWin)
end tell"#
    )
}

#[cfg(any(target_os = "macos", test))]
fn build_chrome_tabs_list_script(work_url_markers: &[String]) -> String {
    let work_check_block = match build_work_url_condition(work_url_markers) {
        Some(cond) => format!(
            "      repeat with t from 1 to tabCount\n        set u to item t of urls\n        if {cond} then\n          set isWork to true\n          exit repeat\n        end if\n      end repeat"
        ),
        None => String::new(),
    };
    format!(
        r#"tell application "Google Chrome"
  set sep to character id 9
  set outLines to {{}}
  set winCount to count of windows
  repeat with w from 1 to winCount
    set isWork to false
    set tabCount to count of tabs of window w
    if tabCount > 0 then
      set actIdx to active tab index of window w
      set urls to URL of tabs of window w
      set titles to title of tabs of window w
{work_check_block}
      set prof to "personal"
      if isWork then set prof to "work"
      repeat with t from 1 to tabCount
        set u to item t of urls
        set ttl to item t of titles
        set act to "0"
        if t is actIdx then set act to "1"
        set end of outLines to ("w" & w & "t" & t & sep & prof & sep & act & sep & ttl & sep & u)
      end repeat
    end if
  end repeat
  set AppleScript's text item delimiters to linefeed
  return outLines as text
end tell"#
    )
}

#[cfg(any(target_os = "macos", test))]
fn parse_chrome_tabs_stdout(stdout: &str, want_work: Option<bool>) -> Vec<Value> {
    let mut tabs = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.splitn(5, '\t').collect();
        if parts.len() < 5 {
            continue;
        }
        let profile = parts[1];
        if let Some(w) = want_work
            && ((w && profile != "work") || (!w && profile != "personal"))
        {
            continue;
        }
        tabs.push(json!({
            "id": parts[0],
            "profile": profile,
            "active": parts[2] == "1",
            "title": parts[3],
            "url": parts[4],
        }));
    }
    tabs
}

/// Fast single-shot Chrome window/tab/URL controller (~80–220 ms on macOS).
/// Shared by both System-1 reflexes and the planner's `chrome_focus` tool.
pub async fn run_chrome_focus(
    want_work: Option<bool>,
    tab_query: Option<&str>,
    url: Option<&str>,
    navigate_existing: bool,
) -> Result<String, String> {
    run_chrome_focus_with_markers(want_work, tab_query, url, navigate_existing, &[]).await
}

pub async fn run_chrome_focus_with_markers(
    want_work: Option<bool>,
    tab_query: Option<&str>,
    url: Option<&str>,
    navigate_existing: bool,
    work_url_markers: &[String],
) -> Result<String, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            want_work,
            tab_query,
            url,
            navigate_existing,
            work_url_markers,
        );
        Err("chrome_focus AppleScript helper is macOS-only".into())
    }

    #[cfg(target_os = "macos")]
    {
        let script = build_chrome_focus_script(
            want_work,
            tab_query,
            url,
            navigate_existing,
            work_url_markers,
        );
        let out = run_osascript(&script).await?;
        if out == "tab_not_found" {
            let q = tab_query.unwrap_or("").trim();
            return Err(format!("no open Chrome tab matching '{q}'"));
        }
        Ok(out)
    }
}

/// Navigates the active Chrome mail tab (or open configured webmail tab) straight to its Inbox URL.
pub async fn run_chrome_go_to_inbox() -> Result<String, String> {
    run_chrome_go_to_inbox_with_config(&BrowserConfig::default()).await
}

pub async fn run_chrome_go_to_inbox_with_config(browser: &BrowserConfig) -> Result<String, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = browser;
        Err("go_to_inbox AppleScript helper is macOS-only".into())
    }

    #[cfg(target_os = "macos")]
    {
        let personal_host = escape_applescript_str(
            browser
                .personal_mail_host()
                .as_deref()
                .unwrap_or("mail.google.com"),
        );
        let personal_url = escape_applescript_str(&browser.personal_mail_url);
        let work_host = escape_applescript_str(
            browser
                .work_mail_host()
                .as_deref()
                .unwrap_or("mail.google.com"),
        );
        let work_url = escape_applescript_str(&browser.work_mail_url);

        let script = format!(
            r#"tell application "Google Chrome"
  if (count of windows) is 0 then return "no_windows"
  set curUrl to URL of active tab of front window
  if curUrl contains "{personal_host}" then
    set URL of active tab of front window to "{personal_url}"
    activate
    return "personal_inbox"
  else if curUrl contains "{work_host}" then
    set URL of active tab of front window to "{work_url}"
    activate
    return "work_inbox"
  else if curUrl contains "mail.proton.me" then
    set URL of active tab of front window to "https://mail.proton.me/u/0/inbox"
    activate
    return "proton_inbox"
  else if curUrl contains "mail.google.com" then
    set URL of active tab of front window to "https://mail.google.com/mail/u/0/#inbox"
    activate
    return "gmail_inbox"
  end if
  repeat with w from 1 to count of windows
    set tabCount to count of tabs of window w
    if tabCount > 0 then
      set urls to URL of tabs of window w
      repeat with t from 1 to tabCount
        set u to item t of urls
        if u contains "{personal_host}" then
          set active tab index of window w to t
          set URL of tab t of window w to "{personal_url}"
          set index of window w to 1
          activate
          return "personal_inbox"
        else if u contains "{work_host}" then
          set active tab index of window w to t
          set URL of tab t of window w to "{work_url}"
          set index of window w to 1
          activate
          return "work_inbox"
        end if
      end repeat
    end if
  end repeat
  return "not_found"
end tell"#
        );

        let s = run_osascript(&script).await?;
        if matches!(
            s.as_str(),
            "personal_inbox" | "work_inbox" | "proton_inbox" | "gmail_inbox"
        ) {
            Ok(s)
        } else {
            Err(s)
        }
    }
}

pub fn url_encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 2);
    for b in q.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// Opens a fresh Google search tab in Personal Chrome in one fast call (~80 ms).
pub async fn run_chrome_web_search(query: &str) -> Result<String, String> {
    run_chrome_web_search_with_markers(query, &[]).await
}

pub async fn run_chrome_web_search_with_markers(
    query: &str,
    work_url_markers: &[String],
) -> Result<String, String> {
    let url = format!(
        "https://www.google.com/search?q={}",
        url_encode_query(query.trim())
    );
    run_chrome_focus_with_markers(Some(false), None, Some(&url), false, work_url_markers).await
}

fn parse_chrome_tab_id(id: &str) -> Option<(usize, usize)> {
    let rest = id.trim().strip_prefix('w')?;
    let (w_str, t_str) = rest.split_once('t')?;
    let w: usize = w_str.parse().ok()?;
    let t: usize = t_str.parse().ok()?;
    if w == 0 || t == 0 {
        return None;
    }
    Some((w, t))
}

/// Lists all open Chrome tabs across windows with compact `w<W>t<T>` IDs and profile labels.
pub async fn run_chrome_tabs_list(want_work: Option<bool>) -> Result<Vec<Value>, String> {
    run_chrome_tabs_list_with_markers(want_work, &[]).await
}

pub async fn run_chrome_tabs_list_with_markers(
    want_work: Option<bool>,
    work_url_markers: &[String],
) -> Result<Vec<Value>, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (want_work, work_url_markers);
        Err("chrome_tabs is currently implemented for macOS Google Chrome".into())
    }
    #[cfg(target_os = "macos")]
    {
        let script = build_chrome_tabs_list_script(work_url_markers);
        let stdout = run_osascript(&script).await?;
        Ok(parse_chrome_tabs_stdout(&stdout, want_work))
    }
}

/// Atomically closes multiple Chrome tabs in reverse `(window, tab)` order so indices never shift.
pub async fn run_chrome_tabs_close(tab_ids: &[String]) -> Result<usize, String> {
    let mut parsed: Vec<(usize, usize)> = tab_ids
        .iter()
        .filter_map(|id| parse_chrome_tab_id(id))
        .collect();
    parsed.sort_unstable();
    parsed.dedup();
    parsed.reverse(); // highest window & highest tab index first!
    if parsed.is_empty() {
        return Err("no valid tab_ids provided (expected format like 'w1t4')".into());
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err("chrome_tabs is currently implemented for macOS Google Chrome".into())
    }
    #[cfg(target_os = "macos")]
    {
        let mut script =
            String::from("tell application \"Google Chrome\"\n  set closedCount to 0\n");
        for (w, t) in &parsed {
            script.push_str(&format!(
                "  try\n    close tab {t} of window {w}\n    set closedCount to closedCount + 1\n  end try\n"
            ));
        }
        script.push_str("  return closedCount as text\nend tell");

        let s = run_osascript(&script).await?;
        Ok(s.parse::<usize>().unwrap_or(parsed.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tabs_list_script_uses_char_id_9_and_bulk_ipc() {
        let markers = vec!["work.example.com".to_string(), "linear.app".to_string()];
        let script = build_chrome_tabs_list_script(&markers);
        assert!(script.contains("set sep to character id 9"));
        assert!(script.contains("URL of tabs of window w"));
        assert!(script.contains("title of tabs of window w"));
        assert!(
            !script.contains("& tab &"),
            "must never use Chrome's 'tab' class literal as delimiter"
        );
        assert!(script.contains("\"work.example.com\""));
        assert!(script.contains("\"linear.app\""));

        // Empty markers emits clean script with no hardcoded company domains.
        let empty = build_chrome_tabs_list_script(&[]);
        assert!(!empty.contains("work.example.com"));
    }

    #[test]
    fn focus_script_uses_bulk_ipc_configured_markers_and_never_steals_focus_on_miss() {
        let markers = vec![
            "work.example.com".to_string(),
            "mail.google.com".to_string(),
        ];
        let script =
            build_chrome_focus_script(Some(true), Some("release notes"), None, false, &markers);
        assert!(script.contains("URL of tabs of window w"));
        assert!(script.contains("title of tabs of window w"));
        assert!(script.contains("\"work.example.com\""));
        assert!(script.contains("set profileMatch to"));
        assert!(
            script.contains(
                "if q is not \"\" and targetUrl is \"\" then\n    return \"tab_not_found\""
            )
        );
        // Multi-word query matches multi-word titles reliably.
        assert!(script.contains("u contains \"release\" or tt contains \"release\""));
        assert!(script.contains("u contains \"notes\" or tt contains \"notes\""));
    }

    #[test]
    fn escape_applescript_str_sanitizes_quotes_backslashes_and_newlines() {
        let raw = "foo\"bar\\baz\r\nend tell\ntell app";
        let escaped = escape_applescript_str(raw);
        assert!(!escaped.contains('\r'));
        assert!(!escaped.contains('\n'));
        assert!(escaped.contains("\\\""));
        assert!(escaped.contains("\\\\"));
    }

    #[test]
    fn parses_tab_delimited_chrome_tabs_and_filters_by_profile() {
        let mut lines = Vec::new();
        for i in 1..=10 {
            lines.push(format!(
                "w1t{i}\tpersonal\t{}\tPersonal Tab {i}\thttps://example.com/{i}",
                if i == 1 { "1" } else { "0" }
            ));
        }
        for i in 1..=31 {
            lines.push(format!(
                "w2t{i}\twork\t{}\tWork Tab {i}\thttps://work.example.com/{i}",
                if i == 1 { "1" } else { "0" }
            ));
        }
        let stdout = lines.join("\n");
        let all = parse_chrome_tabs_stdout(&stdout, None);
        assert_eq!(all.len(), 41);
        assert_eq!(parse_chrome_tabs_stdout(&stdout, Some(true)).len(), 31);
        assert_eq!(parse_chrome_tabs_stdout(&stdout, Some(false)).len(), 10);
        assert_eq!(all[0]["id"], "w1t1");
        assert_eq!(all[0]["active"], true);
        assert_eq!(all[1]["active"], false);
    }
}
