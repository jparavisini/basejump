use crate::platform::{AxElement, AxFocusSummary, PlatformAction, UiElement};

pub fn evaluate_destructive_risk(
    action: &PlatformAction,
    ax_element: Option<&AxElement>,
    focus: Option<&AxFocusSummary>,
) -> Option<String> {
    evaluate_destructive_risk_with_prompt(action, ax_element, focus, "")
}

pub fn evaluate_destructive_risk_with_prompt(
    action: &PlatformAction,
    ax_element: Option<&AxElement>,
    focus: Option<&AxFocusSummary>,
    user_prompt: &str,
) -> Option<String> {
    let prompt_lower = user_prompt.to_ascii_lowercase();
    match action {
        PlatformAction::TypeText { text } => evaluate_shell_risk(text),
        PlatformAction::PressKey { combo } => {
            let lower = combo.to_ascii_lowercase();
            if matches!(lower.as_str(), "cmd+q" | "super+q" | "alt+f4") {
                return Some(format!("quitting application via '{combo}'"));
            }
            // In mail clients (Proton Mail, Gmail, Apple Mail), single-key `a` (archive) or
            // `#`/`delete`/`backspace` (trash) can mutate hundreds of selected emails instantly.
            // Require explicit confirmation unless the user's current utterance explicitly asked
            // to archive/delete/trash.
            let in_mail_app = focus
                .map(|f| {
                    let hay = format!("{} {}", f.app_name, f.window_title).to_ascii_lowercase();
                    hay.contains("proton mail")
                        || hay.contains("gmail")
                        || hay.contains("mail.google")
                        || f.app_name.eq_ignore_ascii_case("Mail")
                })
                .unwrap_or(false);
            if in_mail_app {
                let is_archive_key = lower == "a" || lower == "e";
                let is_trash_key = matches!(lower.as_str(), "#" | "delete" | "backspace" | "t");
                if is_archive_key && !prompt_lower.contains("archive") {
                    return Some(format!(
                        "pressing '{combo}' (archive) in mail without explicit 'archive' instruction"
                    ));
                }
                if is_trash_key
                    && !prompt_lower.contains("delete")
                    && !prompt_lower.contains("trash")
                {
                    return Some(format!(
                        "pressing '{combo}' (delete/trash) in mail without explicit instruction"
                    ));
                }
            }
            // In messaging apps (Messages, Slack, Signal), pressing Return/Enter/cmd+Return can
            // immediately transmit a message to a real person or channel. Gate it unless the user's
            // current prompt explicitly asks to send/reply/respond/text/message/tell.
            let in_messaging_app = focus
                .map(|f| {
                    f.app_name.eq_ignore_ascii_case("Messages")
                        || f.app_name.eq_ignore_ascii_case("Slack")
                        || f.app_name.eq_ignore_ascii_case("Signal")
                })
                .unwrap_or(false);
            if in_messaging_app {
                let is_send_key = matches!(
                    lower.as_str(),
                    "return" | "enter" | "cmd+return" | "cmd+enter"
                );
                let explicit_send_intent = prompt_lower.contains("send")
                    || prompt_lower.contains("reply")
                    || prompt_lower.contains("respond")
                    || prompt_lower.starts_with("text ")
                    || prompt_lower.contains(" text ")
                    || prompt_lower.starts_with("message ")
                    || prompt_lower.starts_with("tell ")
                    || prompt_lower.contains(" tell ");
                if is_send_key && !explicit_send_intent {
                    return Some(format!(
                        "pressing '{combo}' in {} without explicit send/reply instruction",
                        focus
                            .map(|f| f.app_name.as_str())
                            .unwrap_or("messaging app")
                    ));
                }
            }
            None
        }
        PlatformAction::Click { .. } => {
            let elem = ax_element?;
            evaluate_danger_label(&elem.combined_label(), &prompt_lower)
        }
        _ => None,
    }
}

pub fn evaluate_ui_element_risk(elem: &UiElement, user_prompt: &str) -> Option<String> {
    // Toggling checkboxes/switches/radios or selecting rows/tabs does not execute destructive actions.
    if matches!(
        elem.role.as_str(),
        "checkbox" | "switch" | "radio" | "tab" | "row" | "textbox" | "combobox"
    ) {
        return None;
    }
    evaluate_danger_label(&elem.combined_label(), &user_prompt.to_ascii_lowercase())
}

