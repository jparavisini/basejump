use std::ffi::CStr;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{BrowserConfig, ToolsConfig, WindowManagerConfig};
use crate::platform::{Platform, PlatformAction};
use crate::tools::chrome::{
    run_chrome_focus_with_markers, run_chrome_go_to_inbox_with_config,
    run_chrome_tabs_list_with_markers, run_chrome_web_search_with_markers,
};
use crate::tools::imessage::{format_imessage_recent_briefing, list_recent_imessage_chats};
use crate::tools::rex::{focus_rex_session, list_rex_sessions_with_warnings};
use crate::tools::spotify::{SpotifyQuickAction, run_spotify_quick_action};
use crate::tools::things::{ThingsView, format_things_briefing, list_things_view};

/// Config slice governing user-customizable deterministic reflexes (browser profiles/mail URLs,
/// optional tiling window manager chords, and optional tool integrations).
#[derive(Debug, Clone, Default)]
pub struct ReflexConfig {
    pub browser: BrowserConfig,
    pub window_manager: WindowManagerConfig,
    pub tools: ToolsConfig,
}

/// Output of the System-1 reflex router (both deterministic fast-paths and optional
/// `/v1/decisions` routing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemOneRoute {
    Ignore,
    FocusPersonalChrome,
    FocusWorkChrome,
    FocusApp(String),
    OpenProtonMail,
    OpenProtonCalendar,
    OpenGmail,
    OpenGoogleCalendar,
    GoToInbox,
    WebSearch(String),
    CloseTab,
    NewTab,
    SwitchSpace(u8),
    MoveToSpace(u8),
    ToggleFullscreen,
    PresenceCheck,
    CurrentDateTime,
    ChromeTabByName(String),
    ChromeTabCount,
    ThingsList(ThingsView),
    RexListSessions,
    RexFocusSession(String),
    SpotifyControl(SpotifyQuickAction),
    ImessageRecent,
    /// Pure CLI or conversational turn — skip attaching the 1280px screenshot on step 1.
    EscalatePlannerText,
    /// Full visual / multi-step desktop CUA turn.
    EscalatePlannerVision,
}

/// Single unified native app-name table shared across deterministic reflexes and Lightning routing.
const KNOWN_APPS: &[(&str, &str)] = &[
    ("rex", "Rex"),
    ("rex app", "Rex"),
    ("slack", "Slack"),
    ("signal", "Signal"),
    ("things", "Things3"),
    ("things 3", "Things3"),
    ("things3", "Things3"),
    ("ghostty", "Ghostty"),
    ("spotify", "Spotify"),
    ("finder", "Finder"),
    ("notes", "Notes"),
    ("messages", "Messages"),
    ("imessage", "Messages"),
    ("imessages", "Messages"),
    ("safari", "Safari"),
];

/// Zero-fork local wall-clock date/time label via POSIX `localtime_r` + `strftime`
/// (replaces spawning `/bin/date` on every turn and screenshot).
pub fn current_local_datetime_label() -> Option<String> {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ptr = unsafe { libc::localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return None;
    }
    let mut buf = [0u8; 128];
    let fmt = c"%A, %B %d, %Y %I:%M %p %Z";
    let written = unsafe {
        libc::strftime(
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            fmt.as_ptr(),
            &tm,
        )
    };
    if written == 0 {
        return None;
    }
    let s = unsafe { CStr::from_ptr(buf.as_ptr().cast::<libc::c_char>()) }
        .to_string_lossy()
        .trim()
        .to_string();
    if s.is_empty() { None } else { Some(s) }
}

pub fn normalize_short_phrase(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Coarse phonetic signature: collapses ASCII vowels (a/e/i/o/u/y) to 'a' and deduplicates
/// consecutive repeated consonants/vowels so STT vowel-shift variants like
/// "orion" / "orian" / "oryon" map to the same key.
pub(crate) fn phonetic_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    for ch in s.chars() {
        if !ch.is_ascii_alphabetic() {
            continue;
        }
        let mapped = match ch.to_ascii_lowercase() {
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' => 'a',
            c => c,
        };
        if prev != Some(mapped) {
            out.push(mapped);
            prev = Some(mapped);
        }
    }
    out
}

pub(crate) fn levenshtein_at_most_one(a: &str, b: &str) -> bool {
    let ac: Vec<char> = a.chars().collect();
    let bc: Vec<char> = b.chars().collect();
    let (al, bl) = (ac.len(), bc.len());
    if al.abs_diff(bl) > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < al && j < bl {
        if ac[i] == bc[j] {
            i += 1;
            j += 1;
        } else {
            edits += 1;
            if edits > 1 {
                return false;
            }
            if al > bl {
                i += 1;
            } else if bl > al {
                j += 1;
            } else {
                i += 1;
                j += 1;
            }
        }
    }
    if i < al || j < bl {
        edits += 1;
    }
    edits <= 1
}

pub(crate) fn token_matches_assistant_name(tok: &str, target: &str, target_phonetic: &str) -> bool {
    if tok == target {
        return true;
    }
    if target.len() >= 5 && levenshtein_at_most_one(tok, target) {
        return true;
    }
    if target.len() >= 6 && tok.len() >= 5 && phonetic_key(tok) == target_phonetic {
        return true;
    }
    false
}

/// Returns true if `norm` contains the assistant's name — exact token, edit distance <= 1,
/// phonetic vowel-shift variant, or an adjacent two-word STT split (e.g. "base jump" for "basejump").
pub fn mentions_assistant_name(norm: &str, name: &str) -> bool {
    let target = normalize_short_phrase(name);
    if target.len() < 3 {
        return false;
    }
    let target_phonetic = phonetic_key(&target);
    let toks: Vec<&str> = norm.split_whitespace().collect();
    for tok in &toks {
        if token_matches_assistant_name(tok, &target, &target_phonetic) {
            return true;
        }
    }
    if target.len() >= 6 && toks.len() >= 2 {
        for pair in toks.windows(2) {
            let joined = format!("{}{}", pair[0], pair[1]);
            if token_matches_assistant_name(&joined, &target, &target_phonetic) {
                return true;
            }
        }
    }
    false
}

pub fn is_bare_name_call(norm: &str, name: &str) -> bool {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    let target = normalize_short_phrase(name);
    let target_phonetic = phonetic_key(&target);
    let mut i = 0;
    let mut saw_name = false;
    while i < words.len() {
        let w = words[i];
        if matches!(w, "hey" | "hi" | "hello" | "yo" | "ok" | "okay") {
            i += 1;
            continue;
        }
        if token_matches_assistant_name(w, &target, &target_phonetic) {
            saw_name = true;
            i += 1;
            continue;
        }
        if target.len() >= 6 && i + 1 < words.len() {
            let joined = format!("{}{}", w, words[i + 1]);
            if token_matches_assistant_name(&joined, &target, &target_phonetic) {
                saw_name = true;
                i += 2;
                continue;
            }
        }
        return false;
    }
    saw_name
}

/// Strips optional leading greeting + assistant name + polite opener ("hey basejump can you ...")
/// from a normalized phrase so deterministic reflexes match uniformly with or without wake-word.
pub(crate) fn strip_leading_address(norm: &str, assistant_name: &str) -> String {
    let target = normalize_short_phrase(assistant_name);
    let target_phonetic = phonetic_key(&target);
    let words: Vec<&str> = norm.split_whitespace().collect();
    let mut i = 0;

    // 1. Optional leading greeting(s)
    while i < words.len() && matches!(words[i], "hey" | "hi" | "hello" | "yo" | "ok" | "okay") {
        i += 1;
    }

    // 2. Optional assistant name (1 token or 2-token phonetic split)
    if target.len() >= 3 && i < words.len() {
        if token_matches_assistant_name(words[i], &target, &target_phonetic) {
            i += 1;
        } else if target.len() >= 6 && i + 1 < words.len() {
            let joined = format!("{}{}", words[i], words[i + 1]);
            if token_matches_assistant_name(&joined, &target, &target_phonetic) {
                i += 2;
            }
        }
    }

    // 3. Optional polite lead-in ("please", "can you", "could you")
    while i < words.len() {
        if words[i] == "please" {
            i += 1;
        } else if i + 1 < words.len()
            && matches!(words[i], "can" | "could" | "would")
            && words[i + 1] == "you"
        {
            i += 2;
        } else {
            break;
        }
    }

    // Strip trailing "please"
    let mut end = words.len();
    if end > i && words[end - 1] == "please" {
        end -= 1;
    }
    words[i..end].join(" ")
}

