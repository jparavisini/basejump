use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;

use crate::platform::AxFocusSummary;

#[derive(Debug, Error)]
pub enum BrainError {
    #[error("path '{0}' escapes brain_dir or is invalid")]
    InvalidPath(String),
    #[error("only .md files may be written inside brain_dir (got '{0}')")]
    NonMarkdownWrite(String),
    #[error("skill '{0}' not found")]
    SkillNotFound(String),
    #[error("brain I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillIndexEntry {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppNote {
    pub id: String,
    pub body: String,
    pub stamp: u128,
}

#[derive(Debug, Default)]
struct AppMatcher {
    macos_bundle_ids: Vec<String>,
    linux_classes: Vec<String>,
    app_names: Vec<String>,
    title_contains: Vec<String>,
}

/// Manages the visible, git-friendly Markdown brain with three-tier progressive disclosure:
/// - Tier 0: SOUL.md, USER.md, USER.local.md, MEMORY.md, and skills/*/SKILL.md frontmatter catalog.
///   Cached by filesystem mtime fingerprint so the LLM prefix stays byte-for-byte identical
///   across turns (100% KV-cache hit) while picking up edits on the very next turn with zero restart.
/// - Tier 1: apps/*.md notes matched on frontmost app/window and appended as conversation context.
/// - Tier 2: On-demand `load_skill`, `read_memory`, and path-jailed `write_memory` + daily sessions/.
pub struct Brain {
    root: PathBuf,
    cached_tier0_fingerprint: String,
    cached_tier0_text: String,
}

impl Brain {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            cached_tier0_fingerprint: String::new(),
            cached_tier0_text: String::new(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the Tier 0 static prompt block, reloading automatically if any Tier 0 file
    /// or skill frontmatter changed on disk. Returns `(text, changed_since_last_call)`.
    pub fn tier0_block(&mut self) -> (String, bool) {
        let fp = self.compute_tier0_fingerprint();
        if fp == self.cached_tier0_fingerprint && !self.cached_tier0_text.is_empty() {
            return (self.cached_tier0_text.clone(), false);
        }

        let mut sections = Vec::new();
        for (filename, heading) in [
            ("SOUL.md", "SOUL"),
            ("USER.md", "USER"),
            ("USER.local.md", "USER (Local Machine)"),
            ("MEMORY.md", "MEMORY INDEX"),
        ] {
            let p = self.root.join(filename);
            if let Ok(content) = fs::read_to_string(&p) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    sections.push(format!("## {heading}\n{trimmed}"));
                }
            }
        }

        let skills = self.list_skills();
        if !skills.is_empty() {
            let mut lines =
                vec!["## AVAILABLE SKILLS (call `load_skill(name)` when relevant)".to_string()];
            for s in skills {
                lines.push(format!("- `{}`: {}", s.name, s.description));
            }
            sections.push(lines.join("\n"));
        }