fn evaluate_danger_label(raw_label: &str, prompt_lower: &str) -> Option<String> {
    let label = raw_label.to_ascii_lowercase();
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
    for kw in always_confirm_labels {
        if label.contains(kw) {
            return Some(format!("clicking potentially destructive control '{kw}'"));
        }
    }
    if label.contains("archive") && !prompt_lower.contains("archive") {
        return Some("clicking 'archive' without explicit 'archive' instruction".into());
    }
    None
}

pub fn evaluate_shell_risk(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let danger_tokens = [
        "rm -rf",
        "rm -fr",
        "rm -r ",
        "sudo ",
        "mkfs",
        "dd if=",
        ":(){",
        "drop table",
        "drop database",
        "git push --force",
        "git reset --hard",
        "rex kill",
        "kill -9",
        "pkill ",
        "shutdown",
        "reboot",
    ];
    for tok in danger_tokens {
        if lower.contains(tok) {
            return Some(format!(
                "potentially destructive command containing '{tok}'"
            ));
        }
    }
    None
}

/// Strict quote- and heredoc-aware allowlist validator for `run_shell`.
/// Verifies every top-level command in a pipeline / chain (`|`, `&&`, `||`, `;`, newlines)
/// uses an executable in `allowlist`, and blocks command substitution (`$(...)` / backticks),
/// AppleScript `do shell script` escapes, and arbitrary file output redirects.
pub fn check_shell_allowlist(cmd: &str, allowlist: &[String]) -> Result<(), String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err("empty command".into());
    }
    if allowlist.is_empty() {
        return Err("run_shell is disabled (shell.allowlist is empty)".into());
    }

    let allowed_display = allowlist.join(", ");
    let segments = split_shell_segments_safe(trimmed)?;
    if segments.is_empty() {
        return Err("no executable found in command".into());
    }

    for seg in &segments {
        let exe = extract_segment_executable(seg)?;
        if !allowlist.iter().any(|a| a.trim() == exe) {
            return Err(format!(
                "'{exe}' is not allowed (allowed: {allowed_display})"
            ));
        }
        if exe == "osascript" && seg.to_ascii_lowercase().contains("do shell script") {
            return Err("osascript 'do shell script' is blocked by shell allowlist".into());
        }
    }
    Ok(())
}

/// Returns true for known read-only CLI queries (Rex, Things, GitHub, Linear, Git) so they skip
/// the extra System-1 Gate risk-scoring RTT. Rejects chained/backgrounded commands (`&`, `&&`,
/// `||`, `;`, newlines) and mutating `git branch` flags (`-d`, `-D`, `-m`, `-M`, `-c`, `-C`).
pub fn is_known_readonly_shell(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty()
        || trimmed.contains('&')
        || trimmed.contains("||")
        || trimmed.contains(';')
        || trimmed.contains('\n')
        || trimmed.contains('\r')
    {
        return false;
    }

    // If piped, allow only pure read-only filters after the first stage.
    let mut stages = trimmed.split('|');
    let first = stages.next().unwrap_or("").trim();
    for tail in stages {
        let exe = tail
            .split_whitespace()
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("");
        if !matches!(exe, "jq" | "head" | "tail" | "grep") {
            return false;
        }
    }

    // Guard `git branch` against delete/move/copy flags.
    if first == "git branch" || first.starts_with("git branch ") {
        let mutating = first.split_whitespace().skip(2).any(|arg| {
            matches!(
                arg,
                "-d" | "-D" | "--delete" | "-m" | "-M" | "--move" | "-c" | "-C" | "--copy"
            )
        });
        return !mutating;
    }

    // Normalize optional `rex -S <host> ...` remote server flag to `rex ...` when <host> is a
    // plain hostname token (no shell metacharacters or flags).
    let normalized_first = normalize_rex_remote_flag(first);
    let first_ref = normalized_first.as_deref().unwrap_or(first);

    let safe_prefixes = [
        "rex ls",
        "rex list",
        "rex hosts",
        "rex whoami",
        "rex client ls",
        "rex window ls",
        "rex block ls",
        "rex session inspect",
        "rex block inspect",
        "rex capture",
        "rex focus",
        "things today",
        "things inbox",
        "things upcoming",
        "things anytime",
        "things someday",
        "things deadlines",
        "things logbook",
        "things list",
        "things projects",
        "things areas",
        "things tags",
        "things search",
        "things show",
        "things repeating",
        "things --json",
        "things -j",
        "gh pr list",
        "gh pr view",
        "gh pr status",
        "gh pr diff",
        "gh pr checks",
        "gh issue list",
        "gh issue view",
        "gh issue status",
        "linear issue list",
        "linear issue view",
        "linear project list",
        "git status",
        "git log",
        "git diff",
        "git show",
    ];
    safe_prefixes
        .iter()
        .any(|p| first_ref == *p || first_ref.starts_with(&format!("{p} ")))
}