/// Extracts a known native app name from a transcript (used by Lightning `focus_app` fallback).
pub fn extract_known_app_name(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if lower.contains(" tab") {
        return None;
    }
    let tokens: Vec<String> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    for &(needle, app) in KNOWN_APPS {
        if !needle.contains(' ') && tokens.iter().any(|t| t == needle) {
            return Some(app.to_string());
        }
    }
    None
}

/// Matches a clean, standalone request to open/focus a known native macOS desktop app
/// (e.g. "Open up Rex", "Go back to Rex", "Open Slack", "Switch to Things") — returns None
/// if the utterance asks for a browser tab ("go to the Spotify tab") or extra actions.
pub fn extract_standalone_app_focus(norm: &str) -> Option<String> {
    if norm.contains("tab") || norm.contains("session") {
        return None;
    }
    let mut rest = norm.trim();
    for greet in ["hey ", "hi ", "ok ", "okay ", "please "] {
        if let Some(r) = rest.strip_prefix(greet) {
            rest = r.trim();
        }
    }
    let verbs = [
        "go back to ",
        "switch back to ",
        "switch to ",
        "bring up ",
        "open up ",
        "load up ",
        "go to ",
        "open ",
        "focus ",
        "load ",
        "show ",
    ];
    let mut target = None;
    for v in verbs {
        if let Some(after) = rest.strip_prefix(v) {
            target = Some(after.trim());
            break;
        }
    }
    let mut target = target?;
    for art in ["the ", "my "] {
        if let Some(r) = target.strip_prefix(art) {
            target = r.trim();
        }
    }
    for &(needle, app) in KNOWN_APPS {
        if target == needle {
            return Some(app.to_string());
        }
    }
    None
}

fn split_first_word_span(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '-'));
    if trimmed.is_empty() {
        return None;
    }
    let end = trimmed
        .find(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | ';' | '!' | '?'))
        .unwrap_or(trimmed.len());
    Some((&trimmed[..end], &trimmed[end..]))
}

fn strip_leading_raw_address<'a>(raw: &'a str, assistant_name: &str) -> (&'a str, bool) {
    let target = normalize_short_phrase(assistant_name);
    let target_phonetic = phonetic_key(&target);
    let fallback = "basejump";
    let fallback_phonetic = phonetic_key(fallback);

    let mut rest = raw.trim();
    let mut stripped_name = false;

    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '-'));
        let Some((w1_raw, after_w1)) = split_first_word_span(rest) else {
            break;
        };
        let w1 = normalize_short_phrase(w1_raw);

        if matches!(
            w1.as_str(),
            "hey" | "hi" | "hello" | "yo" | "ok" | "okay" | "please"
        ) {
            rest = after_w1;
            continue;
        }

        if matches!(w1.as_str(), "can" | "could" | "would")
            && let Some((w2_raw, after_w2)) = split_first_word_span(after_w1)
            && normalize_short_phrase(w2_raw) == "you"
        {
            rest = after_w2;
            continue;
        }

        if target.len() >= 3 && token_matches_assistant_name(&w1, &target, &target_phonetic) {
            stripped_name = true;
            rest = after_w1;
            continue;
        }
        if target.len() >= 6
            && let Some((w2_raw, after_w2)) = split_first_word_span(after_w1)
        {
            let joined = format!("{w1}{}", normalize_short_phrase(w2_raw));
            if token_matches_assistant_name(&joined, &target, &target_phonetic) {
                stripped_name = true;
                rest = after_w2;
                continue;
            }
        }
        if token_matches_assistant_name(&w1, fallback, &fallback_phonetic) {
            stripped_name = true;
            rest = after_w1;
            continue;
        }

        break;
    }

    (
        rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ',' | ':' | '-'))
            .trim(),
        stripped_name,
    )
}

pub fn extract_web_search_query_for(
    text: &str,
    assistant_name: &str,
    heard_name: bool,
) -> Option<String> {
    let trimmed = text.trim().trim_end_matches(['.', '!', '?']).trim();
    let (rest, stripped_name) = strip_leading_raw_address(trimmed, assistant_name);
    let rest_lower = rest.to_ascii_lowercase();
    let allow_bare_google = heard_name || stripped_name;

    let explicit_prefixes = [
        "do a google search for ",
        "run a google search for ",
        "search google for ",
        "google search for ",
        "google search ",
        "search the web for ",
        "search online for ",
    ];
    let mut matched_prefix: Option<&str> = None;
    for p in explicit_prefixes {
        if rest_lower.starts_with(p) {
            matched_prefix = Some(p);
            break;
        }
    }
    if matched_prefix.is_none() && allow_bare_google && rest_lower.starts_with("google ") {
        matched_prefix = Some("google ");
    }

    let p = matched_prefix?;
    let mut q = rest[p.len()..].trim().to_string();
    for suffix in [" in this tab", " in chrome", " on google"] {
        if q.to_ascii_lowercase().ends_with(suffix) {
            let keep = q.len() - suffix.len();
            q.truncate(keep);
            q = q.trim().to_string();
        }
    }
    if q.len() >= 2 { Some(q) } else { None }
}

pub fn extract_web_search_query(text: &str) -> Option<String> {
    extract_web_search_query_for(text, "Basejump", false)
}

pub fn extract_space_digit(text: &str) -> Option<u8> {
    let lower = text.to_ascii_lowercase();
    for ch in lower.chars() {
        if ('1'..='9').contains(&ch) {
            return Some((ch as u8) - b'0');
        }
    }
    let words = [
        ("one", 1),
        ("two", 2),
        ("three", 3),
        ("four", 4),
        ("five", 5),
        ("six", 6),
        ("seven", 7),
        ("eight", 8),
        ("nine", 9),
    ];
    for tok in lower.split(|c: char| !c.is_alphanumeric()) {
        for (w, n) in words {
            if tok == w {
                return Some(n);
            }
        }
    }
    None
}

fn has_multi_step_conjunction(core: &str) -> bool {
    core.contains(" and then ")
        || core.contains(" then ")
        || (core.contains(" and ")
            && !core.contains("date and time")
            && !core.contains("day and time")
            && !core.contains("time and date"))
}

fn starts_with_clause_verb_or_question(clause: &str) -> bool {
    let Some(first) = clause.split_whitespace().next() else {
        return false;
    };
    matches!(
        first,
        "open"
            | "close"
            | "go"
            | "switch"
            | "focus"
            | "find"
            | "check"
            | "archive"
            | "delete"
            | "trash"
            | "send"
            | "add"
            | "create"
            | "cancel"
            | "complete"
            | "search"
            | "google"
            | "click"
            | "type"
            | "scroll"
            | "move"
            | "show"
            | "list"
            | "count"
            | "read"
            | "reply"
            | "draft"
            | "select"
            | "deselect"
            | "load"
            | "bring"
            | "jump"
            | "tell"
            | "ask"
            | "run"
            | "start"
            | "stop"
            | "toggle"
            | "edit"
            | "update"
            | "remove"
            | "how"
            | "what"
            | "whats"
            | "which"
            | "any"
            | "are"
            | "is"
            | "do"
            | "did"
            | "should"
    )
}

/// Returns true when the raw transcript contains two or more separate action/question clauses
/// separated by commas, semicolons, or sentence punctuation (e.g. "Open Chrome, find the Proton
/// tab" or "How many tabs do I have open? Any duplicates I should close?").
/// Leading address/greeting commas ("Hey Basejump, open Gmail") are ignored.
fn has_multi_clause_command(raw: &str, assistant_name: &str) -> bool {
    let mut clause_count = 0usize;
    for seg in raw.split([',', ';', '?', '.', '!']) {
        let seg_norm = normalize_short_phrase(seg);
        if seg_norm.is_empty() {
            continue;
        }
        let cleaned = strip_leading_address(&seg_norm, assistant_name);
        if cleaned.is_empty() {
            continue;
        }
        if starts_with_clause_verb_or_question(&cleaned) {
            clause_count += 1;
            if clause_count >= 2 {
                return true;
            }
        }
    }
    false
}

fn is_browser_app(active_app: Option<&str>) -> bool {
    let Some(app) = active_app else {
        return false;
    };
    let lower = app.trim().to_ascii_lowercase();
    lower.contains("chrome")
        || lower.contains("chromium")
        || lower == "safari"
        || lower == "arc"
        || lower.contains("firefox")
        || lower.contains("brave")
        || lower.contains("edge")
}