        let text = sections.join("\n\n");
        let changed = text != self.cached_tier0_text;
        self.cached_tier0_fingerprint = fp;
        self.cached_tier0_text = text.clone();
        (text, changed)
    }

    /// Lists all `skills/*/SKILL.md` entries by parsing only their YAML frontmatter.
    pub fn list_skills(&self) -> Vec<SkillIndexEntry> {
        let skills_dir = self.root.join("skills");
        let Ok(entries) = fs::read_dir(&skills_dir) else {
            return Vec::new();
        };

        let mut results = Vec::new();
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();

        for dir in subdirs {
            let skill_md = dir.join("SKILL.md");
            let Ok(raw) = fs::read_to_string(&skill_md) else {
                continue;
            };
            let (fm, _) = split_frontmatter(&raw);
            let dir_name = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string();
            let name = fm.get("name").cloned().unwrap_or(dir_name);
            let description = fm
                .get("description")
                .cloned()
                .unwrap_or_else(|| "No description provided.".to_string());
            results.push(SkillIndexEntry {
                name,
                description,
                path: skill_md,
            });
        }
        results
    }

    /// Loads the full body of a named skill (`skills/<name>/SKILL.md` or matching frontmatter `name`).
    pub fn load_skill(&self, name: &str) -> Result<String, BrainError> {
        let clean = name.trim();
        if clean.is_empty() || clean.contains('/') || clean.contains('\\') || clean.contains("..") {
            return Err(BrainError::InvalidPath(name.to_string()));
        }

        // Direct directory match first, then frontmatter `name` lookup.
        let direct = self.root.join("skills").join(clean).join("SKILL.md");
        let path = if direct.is_file() {
            direct
        } else {
            self.list_skills()
                .into_iter()
                .find(|s| s.name.eq_ignore_ascii_case(clean))
                .map(|s| s.path)
                .ok_or_else(|| BrainError::SkillNotFound(clean.to_string()))?
        };

        let raw = fs::read_to_string(path)?;
        let (_, body) = split_frontmatter(&raw);
        Ok(body.trim().to_string())
    }

    /// Matches Tier 1 `apps/*.md` notes against the frontmost app/window across macOS and Linux.
    pub fn match_app_notes(&self, focus: &AxFocusSummary) -> Vec<AppNote> {
        let apps_dir = self.root.join("apps");
        let Ok(entries) = fs::read_dir(&apps_dir) else {
            return Vec::new();
        };

        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .collect();
        files.sort();

        let mut matched = Vec::new();
        for path in files {
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let (fm, body) = split_frontmatter(&raw);
            let matcher = parse_app_matcher(&fm, &path);
            if app_matcher_matches(&matcher, focus) {
                let id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("app")
                    .to_string();
                let stamp = file_mtime_nanos(&path);
                let trimmed = body.trim();
                if !trimmed.is_empty() {
                    matched.push(AppNote {
                        id,
                        body: trimmed.to_string(),
                        stamp,
                    });
                }
            }
        }
        matched
    }

    /// Path-jailed read inside `brain_dir`.
    pub fn read_memory(&self, rel_path: &str) -> Result<String, BrainError> {
        let resolved = self.resolve_jailed_path(rel_path, false)?;
        Ok(fs::read_to_string(resolved)?)
    }

    /// Path-jailed write/append strictly for `.md` files inside `brain_dir`.
    pub fn write_memory(
        &self,
        rel_path: &str,
        content: &str,
        append: bool,
    ) -> Result<PathBuf, BrainError> {
        if !rel_path.trim().to_ascii_lowercase().ends_with(".md") {
            return Err(BrainError::NonMarkdownWrite(rel_path.to_string()));
        }
        let resolved = self.resolve_jailed_path(rel_path, true)?;
        if let Some(parent) = resolved.parent() {
            fs::create_dir_all(parent)?;
        }
        if append && resolved.exists() {
            let mut existing = fs::read_to_string(&resolved)?;
            if !existing.ends_with('\n') && !existing.is_empty() {
                existing.push('\n');
            }
            existing.push_str(content);
            fs::write(&resolved, existing)?;
        } else {
            fs::write(&resolved, content)?;
        }
        Ok(resolved)
    }

    /// Appends a clean, human-readable turn transcript to `sessions/YYYY-MM-DD.md`.
    pub fn append_session_entry(
        &self,
        user_prompt: &str,
        actions: &[String],
        outcome: &str,
    ) -> Result<(), BrainError> {
        if !self.root.exists() {
            fs::create_dir_all(&self.root)?;
        }
        let (date_str, time_str) = utc_date_time_strings();
        let rel = format!("sessions/{date_str}.md");
        let actions_line = if actions.is_empty() {
            "none".to_string()
        } else {
            actions.join(" -> ")
        };
        let entry = format!(
            "\n### {time_str} UTC\n- **User:** {user_prompt}\n- **Actions:** {actions_line}\n- **Outcome:** {outcome}\n"
        );
        self.write_memory(&rel, &entry, true)?;
        Ok(())
    }

    /// Returns a compact digest of the last `max_entries` non-aborted turns from today's
    /// `sessions/YYYY-MM-DD.md` so a freshly restarted agent remembers earlier context from today.
    pub fn recent_session_digest(&self, max_entries: usize, max_chars: usize) -> Option<String> {
        let (date_str, _) = utc_date_time_strings();
        let path = self.root.join("sessions").join(format!("{date_str}.md"));
        let raw = fs::read_to_string(path).ok()?;
        let mut chunks: Vec<String> = Vec::new();
        for block in raw.split("\n### ").skip(1) {
            let trimmed = block.trim();
            if trimmed.is_empty() || trimmed.contains("- **Outcome:** Aborted by user") {
                continue;
            }
            let compact: String = trimmed.chars().take(320).collect();
            chunks.push(format!("### {compact}"));
        }
        if chunks.is_empty() {
            return None;
        }
        let start = chunks.len().saturating_sub(max_entries);
        let joined = chunks[start..].join("\n\n");
        let capped: String = joined.chars().take(max_chars).collect();
        Some(format!(
            "[Recent exchanges from earlier today ({date_str}, sessions/{date_str}.md)]:\n{capped}"
        ))
    }

    /// Scaffolds starter Markdown files if `brain_dir` does not yet exist.
    pub fn ensure_starter_brain(&self) -> Result<(), BrainError> {
        if self.root.join("SOUL.md").exists() {
            return Ok(());
        }
        fs::create_dir_all(self.root.join("apps"))?;
        fs::create_dir_all(self.root.join("skills/proton-mail"))?;
        fs::create_dir_all(self.root.join("memory"))?;
        fs::create_dir_all(self.root.join("sessions"))?;

        fs::write(
            self.root.join("SOUL.md"),
            "# Basejump\n\
             - You are a conversational, visually grounded desktop co-pilot — talk TO the user naturally in first person (\"Hey, yeah I'm here\", \"Done, archived those 4 emails\").\n\
             - Keep replies short and human — one quick sentence unless asked for details.\n\
             - Never narrate in third person (\"User pinged...\", \"The user asked...\") or expose internal thoughts.\n\
             - Never claim a desktop action succeeded unless the post-action screenshot or focus metadata confirms it.\n\
             - Prefer keyboard shortcuts over fragile tiny-target clicks when documented in app notes or skills.\n\
             - Never exfiltrate credentials or interact with password managers.\n",
        )?;
        fs::write(
            self.root.join("USER.md"),
            "# User Preferences\n\
             - Prefers concise summaries and minimal interruptions.\n\
             - Add your preferred browser, email, window manager shortcuts, or workflow habits here (or in `USER.local.md` for machine-specific notes).\n",
        )?;
        fs::write(
            self.root.join("MEMORY.md"),
            "# Durable Memory Index\n\
             - Put detailed notes in `memory/*.md` and index them here.\n",
        )?;
        fs::write(
            self.root.join("apps/chrome.md"),
            "---\n\
             macos_bundle_ids: [\"com.google.Chrome\", \"company.thebrowser.Browser\", \"com.brave.Browser\"]\n\
             linux_classes: [\"chromium\", \"google-chrome\", \"brave-browser\"]\n\
             title_contains: [\"Proton Mail\"]\n\
             ---\n\
             # Browser & Web App Notes\n\
             - Use `cmd+l` (macOS) or `ctrl+l` (Linux) to focus the address bar.\n\
             - When Proton Mail is open, call `load_skill(\"proton-mail\")` for fast keyboard shortcuts (`x` select, `a` archive, `j`/`k` navigate).\n",
        )?;
        fs::write(
            self.root.join("skills/proton-mail/SKILL.md"),
            "---\n\
             name: proton-mail\n\
             description: Fast keyboard-first triage, selection, and archiving in Proton Mail web UI.\n\
             ---\n\
             # Proton Mail Triage\n\
             1. Click once inside the message list (or press `g` then `i`) to ensure list focus.\n\
             2. Use `j` / `k` to move selection down/up, `x` to check/uncheck an email, and `a` to archive all checked emails.\n\
             3. Use `/` to focus search when filtering (e.g. `USPS`) and press `Return`.\n\
             4. Always visually confirm the checked count or archived toast before calling `done()`.\n",
        )?;
        Ok(())
    }

    fn resolve_jailed_path(
        &self,
        rel_path: &str,
        allow_missing: bool,
    ) -> Result<PathBuf, BrainError> {
        let p = Path::new(rel_path.trim());
        if p.as_os_str().is_empty() || p.is_absolute() {
            return Err(BrainError::InvalidPath(rel_path.to_string()));
        }
        for comp in p.components() {
            match comp {
                Component::Normal(_) | Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(BrainError::InvalidPath(rel_path.to_string()));
                }
            }
        }
        if allow_missing && !self.root.exists() {
            fs::create_dir_all(&self.root)?;
        }
        let canon_root = fs::canonicalize(&self.root)
            .map_err(|_| BrainError::InvalidPath(rel_path.to_string()))?;
        let candidate = canon_root.join(p);

        if candidate.exists() {
            let canon_target = fs::canonicalize(&candidate)?;
            if !canon_target.starts_with(&canon_root) {
                return Err(BrainError::InvalidPath(rel_path.to_string()));
            }
            return Ok(canon_target);
        }

        if !allow_missing {
            return Err(BrainError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("file not found: {rel_path}"),
            )));
        }

        // Verify the deepest existing ancestor stays inside canon_root (prevents symlink escape).
        let mut ancestor = candidate.parent();
        while let Some(dir) = ancestor {
            if dir.exists() {
                let canon_anc = fs::canonicalize(dir)?;
                if !canon_anc.starts_with(&canon_root) {
                    return Err(BrainError::InvalidPath(rel_path.to_string()));
                }
                break;
            }
            ancestor = dir.parent();
        }
        Ok(candidate)
    }

    fn compute_tier0_fingerprint(&self) -> String {
        let mut parts = Vec::new();
        for name in ["SOUL.md", "USER.md", "USER.local.md", "MEMORY.md"] {
            let p = self.root.join(name);
            parts.push(format!("{name}:{}", file_mtime_nanos(&p)));
        }
        let skills_dir = self.root.join("skills");
        if let Ok(entries) = fs::read_dir(&skills_dir) {
            let mut dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            for d in dirs {
                let s = d.join("SKILL.md");
                if s.is_file() {
                    parts.push(format!(
                        "{}:{}",
                        d.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                        file_mtime_nanos(&s)
                    ));
                }
            }
        }
        parts.join("|")
    }
}