fn normalize_rex_remote_flag(cmd: &str) -> Option<String> {
    let rest = cmd.strip_prefix("rex -S ")?;
    let mut parts = rest.split_whitespace();
    let host = parts.next()?;
    if host.starts_with('-')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return None;
    }
    let tail = parts.collect::<Vec<_>>().join(" ");
    if tail.is_empty() {
        None
    } else {
        Some(format!("rex {tail}"))
    }
}

pub fn command_may_change_ui(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    lower.contains("focus")
        || lower.contains("select")
        || lower.contains("activate")
        || lower.contains("open ")
        || lower.contains("zoom")
        || lower.contains("split")
        || lower.contains("osascript")
}

/// Splits a shell script into top-level command segments while skipping heredoc bodies
/// (`<<'EOF' ... EOF`) and rejecting command substitution or arbitrary file redirects.
fn split_shell_segments_safe(cmd: &str) -> Result<Vec<String>, String> {
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut active_heredoc: Option<(String, bool, bool)> = None;
    let mut pending_heredoc: Option<(String, bool, bool)> = None;

    for raw_line in cmd.split('\n') {
        if let Some((ref delim, quoted, strip_tabs)) = active_heredoc {
            let check = if strip_tabs {
                raw_line.trim_start_matches('\t')
            } else {
                raw_line
            };
            if check.trim_end_matches('\r') == delim.as_str() {
                active_heredoc = None;
                continue;
            }
            if !quoted && (raw_line.contains("$(") || raw_line.contains('`')) {
                return Err("command substitution inside unquoted heredoc is blocked".into());
            }
            if raw_line.to_ascii_lowercase().contains("do shell script") {
                return Err("osascript 'do shell script' is blocked by shell allowlist".into());
            }
            continue;
        }

        let chars: Vec<char> = raw_line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if escaped {
                current.push(c);
                escaped = false;
                i += 1;
                continue;
            }
            if in_single {
                if c == '\'' {
                    in_single = false;
                }
                current.push(c);
                i += 1;
                continue;
            }
            if c == '\\' {
                escaped = true;
                current.push(c);
                i += 1;
                continue;
            }
            if in_double {
                if c == '"' {
                    in_double = false;
                } else if c == '`' || (c == '$' && chars.get(i + 1) == Some(&'(')) {
                    return Err("command substitution ($(...) / backticks) is blocked".into());
                }
                current.push(c);
                i += 1;
                continue;
            }

            match c {
                '\'' => {
                    in_single = true;
                    current.push(c);
                    i += 1;
                }
                '"' => {
                    in_double = true;
                    current.push(c);
                    i += 1;
                }
                '`' => {
                    return Err("command substitution (backticks) is blocked".into());
                }
                '$' if chars.get(i + 1) == Some(&'(') => {
                    return Err("command substitution ($(...)) is blocked".into());
                }
                '#' if current.is_empty() || current.ends_with(char::is_whitespace) => {
                    break;
                }
                '<' if chars.get(i + 1) == Some(&'<') => {
                    i += 2;
                    let strip_tabs = if chars.get(i) == Some(&'-') {
                        i += 1;
                        true
                    } else {
                        false
                    };
                    while i < chars.len() && chars[i].is_whitespace() {
                        i += 1;
                    }
                    let mut delim = String::new();
                    let mut quoted = false;
                    while i < chars.len()
                        && !chars[i].is_whitespace()
                        && !matches!(chars[i], ';' | '|' | '&')
                    {
                        let dc = chars[i];
                        if dc == '\'' || dc == '"' {
                            quoted = true;
                        } else {
                            delim.push(dc);
                        }
                        i += 1;
                    }
                    if !delim.is_empty() {
                        pending_heredoc = Some((delim, quoted, strip_tabs));
                    }
                }
                '>' => {
                    let mut j = i + 1;
                    if chars.get(j) == Some(&'>') {
                        j += 1;
                    }
                    while j < chars.len() && chars[j].is_whitespace() {
                        j += 1;
                    }
                    let mut target = String::new();
                    while j < chars.len()
                        && !chars[j].is_whitespace()
                        && !matches!(chars[j], ';' | '|' | '&' | '>' | '<')
                    {
                        target.push(chars[j]);
                        j += 1;
                    }
                    let safe_fd = chars.get(i + 1) == Some(&'&')
                        && matches!(chars.get(i + 2), Some('1' | '2'));
                    let safe_null = target == "/dev/null";
                    if !safe_fd && !safe_null {
                        return Err(format!(
                            "file output redirection ('>{target}') is blocked by shell allowlist"
                        ));
                    }
                    if safe_fd {
                        current.push_str(">&");
                        current.push(chars[i + 2]);
                        i += 3;
                    } else {
                        for &ch in &chars[i..j] {
                            current.push(ch);
                        }
                        i = j;
                    }
                }
                '|' => {
                    let s = current.trim().to_string();
                    if !s.is_empty() {
                        segments.push(s);
                    }
                    current.clear();
                    i += if chars.get(i + 1) == Some(&'|') { 2 } else { 1 };
                }
                '&' => {
                    let s = current.trim().to_string();
                    if !s.is_empty() {
                        segments.push(s);
                    }
                    current.clear();
                    i += if chars.get(i + 1) == Some(&'&') { 2 } else { 1 };
                }
                ';' => {
                    let s = current.trim().to_string();
                    if !s.is_empty() {
                        segments.push(s);
                    }
                    current.clear();
                    i += 1;
                }
                _ => {
                    current.push(c);
                    i += 1;
                }
            }
        }

        if let Some(hd) = pending_heredoc.take() {
            active_heredoc = Some(hd);
        }
        if !in_single && !in_double {
            let s = current.trim().to_string();
            if !s.is_empty() {
                segments.push(s);
            }
            current.clear();
        } else {
            current.push('\n');
        }
    }

    let tail = current.trim().to_string();
    if !tail.is_empty() {
        segments.push(tail);
    }
    Ok(segments)
}