/// Normalizes English possessive `'s` split by `normalize_short_phrase` (e.g.
/// `"trader s market"` -> `"trader market"`, `"macy s"` -> `"macy"`)
/// so `"Trader's Market"` matches `"Traders Market"` in Chrome tabs.
fn normalize_tab_query_possessive(tab_name: &str) -> String {
    let toks: Vec<&str> = tab_name.split_whitespace().collect();
    let mut out: Vec<&str> = Vec::with_capacity(toks.len());
    for (idx, tok) in toks.iter().enumerate() {
        if idx > 0 && *tok == "s" && toks[idx - 1].len() >= 2 {
            continue;
        }
        out.push(*tok);
    }
    out.join(" ")
}

fn match_wm_reflex(core: &str, wm: &WindowManagerConfig) -> Option<SystemOneRoute> {
    if !wm.enabled {
        return None;
    }
    if matches!(
        core,
        "fullscreen"
            | "full screen"
            | "toggle fullscreen"
            | "toggle full screen"
            | "make this fullscreen"
            | "make this full screen"
            | "exit fullscreen"
            | "exit full screen"
    ) {
        return Some(SystemOneRoute::ToggleFullscreen);
    }

    let move_prefixes = [
        "move this window to space ",
        "move this to space ",
        "move window to space ",
        "move to space ",
        "send this to space ",
        "send to space ",
        "move this to workspace ",
        "move to workspace ",
    ];
    for p in move_prefixes {
        if let Some(rest) = core.strip_prefix(p)
            && rest.split_whitespace().count() == 1
            && let Some(n) = extract_space_digit(rest)
        {
            return Some(SystemOneRoute::MoveToSpace(n));
        }
    }

    let switch_prefixes = [
        "go to space ",
        "switch to space ",
        "jump to space ",
        "go to workspace ",
        "switch to workspace ",
        "space ",
        "workspace ",
    ];
    for p in switch_prefixes {
        if let Some(rest) = core.strip_prefix(p)
            && rest.split_whitespace().count() == 1
            && let Some(n) = extract_space_digit(rest)
        {
            return Some(SystemOneRoute::SwitchSpace(n));
        }
    }

    None
}

fn match_datetime_reflex(core: &str) -> Option<SystemOneRoute> {
    if matches!(
        core,
        "what day is it"
            | "what day is today"
            | "what is today"
            | "what s today"
            | "whats today"
            | "what date is it"
            | "what s the date"
            | "whats the date"
            | "what is the date"
            | "what s today s date"
            | "what s todays date"
            | "whats todays date"
            | "what is today s date"
            | "what is todays date"
            | "what time is it"
            | "what s the time"
            | "whats the time"
            | "what is the time"
            | "what s the date and time"
            | "what is the date and time"
            | "what day and time is it"
            | "what s the time and date"
    ) {
        return Some(SystemOneRoute::CurrentDateTime);
    }
    None
}

fn match_things_reflex(core: &str) -> Option<SystemOneRoute> {
    let today_exact = [
        "things today",
        "my things today",
        "show things today",
        "show my things today",
        "check things today",
        "check my things today",
        "what s on my things list today",
        "whats on my things list today",
        "what is on my things list today",
        "what s on my things list",
        "whats on my things list",
        "what is on my things list",
        "what s on my things today",
        "whats on my things today",
        "what is on my things today",
        "what s on my things",
        "whats on my things",
        "what is on my things",
        "what s on my today list",
        "whats on my today list",
        "what is on my today list",
        "what are my tasks today",
        "what are my things tasks today",
        "what do i have on things today",
        "what do i have in things today",
        "list my things today",
        "list my tasks today",
        "show my things list",
        "check my things list",
        "list my things",
    ];
    if today_exact.contains(&core) {
        return Some(SystemOneRoute::ThingsList(ThingsView::Today));
    }

    let inbox_exact = [
        "things inbox",
        "my things inbox",
        "show things inbox",
        "show my things inbox",
        "check things inbox",
        "check my things inbox",
        "what s in my things inbox",
        "whats in my things inbox",
        "what is in my things inbox",
        "how many tasks in inbox",
        "how many tasks in my inbox",
        "how many tasks are in my inbox",
        "how many tasks in things inbox",
        "how many items in my things inbox",
        "list my things inbox",
    ];
    if inbox_exact.contains(&core) {
        return Some(SystemOneRoute::ThingsList(ThingsView::Inbox));
    }
    None
}

fn match_rex_reflex(core: &str) -> Option<SystemOneRoute> {
    let list_exact = [
        "rex sessions",
        "list rex sessions",
        "list my rex sessions",
        "show rex sessions",
        "show my rex sessions",
        "how many rex sessions",
        "how many rex sessions do i have",
        "how many rex sessions do i have open",
        "how many rex sessions do i have running",
        "how many rex sessions are open",
        "how many rex sessions are running",
        "how many open rex sessions",
        "how many open rex sessions do i have",
        "what rex sessions are open",
        "what rex sessions do i have",
        "what rex sessions do i have open",
        "what rex sessions are running",
    ];
    if list_exact.contains(&core) {
        return Some(SystemOneRoute::RexListSessions);
    }

    // "focus rex session <X>" / "switch to rex session <X>" / "go to rex session <X>"
    for prefix in [
        "go to rex session ",
        "switch to rex session ",
        "focus rex session ",
        "open rex session ",
        "go to the rex session ",
        "switch to the rex session ",
    ] {
        if let Some(rest) = core.strip_prefix(prefix) {
            let name = rest.trim();
            if !name.is_empty() && name.split_whitespace().count() <= 4 {
                return Some(SystemOneRoute::RexFocusSession(name.to_string()));
            }
        }
    }

    // "go to the <X> rex session" / "switch to <X> in rex"
    for verb in ["go to ", "switch to ", "open ", "focus ", "jump to "] {
        if let Some(after) = core.strip_prefix(verb) {
            let mut body = after.trim();
            for art in ["the ", "my "] {
                if let Some(r) = body.strip_prefix(art) {
                    body = r.trim();
                }
            }
            for suffix in [" rex session", " session in rex", " in rex"] {
                if let Some(name) = body.strip_suffix(suffix) {
                    let name = name.trim();
                    if !name.is_empty() && name.split_whitespace().count() <= 4 {
                        return Some(SystemOneRoute::RexFocusSession(name.to_string()));
                    }
                }
            }
        }
    }

    None
}

fn match_known_chrome_target(target: &str, browser: &BrowserConfig) -> Option<SystemOneRoute> {
    match target {
        "proton mail" | "protonmail" | "proton mail inbox" | "personal mail" | "personal email"
        | "proton" | "email" | "mail" | "email inbox" => {
            return Some(SystemOneRoute::OpenProtonMail);
        }
        "proton calendar" | "personal calendar" => return Some(SystemOneRoute::OpenProtonCalendar),
        "gmail" | "gmail inbox" | "work mail" | "work email" | "work gmail" => {
            return Some(SystemOneRoute::OpenGmail);
        }
        "google calendar" | "work calendar" => return Some(SystemOneRoute::OpenGoogleCalendar),
        "work chrome" | "work browser" => return Some(SystemOneRoute::FocusWorkChrome),
        "chrome" | "google chrome" | "personal chrome" | "browser" => {
            return Some(SystemOneRoute::FocusPersonalChrome);
        }
        _ => {}
    }

    // Match user-configured work aliases (e.g. "<alias> email", "<alias> calendar", "<alias> chrome").
    for alias in &browser.work_aliases {
        let a = normalize_short_phrase(alias);
        if a.is_empty() {
            continue;
        }
        if let Some(suffix) = target.strip_prefix(&format!("{a} ")) {
            match suffix.trim() {
                "mail" | "email" | "gmail" | "inbox" => return Some(SystemOneRoute::OpenGmail),
                "calendar" => return Some(SystemOneRoute::OpenGoogleCalendar),
                "chrome" | "browser" => return Some(SystemOneRoute::FocusWorkChrome),
                _ => {}
            }
        }
    }
    None
}