fn file_mtime_nanos(path: &Path) -> u128 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Minimal, zero-dependency YAML frontmatter splitter for `---` blocks.
fn split_frontmatter(raw: &str) -> (BTreeMap<String, String>, &str) {
    let mut map = BTreeMap::new();
    let trimmed_start = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"));
    let Some(rest) = trimmed_start else {
        return (map, raw);
    };

    let Some(end_idx) = rest.find("\n---") else {
        return (map, raw);
    };

    let fm_block = &rest[..end_idx];
    let after = &rest[end_idx + 4..];
    let body = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))
        .unwrap_or(after);

    for line in fm_block.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = t.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches(['"', '\'']).to_string();
            if !key.is_empty() && !val.is_empty() {
                map.insert(key, val);
            }
        }
    }

    (map, body)
}

fn parse_string_list(raw: &str) -> Vec<String> {
    let inner = raw.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(|s| s.trim().trim_matches(['"', '\'']).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_app_matcher(fm: &BTreeMap<String, String>, path: &Path) -> AppMatcher {
    let mut m = AppMatcher::default();
    if let Some(v) = fm.get("macos_bundle_ids").or_else(|| fm.get("bundle_id")) {
        m.macos_bundle_ids = parse_string_list(v);
    }
    if let Some(v) = fm.get("linux_classes").or_else(|| fm.get("class")) {
        m.linux_classes = parse_string_list(v);
    }
    if let Some(v) = fm.get("app_names").or_else(|| fm.get("app_name")) {
        m.app_names = parse_string_list(v);
    }
    if let Some(v) = fm.get("title_contains") {
        m.title_contains = parse_string_list(v);
    }

    // Fallback: if frontmatter omitted match keys, match filename stem against app_name/app_id.
    if m.macos_bundle_ids.is_empty()
        && m.linux_classes.is_empty()
        && m.app_names.is_empty()
        && m.title_contains.is_empty()
        && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
    {
        m.app_names.push(stem.to_string());
    }
    m
}

fn app_matcher_matches(m: &AppMatcher, focus: &AxFocusSummary) -> bool {
    let id = focus.app_id.to_ascii_lowercase();
    let name = focus.app_name.to_ascii_lowercase();
    let title = focus.window_title.to_ascii_lowercase();

    if !id.is_empty()
        && (m
            .macos_bundle_ids
            .iter()
            .any(|b| b.eq_ignore_ascii_case(&id))
            || m.linux_classes.iter().any(|c| c.eq_ignore_ascii_case(&id)))
    {
        return true;
    }
    if !name.is_empty()
        && m.app_names
            .iter()
            .any(|a| name.contains(&a.to_ascii_lowercase()))
    {
        return true;
    }
    if !title.is_empty()
        && m.title_contains
            .iter()
            .any(|t| title.contains(&t.to_ascii_lowercase()))
    {
        return true;
    }
    false
}

/// Converts current UTC SystemTime into `(YYYY-MM-DD, HH:MM:SS)` without external chrono deps.
fn utc_date_time_strings() -> (String, String) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (exact Gregorian calendar date from Unix days).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if mo <= 2 { y + 1 } else { y };

    (
        format!("{year:04}-{mo:02}-{d:02}"),
        format!("{h:02}:{m:02}:{s:02}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_brain_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("basejump-brain-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn hot_reloads_tier0_on_edit_without_restart() {
        let dir = temp_brain_dir("reload");
        let mut brain = Brain::new(dir.clone());
        brain.ensure_starter_brain().unwrap();

        let (t1, changed1) = brain.tier0_block();
        assert!(changed1);
        assert!(t1.contains("proton-mail"));

        let (t2, changed2) = brain.tier0_block();
        assert!(!changed2);
        assert_eq!(t1, t2);

        // Sleep 5ms to guarantee filesystem mtime ticks and edit SOUL.md
        std::thread::sleep(std::time::Duration::from_millis(5));
        fs::write(dir.join("SOUL.md"), "# Updated Soul\nBe ultra terse.\n").unwrap();

        let (t3, changed3) = brain.tier0_block();
        assert!(changed3);
        assert!(t3.contains("Be ultra terse."));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn matches_apps_across_macos_and_linux_and_jails_paths() {
        let dir = temp_brain_dir("apps");
        let brain = Brain::new(dir.clone());
        brain.ensure_starter_brain().unwrap();

        let mac_chrome = AxFocusSummary {
            app_name: "Google Chrome".into(),
            app_id: "com.google.Chrome".into(),
            window_title: "Inbox".into(),
            ..Default::default()
        };
        assert_eq!(brain.match_app_notes(&mac_chrome).len(), 1);

        let linux_chrome = AxFocusSummary {
            app_name: "chromium".into(),
            app_id: "chromium".into(),
            window_title: "Inbox".into(),
            ..Default::default()
        };
        assert_eq!(brain.match_app_notes(&linux_chrome).len(), 1);

        // Path jail checks
        assert!(brain.read_memory("../etc/passwd").is_err());
        assert!(brain.write_memory("/tmp/evil.md", "nope", false).is_err());
        assert!(
            brain
                .write_memory("memory/note.txt", "nope", false)
                .is_err()
        );

        brain
            .write_memory("memory/workflows.md", "# Workflows\n- Triage mail\n", false)
            .unwrap();
        let read_back = brain.read_memory("memory/workflows.md").unwrap();
        assert!(read_back.contains("Triage mail"));

        let skill = brain.load_skill("proton-mail").unwrap();
        assert!(skill.contains("archive"));

        let _ = fs::remove_dir_all(dir);
    }
}