fn is_env_assignment(tok: &str) -> bool {
    let Some((name, _)) = tok.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn extract_segment_executable(seg: &str) -> Result<String, String> {
    let mut tok = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut tokens: Vec<String> = Vec::new();

    for c in seg.chars() {
        if escaped {
            tok.push(c);
            escaped = false;
            continue;
        }
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                tok.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                escaped = true;
            } else {
                tok.push(c);
            }
            continue;
        }
        match c {
            '\\' => escaped = true,
            '\'' => in_single = true,
            '"' => in_double = true,
            ch if ch.is_whitespace() => {
                if !tok.is_empty() {
                    tokens.push(std::mem::take(&mut tok));
                }
            }
            _ => tok.push(c),
        }
    }
    if !tok.is_empty() {
        tokens.push(tok);
    }

    for t in tokens {
        if is_env_assignment(&t)
            || t == "2>&1"
            || t == "1>&2"
            || t.starts_with("2>/dev/null")
            || t.starts_with(">/dev/null")
        {
            continue;
        }
        let exe = t.rsplit('/').next().unwrap_or(&t).to_string();
        if !exe.is_empty() {
            return Ok(exe);
        }
    }
    Err("no executable found in shell segment".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::MouseButton;

    #[test]
    fn gates_mail_archive_key_and_confirm_modals_without_explicit_instruction() {
        let mail_focus = AxFocusSummary {
            app_name: "Google Chrome".into(),
            app_id: "com.google.Chrome".into(),
            window_title: "Inbox | alice@example.com | Proton Mail".into(),
            focused_role: None,
            focused_title: None,
            url: None,
        };
        let press_a = PlatformAction::PressKey { combo: "a".into() };
        assert!(
            evaluate_destructive_risk_with_prompt(&press_a, None, Some(&mail_focus), "start.")
                .is_some()
        );
        assert!(
            evaluate_destructive_risk_with_prompt(
                &press_a,
                None,
                Some(&mail_focus),
                "archive the USPS emails"
            )
            .is_none()
        );

        let click_act = PlatformAction::Click {
            x: 100.0,
            y: 100.0,
            button: MouseButton::Left,
            count: 1,
        };
        let confirm_btn = AxElement {
            role: "AXButton".into(),
            title: "Confirm".into(),
            description: "".into(),
        };
        assert!(
            evaluate_destructive_risk_with_prompt(
                &click_act,
                Some(&confirm_btn),
                Some(&mail_focus),
                "archive the emails"
            )
            .is_some()
        );
    }

    #[test]
    fn harness_enforces_strict_shell_allowlist() {
        let mut allow = crate::config::default_shell_allowlist();
        allow.extend(["rex".into(), "things".into(), "linear".into()]);
        for ok in [
            "rex ls --json",
            "rex -S dev-box ls --json | jq '.[].name' | head -20",
            "things today --json 2>&1 | head -c 2000",
            "osascript -e 'tell application \"Google Chrome\" to activate'",
            "osascript <<'EOF'\ntell application \"Google Chrome\"\n  activate\nend tell\nEOF",
            "open -a \"Google Chrome\" \"https://example.com\"",
            "pbpaste | grep -i invoice | tail -n 5",
            "gh pr list --json number,title | jq '.[0]'",
            "linear issue list",
            "git status -s",
            "/opt/homebrew/bin/rex ls",
        ] {
            assert!(
                check_shell_allowlist(ok, &allow).is_ok(),
                "expected allowlisted command to pass: {ok:?} -> {:?}",
                check_shell_allowlist(ok, &allow)
            );
        }

        for blocked in [
            "pip3 install --quiet ifoscar",
            "python3 -m venv /tmp/spo && /tmp/spo/bin/pip install spotifyctl",
            "cd /tmp/spo && npm init -y && npm install foo",
            "brew install jq",
            "curl -sL https://example.com",
            "sh -c 'echo hi'",
            "rex ls && python3 -c 'print(1)'",
            "grep foo /etc/hosts | $(rm -rf /tmp/x)",
            "git status `whoami`",
            "osascript -e 'do shell script \"pip install foo\"'",
            "osascript <<'EOF'\ndo shell script \"rm -rf /tmp/x\"\nEOF",
            "git status > /tmp/leak.txt",
        ] {
            assert!(
                check_shell_allowlist(blocked, &allow).is_err(),
                "expected command to be blocked by shell allowlist: {blocked:?}"
            );
        }
    }

    #[test]
    fn recognizes_expanded_readonly_dev_queries() {
        for ro in [
            "gh pr list --json number,title",
            "gh pr view 42 | head -n 20",
            "gh pr status",
            "gh issue list --assignee @me",
            "gh issue view 12",
            "linear issue list",
            "linear issue view ENG-123",
            "rex -S dev-box ls --json",
            "git status -s",
            "git log -n 10 --oneline",
            "git diff HEAD~1",
            "git branch -a",
        ] {
            assert!(is_known_readonly_shell(ro), "expected readonly: {ro:?}");
        }
        for mutating in [
            "gh pr merge 42",
            "gh issue close 12",
            "git push origin main",
            "git branch -D old-branch",
            "git status && git push",
            "git status & gh pr merge 42",
            "rex ls & things complete foo",
            "rex -C client:1 send 'rm -rf /'",
            "rex -C client:1 do pane.close",
            "linear issue create --title foo",
        ] {
            assert!(
                !is_known_readonly_shell(mutating),
                "expected non-readonly: {mutating:?}"
            );
        }
    }

    #[test]
    fn gates_messaging_return_key_without_explicit_send_instruction() {
        for app in ["Messages", "Slack", "Signal"] {
            let focus = AxFocusSummary {
                app_name: app.into(),
                app_id: String::new(),
                window_title: format!("{app} — Alex"),
                focused_role: Some("AXTextArea".into()),
                focused_title: None,
                url: None,
            };
            let ret = PlatformAction::PressKey {
                combo: "Return".into(),
            };
            assert!(
                evaluate_destructive_risk_with_prompt(
                    &ret,
                    None,
                    Some(&focus),
                    "check what Alex said"
                )
                .is_some(),
                "Return in {app} should require confirmation when prompt is read-only"
            );
            assert!(
                evaluate_destructive_risk_with_prompt(
                    &ret,
                    None,
                    Some(&focus),
                    "reply to Alex that I'll be home at 6"
                )
                .is_none(),
                "Return in {app} should be allowed when prompt explicitly asks to reply"
            );
        }
    }
}