fn match_chrome_and_mail_reflex(core: &str, browser: &BrowserConfig) -> Option<SystemOneRoute> {
    if matches!(
        core,
        "how many tabs"
            | "how many tabs are open"
            | "how many tabs do i have"
            | "how many tabs do i have open"
            | "how many tabs do i have open in chrome"
            | "how many tabs are open in chrome"
            | "how many tabs in chrome"
            | "how many open tabs"
            | "how many open tabs do i have"
            | "how many open tabs in chrome"
            | "how many open tabs do i have in chrome"
            | "how many chrome tabs"
            | "how many chrome tabs are open"
            | "how many chrome tabs do i have"
            | "how many chrome tabs do i have open"
            | "how many open chrome tabs"
            | "how many browser tabs"
            | "how many browser tabs are open"
            | "how many browser tabs do i have"
            | "how many browser tabs do i have open"
            | "count my tabs"
            | "count chrome tabs"
    ) {
        return Some(SystemOneRoute::ChromeTabCount);
    }

    if matches!(
        core,
        "close this tab" | "close that tab" | "close the tab" | "close tab"
    ) {
        return Some(SystemOneRoute::CloseTab);
    }
    if matches!(core, "new tab" | "open new tab" | "open a new tab") {
        return Some(SystemOneRoute::NewTab);
    }

    if matches!(
        core,
        "go back to the inbox"
            | "go back to inbox"
            | "back to inbox"
            | "back to the inbox"
            | "go to inbox"
            | "go to the inbox"
            | "show inbox"
            | "show the inbox"
    ) {
        return Some(SystemOneRoute::GoToInbox);
    }

    // Mail & Calendar fast routes
    let verbs = [
        "go back to ",
        "switch back to ",
        "switch to ",
        "bring up ",
        "open up ",
        "load up ",
        "go to ",
        "open ",
        "focus ",
        "load ",
        "show ",
    ];
    for v in verbs {
        if let Some(after) = core.strip_prefix(v) {
            let mut target = after.trim();
            for art in ["the ", "my "] {
                if let Some(r) = target.strip_prefix(art) {
                    target = r.trim();
                }
            }
            if let Some(route) = match_known_chrome_target(target, browser) {
                return Some(route);
            }

            // Named Chrome tab: check Gmail/Proton Mail/Calendar FIRST so "Open the Gmail tab"
            // or "Go to the Proton Mail tab" open even if closed!
            if let Some(raw_tab_name) = target.strip_suffix(" tab") {
                let mut tab_name = raw_tab_name.trim();
                for chrome_prefix in [
                    "google chrome ",
                    "work chrome ",
                    "personal chrome ",
                    "chrome ",
                ] {
                    if let Some(rest) = tab_name.strip_prefix(chrome_prefix) {
                        tab_name = rest.trim();
                    }
                }
                if let Some(known) = match_known_chrome_target(tab_name, browser)
                    && matches!(
                        known,
                        SystemOneRoute::OpenGmail
                            | SystemOneRoute::OpenProtonMail
                            | SystemOneRoute::OpenProtonCalendar
                            | SystemOneRoute::OpenGoogleCalendar
                    )
                {
                    return Some(known);
                }

                let normalized_tab = normalize_tab_query_possessive(tab_name);
                if !normalized_tab.is_empty()
                    && !matches!(
                        normalized_tab.as_str(),
                        "new"
                            | "a new"
                            | "this"
                            | "that"
                            | "the"
                            | "next"
                            | "previous"
                            | "last"
                            | "first"
                    )
                    && normalized_tab.split_whitespace().count() <= 4
                {
                    return Some(SystemOneRoute::ChromeTabByName(normalized_tab));
                }
            }
        }
    }

    None
}

fn match_spotify_reflex(core: &str) -> Option<SystemOneRoute> {
    if matches!(
        core,
        "pause spotify"
            | "pause music"
            | "pause the music"
            | "stop spotify"
            | "stop the music"
            | "mute spotify"
    ) {
        return Some(SystemOneRoute::SpotifyControl(SpotifyQuickAction::Pause));
    }
    if matches!(
        core,
        "play spotify"
            | "resume spotify"
            | "resume music"
            | "resume the music"
            | "unpause spotify"
            | "unpause music"
            | "unpause the music"
            | "play music"
            | "play the music"
    ) {
        return Some(SystemOneRoute::SpotifyControl(SpotifyQuickAction::Play));
    }
    if matches!(
        core,
        "next song"
            | "next track"
            | "skip song"
            | "skip track"
            | "skip this song"
            | "skip this track"
            | "next song on spotify"
            | "skip on spotify"
    ) {
        return Some(SystemOneRoute::SpotifyControl(SpotifyQuickAction::Next));
    }
    if matches!(
        core,
        "previous song"
            | "previous track"
            | "last song"
            | "go back a song"
            | "previous song on spotify"
    ) {
        return Some(SystemOneRoute::SpotifyControl(SpotifyQuickAction::Previous));
    }
    if matches!(
        core,
        "what song is playing"
            | "what track is playing"
            | "what s playing"
            | "whats playing"
            | "what is playing"
            | "what s playing on spotify"
            | "whats playing on spotify"
            | "what is playing on spotify"
            | "what song is this"
            | "spotify status"
    ) {
        return Some(SystemOneRoute::SpotifyControl(SpotifyQuickAction::Status));
    }
    None
}

fn match_imessage_reflex(core: &str) -> Option<SystemOneRoute> {
    if matches!(
        core,
        "any new texts"
            | "any new text messages"
            | "any new imessages"
            | "any new messages"
            | "do i have any new texts"
            | "do i have any new imessages"
            | "do i have any unread texts"
            | "do i have any unread imessages"
            | "check my texts"
            | "check texts"
            | "check my imessages"
            | "check imessages"
            | "check my messages"
            | "recent texts"
            | "recent imessages"
            | "show recent texts"
            | "show my recent texts"
            | "show recent imessages"
            | "list recent texts"
            | "list my recent texts"
    ) {
        return Some(SystemOneRoute::ImessageRecent);
    }
    None
}

/// Deterministic fast-path router (<15ms WM/DateTime, ~35ms Spotify/iMessage,
/// ~45ms Things, ~60ms Chrome, ~70ms Rex — zero LLM / zero Gate RTT).
pub fn match_deterministic_reflex(
    norm: &str,
    raw: &str,
    assistant_name: &str,
    heard_name: bool,
) -> Option<SystemOneRoute> {
    match_deterministic_reflex_with_config(
        norm,
        raw,
        assistant_name,
        heard_name,
        &ReflexConfig::default(),
    )
}

pub fn match_deterministic_reflex_with_config(
    norm: &str,
    raw: &str,
    assistant_name: &str,
    heard_name: bool,
    cfg: &ReflexConfig,
) -> Option<SystemOneRoute> {
    if heard_name && is_bare_name_call(norm, assistant_name) {
        return Some(SystemOneRoute::PresenceCheck);
    }

    let core = strip_leading_address(norm, assistant_name);
    if core.is_empty()
        || has_multi_step_conjunction(&core)
        || has_multi_clause_command(raw, assistant_name)
    {
        return None;
    }

    // Web search runs AFTER multi-step/multi-clause guards and preserves original casing from `raw`.
    if let Some(query) = extract_web_search_query_for(raw, assistant_name, heard_name) {
        return Some(SystemOneRoute::WebSearch(query));
    }

    if let Some(route) = match_wm_reflex(&core, &cfg.window_manager) {
        return Some(route);
    }
    if let Some(route) = match_datetime_reflex(&core) {
        return Some(route);
    }
    if let Some(route) = match_spotify_reflex(&core) {
        return Some(route);
    }
    if let Some(route) = match_imessage_reflex(&core) {
        return Some(route);
    }
    if let Some(route) = match_things_reflex(&core) {
        return Some(route);
    }
    if let Some(route) = match_rex_reflex(&core) {
        return Some(route);
    }
    if let Some(route) = match_chrome_and_mail_reflex(&core, &cfg.browser) {
        return Some(route);
    }
    if let Some(app) = extract_standalone_app_focus(&core) {
        return Some(SystemOneRoute::FocusApp(app));
    }

    None
}

pub fn presence_or_identity_reply(prompt: &str, assistant_name: &str) -> String {
    let norm = normalize_short_phrase(prompt);
    let asking_name = norm.contains("your name")
        || norm.contains("who are you")
        || norm.contains("what are you called")
        || norm.contains("what do i call you")
        || norm.contains("who is this");
    let clean_name = assistant_name.trim();
    if asking_name {
        if clean_name.is_empty() {
            return "I'm Basejump.".into();
        }
        return format!("I'm {clean_name}.");
    }
    if clean_name.is_empty() || clean_name.eq_ignore_ascii_case("basejump") {
        "Hey, yeah I'm here.".into()
    } else {
        format!("Hey, yeah — {clean_name} here.")
    }
}

pub fn is_clipped_presence_fragment(norm: &str) -> bool {
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.len() != 1 {
        return false;
    }
    !matches!(
        words[0],
        "hey" | "hi" | "hello" | "yo" | "greetings" | "ping" | "testing" | "test"
    )
}

/// Positive-match predicate for `PresenceCheck`: ONLY true greetings, presence checks, or
/// assistant-identity questions ("who are you", "what's your name") may execute the instant
/// presence reflex. Anything else (e.g. "Basejump, did you hear what I just said?") escalates.
fn is_pure_presence_or_identity_phrase(core: &str) -> bool {
    matches!(
        core,
        "" | "hey"
            | "hi"
            | "hello"
            | "yo"
            | "greetings"
            | "ping"
            | "test"
            | "testing"
            | "testing 1 2 3"
            | "testing one two three"
            | "are you there"
            | "are you still there"
            | "you there"
            | "you still there"
            | "are you listening"
            | "are you awake"
            | "are you on"
            | "are you alive"
            | "are you ready"
            | "are you working"
            | "can you hear me"
            | "what is your name"
            | "what s your name"
            | "whats your name"
            | "who are you"
            | "what are you called"
            | "what do i call you"
            | "who is this"
    )
}

/// Deterministic positive-match guardrails on System-1 fast reflexes so the gate can NEVER
/// hijack compound commands, compose requests ("Start a new message in Proton"), meta questions
/// ("Basejump, did you hear what I just said?"), task mutations, or multi-tab closes.
pub fn validate_fast_reflex(
    route: SystemOneRoute,
    norm: &str,
    raw: &str,
    assistant_name: &str,
    heard_name: bool,
    active_app: Option<&str>,
) -> SystemOneRoute {
    validate_fast_reflex_with_config(
        route,
        norm,
        raw,
        assistant_name,
        heard_name,
        active_app,
        &ReflexConfig::default(),
    )
}

pub fn validate_fast_reflex_with_config(
    route: SystemOneRoute,
    norm: &str,
    raw: &str,
    assistant_name: &str,
    heard_name: bool,
    active_app: Option<&str>,
    cfg: &ReflexConfig,
) -> SystemOneRoute {
    if matches!(
        route,
        SystemOneRoute::Ignore
            | SystemOneRoute::EscalatePlannerText
            | SystemOneRoute::EscalatePlannerVision
    ) {
        return route;
    }

    let core = strip_leading_address(norm, assistant_name);

    // (a) Never let ANY single-step fast reflex hijack compound or multi-clause commands.
    if has_multi_step_conjunction(&core) || has_multi_clause_command(raw, assistant_name) {
        return SystemOneRoute::EscalatePlannerVision;
    }

    let toks: Vec<&str> = core.split_whitespace().collect();
    let has_tok = |w: &str| toks.contains(&w);
    match route {
        SystemOneRoute::FocusApp(_) => {
            if let Some(app) = extract_standalone_app_focus(&core) {
                SystemOneRoute::FocusApp(app)
            } else {
                SystemOneRoute::EscalatePlannerVision
            }
        }
        SystemOneRoute::CloseTab => {
            let exact_single_tab = matches!(
                core.as_str(),
                "close this tab" | "close that tab" | "close the tab" | "close tab"
            );
            if exact_single_tab && is_browser_app(active_app) {
                SystemOneRoute::CloseTab
            } else {
                SystemOneRoute::EscalatePlannerVision
            }
        }
        SystemOneRoute::NewTab => {
            if matches!(
                core.as_str(),
                "new tab" | "open new tab" | "open a new tab" | "open a blank tab"
            ) {
                SystemOneRoute::NewTab
            } else {
                SystemOneRoute::EscalatePlannerVision
            }
        }
        SystemOneRoute::OpenProtonMail
        | SystemOneRoute::OpenProtonCalendar
        | SystemOneRoute::OpenGmail
        | SystemOneRoute::OpenGoogleCalendar
        | SystemOneRoute::GoToInbox
        | SystemOneRoute::ChromeTabCount => {
            // Positive-match invariant: ONLY allow pure navigation / tab-count phrases that
            // match our deterministic chrome/mail parser (never "Start a new message in Proton").
            match match_chrome_and_mail_reflex(&core, &cfg.browser) {
                Some(matched) => matched,
                None => SystemOneRoute::EscalatePlannerVision,
            }
        }
        SystemOneRoute::SwitchSpace(_)
        | SystemOneRoute::MoveToSpace(_)
        | SystemOneRoute::ToggleFullscreen => match match_wm_reflex(&core, &cfg.window_manager) {
            Some(matched) => matched,
            None => SystemOneRoute::EscalatePlannerVision,
        },
        SystemOneRoute::CurrentDateTime => {
            if match_datetime_reflex(&core).is_some() {
                SystemOneRoute::CurrentDateTime
            } else {
                SystemOneRoute::EscalatePlannerText
            }
        }
        SystemOneRoute::ThingsList(_) => match match_things_reflex(&core) {
            Some(matched) => matched,
            None => SystemOneRoute::EscalatePlannerText,
        },
        SystemOneRoute::RexListSessions | SystemOneRoute::RexFocusSession(_) => {
            match match_rex_reflex(&core) {
                Some(matched) => matched,
                None => SystemOneRoute::EscalatePlannerText,
            }
        }
        SystemOneRoute::SpotifyControl(_) => match match_spotify_reflex(&core) {
            Some(matched) => matched,
            None => SystemOneRoute::EscalatePlannerVision,
        },
        SystemOneRoute::ImessageRecent => {
            if match_imessage_reflex(&core).is_some() {
                SystemOneRoute::ImessageRecent
            } else {
                SystemOneRoute::EscalatePlannerText
            }
        }
        SystemOneRoute::FocusPersonalChrome | SystemOneRoute::FocusWorkChrome => {
            if let Some(app) = extract_standalone_app_focus(&core) {
                return SystemOneRoute::FocusApp(app);
            }
            let mentions_chrome = has_tok("chrome") || has_tok("browser");
            let mentions_tab_or_site = has_tok("tab")
                || has_tok("tabs")
                || has_tok("spotify")
                || has_tok("proton")
                || has_tok("gmail")
                || has_tok("calendar")
                || has_tok("github")
                || has_tok("advent");
            if !mentions_chrome || mentions_tab_or_site {
                return SystemOneRoute::EscalatePlannerVision;
            }
            route
        }
        SystemOneRoute::PresenceCheck => {
            if norm.contains("my name") || norm.contains("who am i") {
                return SystemOneRoute::EscalatePlannerText;
            }
            if !heard_name && is_clipped_presence_fragment(norm) {
                return SystemOneRoute::Ignore;
            }
            if is_bare_name_call(norm, assistant_name) || is_pure_presence_or_identity_phrase(&core)
            {
                SystemOneRoute::PresenceCheck
            } else {
                SystemOneRoute::EscalatePlannerText
            }
        }
        other => other,
    }
}

/// Executes deterministic System-1 reflexes in ~5–140 ms without touching the Vision planner.
/// Returns `Some((reply, action_summary))` when handled directly, or `None` to escalate.
pub async fn execute_fast_reflex(
    platform: &dyn Platform,
    route: &SystemOneRoute,
    prompt: &str,
    assistant_name: &str,
    cfg: &ReflexConfig,
) -> Option<(String, String)> {
    let prompt_lower = prompt.to_ascii_lowercase();
    let wants_inbox = prompt_lower.contains("inbox");
    let markers = &cfg.browser.work_url_markers;
    match route {
        SystemOneRoute::PresenceCheck => {
            let reply = presence_or_identity_reply(prompt, assistant_name);
            Some((reply, "fast:presence".into()))
        }
        SystemOneRoute::CurrentDateTime => {
            let label = current_local_datetime_label()?;
            Some((format!("It's {label}."), "fast:datetime".into()))
        }
        SystemOneRoute::CloseTab => {
            platform
                .execute(&PlatformAction::PressKey {
                    combo: "cmd+w".into(),
                })
                .ok()?;
            Some(("Closed tab.".into(), "fast:press_key(cmd+w)".into()))
        }
        SystemOneRoute::NewTab => {
            platform
                .execute(&PlatformAction::PressKey {
                    combo: "cmd+t".into(),
                })
                .ok()?;
            Some(("Opened a new tab.".into(), "fast:press_key(cmd+t)".into()))
        }
        SystemOneRoute::SwitchSpace(n) => {
            if !cfg.window_manager.enabled {
                return None;
            }
            let combo = format!("{}+{n}", cfg.window_manager.switch_space_modifier);
            platform
                .execute(&PlatformAction::PressKey {
                    combo: combo.clone(),
                })
                .ok()?;
            Some((format!("Space {n}."), format!("fast:press_key({combo})")))
        }
        SystemOneRoute::MoveToSpace(n) => {
            if !cfg.window_manager.enabled {
                return None;
            }
            let combo = format!("{}+{n}", cfg.window_manager.move_space_modifier);
            platform
                .execute(&PlatformAction::PressKey {
                    combo: combo.clone(),
                })
                .ok()?;
            Some((
                format!("Moved to space {n}."),
                format!("fast:press_key({combo})"),
            ))
        }
        SystemOneRoute::ToggleFullscreen => {
            if !cfg.window_manager.enabled {
                return None;
            }
            let combo = cfg.window_manager.fullscreen_chord.clone();
            platform
                .execute(&PlatformAction::PressKey {
                    combo: combo.clone(),
                })
                .ok()?;
            Some((
                "Toggled fullscreen.".into(),
                format!("fast:press_key({combo})"),
            ))
        }
        SystemOneRoute::FocusPersonalChrome => {
            run_chrome_focus_with_markers(Some(false), None, None, false, markers)
                .await
                .ok()?;
            Some((
                "Personal Chrome is up.".into(),
                "fast:chrome(personal)".into(),
            ))
        }
        SystemOneRoute::FocusWorkChrome => {
            run_chrome_focus_with_markers(Some(true), None, None, false, markers)
                .await
                .ok()?;
            Some(("Work Chrome is up.".into(), "fast:chrome(work)".into()))
        }
        SystemOneRoute::ChromeTabByName(name) => {
            let detail = run_chrome_focus_with_markers(None, Some(name), None, false, markers)
                .await
                .ok()?;
            let title = detail.strip_prefix("focused_tab:")?;
            let clean_title = if title.trim().is_empty() {
                name.as_str()
            } else {
                title.trim()
            };
            Some((
                format!("Switched to {clean_title}."),
                format!("fast:chrome_tab({name})"),
            ))
        }
        SystemOneRoute::ChromeTabCount => {
            let tabs = run_chrome_tabs_list_with_markers(None, markers)
                .await
                .ok()?;
            let total = tabs.len();
            let work = tabs
                .iter()
                .filter(|t| t.get("profile").and_then(|v| v.as_str()) == Some("work"))
                .count();
            let personal = total.saturating_sub(work);
            let reply = if work > 0 && personal > 0 {
                format!("You have {total} Chrome tabs open ({work} work, {personal} personal).")
            } else {
                format!(
                    "You have {total} Chrome {} open.",
                    if total == 1 { "tab" } else { "tabs" }
                )
            };
            Some((reply, format!("fast:chrome_tab_count({total})")))
        }
        SystemOneRoute::FocusApp(app) => {
            platform
                .execute(&PlatformAction::OpenApp { name: app.clone() })
                .ok()?;
            let display = if app == "Things3" {
                "Things"
            } else {
                app.as_str()
            };
            Some((format!("{display} is up."), format!("fast:open_app({app})")))
        }
        SystemOneRoute::OpenProtonMail => {
            let explicit_proton = prompt_lower.contains("proton");
            let (host, url, label) =
                if explicit_proton && !cfg.browser.personal_mail_url.contains("mail.proton.me") {
                    (
                        "mail.proton.me".to_string(),
                        "https://mail.proton.me/u/0/inbox".to_string(),
                        "Proton Mail",
                    )
                } else {
                    let h = cfg
                        .browser
                        .personal_mail_host()
                        .unwrap_or_else(|| "mail.google.com".to_string());
                    let lbl = if h.contains("proton") {
                        "Proton Mail"
                    } else if h.contains("google") {
                        "Gmail"
                    } else {
                        "Mail"
                    };
                    (h, cfg.browser.personal_mail_url.clone(), lbl)
                };
            run_chrome_focus_with_markers(
                Some(false),
                Some(&host),
                Some(&url),
                wants_inbox,
                markers,
            )
            .await
            .ok()?;
            Some((
                if wants_inbox {
                    format!("Back in {label} Inbox.")
                } else {
                    format!("{label} is up.")
                },
                "fast:chrome(personal-mail)".into(),
            ))
        }
        SystemOneRoute::OpenProtonCalendar => {
            let explicit_proton = prompt_lower.contains("proton");
            let (host, url, label) = if explicit_proton
                && !cfg
                    .browser
                    .personal_calendar_url
                    .contains("calendar.proton.me")
            {
                (
                    "calendar.proton.me".to_string(),
                    "https://calendar.proton.me".to_string(),
                    "Proton Calendar",
                )
            } else {
                let h = cfg
                    .browser
                    .personal_calendar_host()
                    .unwrap_or_else(|| "calendar.google.com".to_string());
                let lbl = if h.contains("proton") {
                    "Proton Calendar"
                } else {
                    "Calendar"
                };
                (h, cfg.browser.personal_calendar_url.clone(), lbl)
            };
            run_chrome_focus_with_markers(Some(false), Some(&host), Some(&url), false, markers)
                .await
                .ok()?;
            Some((
                format!("{label} is up."),
                "fast:chrome(personal-calendar)".into(),
            ))
        }
        SystemOneRoute::OpenGmail => {
            let host = cfg
                .browser
                .work_mail_host()
                .unwrap_or_else(|| "mail.google.com".to_string());
            let want_work = if markers.is_empty() { None } else { Some(true) };
            run_chrome_focus_with_markers(
                want_work,
                Some(&host),
                Some(&cfg.browser.work_mail_url),
                wants_inbox,
                markers,
            )
            .await
            .ok()?;
            Some((
                if wants_inbox {
                    "Back in Work Mail Inbox.".into()
                } else {
                    "Work Mail is up.".into()
                },
                "fast:chrome(work-mail)".into(),
            ))
        }
        SystemOneRoute::OpenGoogleCalendar => {
            let host = cfg
                .browser
                .work_calendar_host()
                .unwrap_or_else(|| "calendar.google.com".to_string());
            let want_work = if markers.is_empty() { None } else { Some(true) };
            run_chrome_focus_with_markers(
                want_work,
                Some(&host),
                Some(&cfg.browser.work_calendar_url),
                false,
                markers,
            )
            .await
            .ok()?;
            Some((
                "Calendar is up.".into(),
                "fast:chrome(work-calendar)".into(),
            ))
        }
        SystemOneRoute::GoToInbox => {
            let which = run_chrome_go_to_inbox_with_config(&cfg.browser)
                .await
                .ok()?;
            let label = match which.as_str() {
                "work_inbox" | "gmail_inbox" => "Back in Work Inbox.",
                "proton_inbox" => "Back in Proton Mail Inbox.",
                _ => "Back in Inbox.",
            };
            Some((label.into(), format!("fast:inbox({which})")))
        }
        SystemOneRoute::WebSearch(query) => {
            run_chrome_web_search_with_markers(query, markers)
                .await
                .ok()?;
            Some((
                format!("Searching Google for \"{query}\"."),
                format!("fast:web_search({query})"),
            ))
        }
        SystemOneRoute::ThingsList(view) => {
            let items = list_things_view(*view).await.ok()?;
            let reply = format_things_briefing(*view, &items);
            Some((
                reply,
                format!("fast:things({},{})", view.cli_subcommand(), items.len()),
            ))
        }
        SystemOneRoute::RexListSessions => {
            let res = list_rex_sessions_with_warnings(None, &cfg.tools.rex_remote_servers)
                .await
                .ok()?;
            let total = res.sessions.len();
            let local_n = res.sessions.iter().filter(|s| s.server == "local").count();
            let remote_n = total.saturating_sub(local_n);
            let noun = if total == 1 { "session" } else { "sessions" };
            let breakdown = if cfg.tools.rex_remote_servers.is_empty() && remote_n == 0 {
                String::new()
            } else if cfg.tools.rex_remote_servers.len() == 1 {
                format!(
                    " ({local_n} local, {remote_n} on {})",
                    cfg.tools.rex_remote_servers[0]
                )
            } else {
                format!(" ({local_n} local, {remote_n} remote)")
            };
            let mut reply = if res.warnings.is_empty() {
                format!("You have {total} Rex {noun}{breakdown}:\n\n")
            } else {
                format!(
                    "You have {total} reachable Rex {noun}{breakdown} (warning: {}):\n\n",
                    res.warnings.join("; ")
                )
            };
            for s in &res.sessions {
                reply.push_str(&format!("- **{}** — {}\n", s.label, s.server));
            }
            Some((
                reply.trim_end().to_string(),
                format!("fast:rex_list({total})"),
            ))
        }
        SystemOneRoute::RexFocusSession(query) => {
            let res = focus_rex_session(
                query,
                None,
                &cfg.tools.rex_remote_servers,
                None,
                None,
                Some(platform),
            )
            .await
            .ok()?;
            let label = res
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(query.as_str());
            let server = res
                .get("server")
                .and_then(|v| v.as_str())
                .unwrap_or("local");
            Some((
                format!("Switched Rex to {label}."),
                format!("fast:rex_focus({label}@{server})"),
            ))
        }
        SystemOneRoute::SpotifyControl(action) => {
            let reply = run_spotify_quick_action(*action).await.ok()?;
            Some((reply, format!("fast:spotify({action:?})")))
        }
        SystemOneRoute::ImessageRecent => {
            let chats = list_recent_imessage_chats(8).await.ok()?;
            let reply = format_imessage_recent_briefing(&chats);
            Some((reply, format!("fast:imessage_recent({})", chats.len())))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_fork_localtime_formats_cleanly() {
        let label = current_local_datetime_label().expect("localtime_r should succeed");
        assert!(
            label.contains(','),
            "expected weekday/date comma in {label:?}"
        );
        assert!(
            label.contains("AM") || label.contains("PM"),
            "expected 12h AM/PM in {label:?}"
        );
    }

    fn test_reflex_cfg() -> ReflexConfig {
        let mut cfg = ReflexConfig::default();
        cfg.window_manager.enabled = true;
        cfg.browser.work_aliases = vec!["work".into(), "acme".into(), "akme".into()];
        cfg
    }

    #[test]
    fn deterministic_pre_lightning_fast_paths_cover_top_workflows() {
        let cfg = test_reflex_cfg();
        let cases: &[(&str, SystemOneRoute)] = &[
            ("Go to space 2.", SystemOneRoute::SwitchSpace(2)),
            (
                "Hey Orion, switch to space three",
                SystemOneRoute::SwitchSpace(3),
            ),
            ("Move this to space 5", SystemOneRoute::MoveToSpace(5)),
            ("Toggle fullscreen", SystemOneRoute::ToggleFullscreen),
            ("What day is it?", SystemOneRoute::CurrentDateTime),
            (
                "Hey Orion, what time is it?",
                SystemOneRoute::CurrentDateTime,
            ),
            (
                "What's on my Things list today?",
                SystemOneRoute::ThingsList(ThingsView::Today),
            ),
            (
                "How many tasks in my inbox?",
                SystemOneRoute::ThingsList(ThingsView::Inbox),
            ),
            (
                "How many Rex sessions do I have?",
                SystemOneRoute::RexListSessions,
            ),
            (
                "Go to the homelab Rex session",
                SystemOneRoute::RexFocusSession("homelab".into()),
            ),
            (
                "Switch to Rex session Acme Ops",
                SystemOneRoute::RexFocusSession("acme ops".into()),
            ),
            (
                "How many Chrome tabs are open?",
                SystemOneRoute::ChromeTabCount,
            ),
            (
                "Go to the Spotify tab.",
                SystemOneRoute::ChromeTabByName("spotify".into()),
            ),
            ("Open Gmail", SystemOneRoute::OpenGmail),
            ("Open Acme email", SystemOneRoute::OpenGmail),
            ("Open Akme email", SystemOneRoute::OpenGmail),
            ("Open my email", SystemOneRoute::OpenProtonMail),
            ("Open Proton Mail", SystemOneRoute::OpenProtonMail),
            ("Open work calendar", SystemOneRoute::OpenGoogleCalendar),
            ("Open Acme calendar", SystemOneRoute::OpenGoogleCalendar),
            ("Open Acme Chrome", SystemOneRoute::FocusWorkChrome),
            ("Go back to the inbox", SystemOneRoute::GoToInbox),
            ("Open up Rex.", SystemOneRoute::FocusApp("Rex".into())),
            (
                "Hey Orion, google flight status SFO to NYC",
                SystemOneRoute::WebSearch("flight status SFO to NYC".into()),
            ),
        ];

        for (raw, expected) in cases {
            let norm = normalize_short_phrase(raw);
            let heard = mentions_assistant_name(&norm, "Orion");
            let got = match_deterministic_reflex_with_config(&norm, raw, "Orion", heard, &cfg);
            assert_eq!(
                got.as_ref(),
                Some(expected),
                "unexpected deterministic route for {raw:?}: got {got:?}"
            );
        }

        // Space reflexes stay disabled by default when [window_manager].enabled = false.
        let default_cfg = ReflexConfig::default();
        assert_eq!(
            match_deterministic_reflex_with_config(
                &normalize_short_phrase("Go to space 2."),
                "Go to space 2.",
                "Orion",
                false,
                &default_cfg,
            ),
            None
        );

        // Compound / multi-step requests MUST NOT trigger a single-step fast reflex.
        for compound in [
            "Open Gmail and archive the USPS emails",
            "Go to space 2 then open Slack",
            "Add an item to Things for Monday",
            "Google flight status SFO to NYC and then open Slack",
            "Open Chrome, find the Proton tab",
            "Open up my personal Chrome, find the Proton tab",
            "How many tabs do I have open? Any duplicates I should close?",
        ] {
            let norm = normalize_short_phrase(compound);
            assert_eq!(
                match_deterministic_reflex_with_config(&norm, compound, "Orion", false, &cfg),
                None,
                "compound request should escalate to Gate/Planner: {compound:?}"
            );
        }

        // Expanded real-world fast-path phrasings + mail-tab precedence + apostrophe-s.
        let expanded: &[(&str, SystemOneRoute)] = &[
            (
                "How many tabs do I have open in Chrome?",
                SystemOneRoute::ChromeTabCount,
            ),
            (
                "How many Rex sessions do I have open?",
                SystemOneRoute::RexListSessions,
            ),
            (
                "What's on my Things list?",
                SystemOneRoute::ThingsList(ThingsView::Today),
            ),
            ("Load up Rex", SystemOneRoute::FocusApp("Rex".into())),
            (
                "Load my personal Chrome",
                SystemOneRoute::FocusPersonalChrome,
            ),
            ("Open the Gmail tab", SystemOneRoute::OpenGmail),
            ("Open the Chrome Gmail tab.", SystemOneRoute::OpenGmail),
            ("Go to the Proton Mail tab", SystemOneRoute::OpenProtonMail),
            (
                "Open the Proton Calendar tab",
                SystemOneRoute::OpenProtonCalendar,
            ),
            (
                "Open the Google Calendar tab",
                SystemOneRoute::OpenGoogleCalendar,
            ),
            (
                "Go back to the Trader's Market tab.",
                SystemOneRoute::ChromeTabByName("trader market".into()),
            ),
            (
                "Hey Orion, can you google flight status SFO to NYC",
                SystemOneRoute::WebSearch("flight status SFO to NYC".into()),
            ),
        ];
        for (raw, expected) in expanded {
            let norm = normalize_short_phrase(raw);
            let heard = mentions_assistant_name(&norm, "Orion");
            let got = match_deterministic_reflex_with_config(&norm, raw, "Orion", heard, &cfg);
            assert_eq!(
                got.as_ref(),
                Some(expected),
                "unexpected expanded deterministic route for {raw:?}: got {got:?}"
            );
        }
    }

    #[test]
    fn reflex_guardrails_block_chrome_hijacks_and_protect_user_questions() {
        assert_eq!(
            extract_standalone_app_focus(&normalize_short_phrase("Open up Rex.")),
            Some("Rex".to_string())
        );
        assert_eq!(
            extract_standalone_app_focus(&normalize_short_phrase("Load up Rex.")),
            Some("Rex".to_string())
        );
        assert_eq!(
            extract_standalone_app_focus(&normalize_short_phrase("Go to the Spotify tab.")),
            None
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::FocusPersonalChrome,
                &normalize_short_phrase("Go to the Spotify tab."),
                "Go to the Spotify tab.",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::EscalatePlannerVision
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::FocusPersonalChrome,
                &normalize_short_phrase("Open up Rex."),
                "Open up Rex.",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::FocusApp("Rex".to_string())
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::FocusPersonalChrome,
                &normalize_short_phrase("Open Chrome."),
                "Open Chrome.",
                "Orion",
                false,
                Some("Rex"),
            ),
            SystemOneRoute::FocusPersonalChrome
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::PresenceCheck,
                &normalize_short_phrase("Hey, what's my name?"),
                "Hey, what's my name?",
                "Orion",
                false,
                Some("Rex"),
            ),
            SystemOneRoute::EscalatePlannerText
        );

        // 1. Things mutations must not be hijacked as FocusApp("Things3")
        for things_cmd in [
            "Add an item to my things for Monday to record the demo videos for Acme.",
            "Cancel the weekly review in things.",
        ] {
            let norm = normalize_short_phrase(things_cmd);
            assert_eq!(
                validate_fast_reflex(
                    SystemOneRoute::FocusApp("Things3".into()),
                    &norm,
                    things_cmd,
                    "Orion",
                    false,
                    Some("Things3"),
                ),
                SystemOneRoute::EscalatePlannerVision,
                "FocusApp must NOT hijack {things_cmd:?}"
            );
        }

        // 2. Multi-tab close hijacked as CloseTab + non-browser CloseTab blocked
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::CloseTab,
                &normalize_short_phrase("Close the three GitHub tabs."),
                "Close the three GitHub tabs.",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::EscalatePlannerVision
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::CloseTab,
                &normalize_short_phrase("Close this tab"),
                "Close this tab",
                "Orion",
                false,
                Some("Rex"),
            ),
            SystemOneRoute::EscalatePlannerVision,
            "CloseTab must require browser frontmost"
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::CloseTab,
                &normalize_short_phrase("Close this tab"),
                "Close this tab",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::CloseTab
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::CloseTab,
                &normalize_short_phrase("Close the tab"),
                "Close the tab",
                "Orion",
                false,
                Some("Safari"),
            ),
            SystemOneRoute::CloseTab
        );

        // 3. Compound commands rejected for ALL non-escalation fast reflexes
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::OpenGmail,
                &normalize_short_phrase("Open Gmail and archive the USPS emails"),
                "Open Gmail and archive the USPS emails",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::EscalatePlannerVision
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::OpenProtonMail,
                &normalize_short_phrase("Open up my personal Chrome, find the Proton tab"),
                "Open up my personal Chrome, find the Proton tab",
                "Orion",
                false,
                Some("Rex"),
            ),
            SystemOneRoute::EscalatePlannerVision
        );

        // 4. Positive-match invariant blocks compose / URL / meta-question hijacks
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::OpenProtonMail,
                &normalize_short_phrase("Start a new message in Proton."),
                "Start a new message in Proton.",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::EscalatePlannerVision
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::NewTab,
                &normalize_short_phrase("Open a new tab to example.com"),
                "Open a new tab to example.com",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::EscalatePlannerVision
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::PresenceCheck,
                &normalize_short_phrase("Orion, did you hear what I just said?"),
                "Orion, did you hear what I just said?",
                "Orion",
                true,
                Some("Google Chrome"),
            ),
            SystemOneRoute::EscalatePlannerText
        );
        // Pure presence & navigation phrases STILL fast-path cleanly.
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::PresenceCheck,
                &normalize_short_phrase("Orion, are you listening?"),
                "Orion, are you listening?",
                "Orion",
                true,
                Some("Google Chrome"),
            ),
            SystemOneRoute::PresenceCheck
        );
        assert_eq!(
            validate_fast_reflex(
                SystemOneRoute::OpenProtonMail,
                &normalize_short_phrase("Go back to Proton Mail"),
                "Go back to Proton Mail",
                "Orion",
                false,
                Some("Google Chrome"),
            ),
            SystemOneRoute::OpenProtonMail
        );
    }

    #[test]
    fn soft_wake_word_matches_custom_name_and_close_stt_variants() {
        for heard in [
            "Basejump",
            "Hey Basejump, open Chrome",
            "Basejamp check my tasks",
            "Basejomp, are you there?",
            "Hey base jump, what day is it?",
            "Base jump, open mail",
        ] {
            let norm = normalize_short_phrase(heard);
            assert!(
                mentions_assistant_name(&norm, "Basejump"),
                "expected soft wake-word hit for {heard:?}"
            );
        }
        assert!(is_bare_name_call(
            &normalize_short_phrase("Hey Basejump"),
            "Basejump"
        ));
        assert!(is_bare_name_call(
            &normalize_short_phrase("Hey base jump"),
            "Basejump"
        ));
        assert!(!is_bare_name_call(
            &normalize_short_phrase("Hey Basejump open Chrome"),
            "Basejump"
        ));
        assert!(!is_bare_name_call(
            &normalize_short_phrase("Hey"),
            "Basejump"
        ));
        for unrelated in [
            "Buddy, drop it",
            "Check the status",
            "Buy erasers",
            "There were arrests",
            "What day is it?",
        ] {
            assert!(
                !mentions_assistant_name(&normalize_short_phrase(unrelated), "Basejump"),
                "should not false-match Basejump on {unrelated:?}"
            );
        }
    }

    #[test]
    fn identity_reply_and_clipped_presence_fragment() {
        assert_eq!(
            presence_or_identity_reply("What's your name?", "Orion"),
            "I'm Orion."
        );
        assert_eq!(
            presence_or_identity_reply("Who are you?", "Orion"),
            "I'm Orion."
        );
        assert_eq!(
            presence_or_identity_reply("Hey, are you there?", "Orion"),
            "Hey, yeah — Orion here."
        );
        assert!(is_clipped_presence_fragment(&normalize_short_phrase(
            "name."
        )));
        assert!(is_clipped_presence_fragment(&normalize_short_phrase(
            "box."
        )));
        assert!(!is_clipped_presence_fragment(&normalize_short_phrase(
            "Hey."
        )));
        assert!(!is_clipped_presence_fragment(&normalize_short_phrase(
            "What's your name?"
        )));
    }

    #[test]
    fn web_search_extractor_handles_prefixes_and_suffixes() {
        assert_eq!(
            extract_web_search_query("Do a Google search for weather forecast in this tab."),
            Some("weather forecast".to_string())
        );
        assert_eq!(
            extract_web_search_query("Hey Basejump, google flight status SFO to NYC"),
            Some("flight status SFO to NYC".to_string())
        );
        assert_eq!(
            extract_web_search_query_for(
                "Hey Jarvis, can you please google Seattle weather?",
                "Jarvis",
                true
            ),
            Some("Seattle weather".to_string())
        );
        // Bare "google " MUST NOT fire when !heard_name (prevents ambient speech false triggers).
        for ambient in [
            "Google Voice sent me an email",
            "Google Maps says 20 minutes",
            "Google is down right now",
        ] {
            assert_eq!(
                extract_web_search_query_for(ambient, "Basejump", false),
                None,
                "ambient bare google phrase must not trigger WebSearch: {ambient:?}"
            );
        }
        assert_eq!(extract_web_search_query("Go to the Spotify tab."), None);
    }

    #[test]
    fn spotify_imessage_and_messaging_app_reflexes_route_cleanly() {
        let cases: &[(&str, SystemOneRoute)] = &[
            (
                "Hey Orion, pause Spotify",
                SystemOneRoute::SpotifyControl(SpotifyQuickAction::Pause),
            ),
            (
                "Pause the music",
                SystemOneRoute::SpotifyControl(SpotifyQuickAction::Pause),
            ),
            (
                "Resume Spotify",
                SystemOneRoute::SpotifyControl(SpotifyQuickAction::Play),
            ),
            (
                "Next song",
                SystemOneRoute::SpotifyControl(SpotifyQuickAction::Next),
            ),
            (
                "Skip this track",
                SystemOneRoute::SpotifyControl(SpotifyQuickAction::Next),
            ),
            (
                "Previous song",
                SystemOneRoute::SpotifyControl(SpotifyQuickAction::Previous),
            ),
            (
                "What song is playing?",
                SystemOneRoute::SpotifyControl(SpotifyQuickAction::Status),
            ),
            ("Any new texts?", SystemOneRoute::ImessageRecent),
            ("Check my iMessages", SystemOneRoute::ImessageRecent),
            ("Open Spotify", SystemOneRoute::FocusApp("Spotify".into())),
            ("Open Signal", SystemOneRoute::FocusApp("Signal".into())),
            ("Open Slack", SystemOneRoute::FocusApp("Slack".into())),
            ("Open iMessage", SystemOneRoute::FocusApp("Messages".into())),
            (
                "Go to the Spotify tab",
                SystemOneRoute::ChromeTabByName("spotify".into()),
            ),
        ];
        for (raw, expected) in cases {
            let norm = normalize_short_phrase(raw);
            let heard = mentions_assistant_name(&norm, "Orion");
            let got = match_deterministic_reflex(&norm, raw, "Orion", heard);
            assert_eq!(
                got.as_ref(),
                Some(expected),
                "unexpected route for {raw:?}: got {got:?}"
            );
        }

        // Compound / specific-person requests must NOT trigger single-step reflexes.
        for escalate in [
            "Pause Spotify and open Slack",
            "Check my texts from Alex",
            "Text Alex I'm on my way",
            "Play Miles Davis on Spotify",
        ] {
            let norm = normalize_short_phrase(escalate);
            assert_eq!(
                match_deterministic_reflex(&norm, escalate, "Orion", false),
                None,
                "expected escalation for {escalate:?}"
            );
        }
    }
}
