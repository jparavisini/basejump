use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tools::expanded_cli_path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThingsView {
    Today,
    Inbox,
    Upcoming,
    Anytime,
    Someday,
    Deadlines,
    Projects,
    Areas,
}

impl ThingsView {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "today" => Some(Self::Today),
            "inbox" => Some(Self::Inbox),
            "upcoming" => Some(Self::Upcoming),
            "anytime" => Some(Self::Anytime),
            "someday" => Some(Self::Someday),
            "deadlines" => Some(Self::Deadlines),
            "projects" => Some(Self::Projects),
            "areas" => Some(Self::Areas),
            _ => None,
        }
    }

    pub fn cli_subcommand(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Inbox => "inbox",
            Self::Upcoming => "upcoming",
            Self::Anytime => "anytime",
            Self::Someday => "someday",
            Self::Deadlines => "deadlines",
            Self::Projects => "projects",
            Self::Areas => "areas",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Today => "Today",
            Self::Inbox => "Inbox",
            Self::Upcoming => "Upcoming",
            Self::Anytime => "Anytime",
            Self::Someday => "Someday",
            Self::Deadlines => "Deadlines",
            Self::Projects => "Projects",
            Self::Areas => "Areas",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThingsItem {
    pub uuid: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes_preview: Option<String>,
}

pub fn things_control_tool_def(readonly_only: bool) -> Value {
    let actions = if readonly_only {
        json!(["list", "search"])
    } else {
        json!([
            "list", "search", "add", "complete", "cancel", "edit", "open"
        ])
    };
    let desc = if readonly_only {
        "Read Things 3 lists (today, inbox, upcoming, anytime, someday, deadlines, projects, areas) or search tasks in ONE call (~45ms). Returns clean compact JSON."
    } else {
        "Deep 1-call Things 3 task manager (list, search, add, complete, cancel, edit, open). Returns compact verified JSON directly — prefer this over load_skill('things') + run_shell."
    };

    json!({
        "type": "function",
        "function": {
            "name": "things_control",
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "'list': read a view; 'search': search tasks by text; 'add': create a task; 'complete'/'cancel': finish or cancel a task; 'edit': modify an existing task; 'open': reveal a task or list in Things3"
                    },
                    "view": {
                        "type": "string",
                        "enum": ["today", "inbox", "upcoming", "anytime", "someday", "deadlines", "projects", "areas"],
                        "description": "View name for action='list' (default 'today') or action='open'"
                    },
                    "query": {
                        "type": "string",
                        "description": "Search text for action='search'"
                    },
                    "task": {
                        "type": "string",
                        "description": "Task UUID or title for complete, cancel, edit, or open"
                    },
                    "title": {
                        "type": "string",
                        "description": "Task title for action='add' (required) or new title for action='edit'"
                    },
                    "when": {
                        "type": "string",
                        "description": "Schedule: today|tomorrow|evening|anytime|someday or YYYY-MM-DD"
                    },
                    "deadline": {
                        "type": "string",
                        "description": "Deadline date YYYY-MM-DD"
                    },
                    "notes": {
                        "type": "string",
                        "description": "Notes body for add/edit"
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of tag names"
                    },
                    "project": {
                        "type": "string",
                        "description": "Project name or UUID (maps to --project on add, --list on edit)"
                    },
                    "heading": {
                        "type": "string",
                        "description": "Optional heading inside project"
                    },
                    "checklist": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional checklist items"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "description": "Max items returned by list/search (default 50)"
                    }
                },
                "required": ["action"]
            }
        }
    })
}

async fn run_things_cli(args: &[String]) -> Result<String, String> {
    let mut cmd = tokio::process::Command::new("things");
    cmd.env("PATH", expanded_cli_path());
    cmd.kill_on_drop(true);
    cmd.args(args);

    let out = tokio::time::timeout(Duration::from_secs(8), cmd.output())
        .await
        .map_err(|_| format!("things {:?} timed out after 8s", args))?
        .map_err(|e| format!("failed to run things CLI: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(format!(
            "things exited {}: {detail}",
            out.status.code().unwrap_or(-1)
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parses verified `things <view> --json` output: bare JSON array
/// `[{"uuid", "title", "notes?", "status", "start", "startDate?", "deadline?", "projectTitle?", "areaTitle?", "tags?"}]`
pub fn parse_things_items(raw: &str) -> Result<Vec<ThingsItem>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(Vec::new());
    }
    let val: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid things JSON: {e}"))?;
    let arr = match val {
        Value::Array(a) => a,
        Value::Object(ref map) => {
            if let Some(a) = map.get("items").and_then(|v| v.as_array()) {
                a.clone()
            } else {
                vec![val]
            }
        }
        _ => return Err("unexpected things JSON payload".into()),
    };

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let uuid = item
            .get("uuid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if title.is_empty() && uuid.is_empty() {
            continue;
        }
        let project = item
            .get("projectTitle")
            .or_else(|| item.get("project"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let area = item
            .get("areaTitle")
            .or_else(|| item.get("area"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let when = item
            .get("startDate")
            .or_else(|| item.get("start"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let deadline = item
            .get("deadline")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let tags = item
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|t| {
                        t.as_str()
                            .or_else(|| t.get("title").and_then(|x| x.as_str()))
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let notes_preview = item
            .get("notes")
            .and_then(|v| v.as_str())
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.chars().count() > 120 {
                    let head: String = s.chars().take(117).collect();
                    format!("{head}...")
                } else {
                    s
                }
            });

        out.push(ThingsItem {
            uuid,
            title,
            project,
            area,
            when,
            deadline,
            tags,
            notes_preview,
        });
    }
    Ok(out)
}

/// Formats a Things 3 view cleanly as `- **Title** — Project` per `SOUL.md`.
pub fn format_things_briefing(view: ThingsView, items: &[ThingsItem]) -> String {
    let label = view.display_label();
    if items.is_empty() {
        return format!("Your Things {label} list is clear.");
    }
    let noun = if items.len() == 1 { "task" } else { "tasks" };
    let mut out = format!("You have {} {noun} on {label}:\n\n", items.len());
    for item in items.iter().take(25) {
        let context = item.project.as_deref().or(item.area.as_deref());
        match (context, item.deadline.as_deref()) {
            (Some(ctx), Some(dl)) => {
                out.push_str(&format!("- **{}** — {ctx} (due {dl})\n", item.title));
            }
            (Some(ctx), None) => {
                out.push_str(&format!("- **{}** — {ctx}\n", item.title));
            }
            (None, Some(dl)) => {
                out.push_str(&format!("- **{}** — due {dl}\n", item.title));
            }
            (None, None) => {
                out.push_str(&format!("- **{}**\n", item.title));
            }
        }
    }
    if items.len() > 25 {
        out.push_str(&format!("- ...and {} more\n", items.len() - 25));
    }
    out.trim_end().to_string()
}

pub async fn list_things_view(view: ThingsView) -> Result<Vec<ThingsItem>, String> {
    let raw = run_things_cli(&[view.cli_subcommand().to_string(), "--json".to_string()]).await?;
    parse_things_items(&raw)
}

fn string_list_arg(args: &Value, key: &str, sep: &str) -> Option<String> {
    match args.get(key) {
        Some(Value::Array(arr)) => {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(sep))
            }
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        _ => None,
    }
}

fn build_things_cli_args(action: &str, args: &Value) -> Result<Vec<String>, String> {
    match action {
        "search" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if query.is_empty() {
                return Err("things_control(search) requires non-empty 'query'".into());
            }
            Ok(vec![
                "search".to_string(),
                "--json".to_string(),
                "--".to_string(),
                query.to_string(),
            ])
        }
        "add" => {
            let title = args
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if title.is_empty() {
                return Err("things_control(add) requires non-empty 'title'".into());
            }
            let mut cli_args = vec!["add".to_string(), "--json".to_string()];
            if let Some(when) = args
                .get("when")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--when={when}"));
            }
            if let Some(dl) = args
                .get("deadline")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--deadline={dl}"));
            }
            if let Some(notes) = args
                .get("notes")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--notes={notes}"));
            }
            if let Some(project) = args
                .get("project")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--project={project}"));
            }
            if let Some(heading) = args
                .get("heading")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--heading={heading}"));
            }
            if let Some(tags) = string_list_arg(args, "tags", ",") {
                cli_args.push(format!("--tags={tags}"));
            }
            if let Some(cl) = string_list_arg(args, "checklist", "\n") {
                cli_args.push(format!("--checklist={cl}"));
            }
            cli_args.push("--".to_string());
            cli_args.push(title.to_string());
            Ok(cli_args)
        }
        "complete" | "cancel" => {
            let task = args
                .get("task")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if task.is_empty() {
                return Err(format!(
                    "things_control({action}) requires non-empty 'task'"
                ));
            }
            Ok(vec![
                action.to_string(),
                "--json".to_string(),
                "--".to_string(),
                task.to_string(),
            ])
        }
        "edit" => {
            let task = args
                .get("task")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            if task.is_empty() {
                return Err("things_control(edit) requires non-empty 'task'".into());
            }
            let mut cli_args = vec!["edit".to_string(), "--json".to_string()];
            if let Some(title) = args
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--title={title}"));
            }
            if let Some(when) = args.get("when").and_then(|v| v.as_str()) {
                cli_args.push(format!("--when={}", when.trim()));
            }
            if let Some(dl) = args.get("deadline").and_then(|v| v.as_str()) {
                cli_args.push(format!("--deadline={}", dl.trim()));
            }
            if let Some(notes) = args.get("notes").and_then(|v| v.as_str()) {
                cli_args.push(format!("--notes={notes}"));
            }
            if let Some(project) = args
                .get("project")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--list={project}"));
            }
            if let Some(heading) = args
                .get("heading")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                cli_args.push(format!("--heading={heading}"));
            }
            if let Some(tags) = string_list_arg(args, "tags", ",") {
                cli_args.push(format!("--tags={tags}"));
            }
            if let Some(cl) = string_list_arg(args, "checklist", "\n") {
                cli_args.push(format!("--checklist={cl}"));
            }
            cli_args.push("--".to_string());
            cli_args.push(task.to_string());
            Ok(cli_args)
        }
        "open" => {
            let target = args
                .get("task")
                .or_else(|| args.get("view"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("today");
            let mut cli_args = vec!["open".to_string()];
            if !target.is_empty() {
                cli_args.push("--".to_string());
                cli_args.push(target.to_string());
            }
            Ok(cli_args)
        }
        other => Err(format!(
            "unsupported things_control action '{other}' (allowed: list, search, add, complete, cancel, edit, open)"
        )),
    }
}

pub async fn run_things_control(args: &Value) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .unwrap_or(50)
        .clamp(1, 200) as usize;

    match action.as_str() {
        "list" => {
            let view_str = args.get("view").and_then(|v| v.as_str()).unwrap_or("today");
            let view = ThingsView::parse(view_str).ok_or_else(|| {
                format!("unknown Things view '{view_str}' (expected today|inbox|upcoming|anytime|someday|deadlines|projects|areas)")
            })?;
            let mut items = list_things_view(view).await?;
            let total = items.len();
            items.truncate(limit);
            Ok(json!({
                "view": view.cli_subcommand(),
                "count": total,
                "items": items,
            }))
        }
        "search" => {
            let cli_args = build_things_cli_args("search", args)?;
            let query = cli_args.last().cloned().unwrap_or_default();
            let raw = run_things_cli(&cli_args).await?;
            let mut items = parse_things_items(&raw)?;
            let total = items.len();
            items.truncate(limit);
            Ok(json!({
                "query": query,
                "count": total,
                "items": items,
            }))
        }
        "add" => {
            let cli_args = build_things_cli_args("add", args)?;
            let title = cli_args.last().cloned().unwrap_or_default();
            let raw = run_things_cli(&cli_args).await?;
            let parsed: Value = serde_json::from_str(raw.trim()).unwrap_or_else(|_| {
                json!({
                    "created": true,
                    "title": title,
                    "output": raw.trim(),
                })
            });
            Ok(json!({
                "created": true,
                "task": parsed,
            }))
        }
        "complete" | "cancel" => {
            let cli_args = build_things_cli_args(&action, args)?;
            let task = cli_args.last().cloned().unwrap_or_default();
            let raw = run_things_cli(&cli_args).await?;
            let parsed: Value = serde_json::from_str(raw.trim())
                .unwrap_or_else(|_| json!({ "output": raw.trim() }));
            Ok(json!({
                "action": action,
                "task": task,
                "result": parsed,
            }))
        }
        "edit" => {
            let cli_args = build_things_cli_args("edit", args)?;
            let task = cli_args.last().cloned().unwrap_or_default();
            let raw = run_things_cli(&cli_args).await?;
            let parsed: Value = serde_json::from_str(raw.trim())
                .unwrap_or_else(|_| json!({ "output": raw.trim() }));
            Ok(json!({
                "edited": true,
                "task": task,
                "result": parsed,
            }))
        }
        "open" => {
            let cli_args = build_things_cli_args("open", args)?;
            let target = args
                .get("task")
                .or_else(|| args.get("view"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("today");
            let _ = run_things_cli(&cli_args).await?;
            Ok(json!({
                "opened": true,
                "target": target,
            }))
        }
        other => Err(format!(
            "unsupported things_control action '{other}' (allowed: list, search, add, complete, cancel, edit, open)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verified_things_json_and_formats_soul_briefing() {
        let raw = r#"[
            {
                "uuid": "u-1",
                "title": "Record demo videos for Acme Launch",
                "notes": "Bring lav mic and tripod",
                "status": "incomplete",
                "start": "Anytime",
                "startDate": "2026-12-21",
                "deadline": "2026-12-23",
                "projectTitle": "Acme Launch",
                "tags": ["video", "client"]
            },
            {
                "uuid": "u-2",
                "title": "Renew passport",
                "status": "incomplete",
                "start": "Anytime",
                "areaTitle": "Personal"
            }
        ]"#;
        let items = parse_things_items(raw).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].project.as_deref(), Some("Acme Launch"));
        assert_eq!(items[0].tags, vec!["video", "client"]);
        assert_eq!(items[1].area.as_deref(), Some("Personal"));

        let briefing = format_things_briefing(ThingsView::Today, &items);
        assert!(briefing.starts_with("You have 2 tasks on Today:\n\n"));
        assert!(
            briefing.contains(
                "- **Record demo videos for Acme Launch** — Acme Launch (due 2026-12-23)"
            )
        );
        assert!(briefing.contains("- **Renew passport** — Personal"));

        let empty = format_things_briefing(ThingsView::Inbox, &[]);
        assert_eq!(empty, "Your Things Inbox list is clear.");
    }

    #[test]
    fn guards_leading_dash_positional_args_with_double_dash_separator() {
        let search_args = build_things_cli_args("search", &json!({ "query": "--help" })).unwrap();
        assert_eq!(search_args, vec!["search", "--json", "--", "--help"]);

        let add_args = build_things_cli_args(
            "add",
            &json!({ "title": "- check invoices", "when": "today", "project": "Ops" }),
        )
        .unwrap();
        assert_eq!(
            add_args,
            vec![
                "add",
                "--json",
                "--when=today",
                "--project=Ops",
                "--",
                "- check invoices"
            ]
        );

        let complete_args =
            build_things_cli_args("complete", &json!({ "task": "--db=/tmp/x" })).unwrap();
        assert_eq!(
            complete_args,
            vec!["complete", "--json", "--", "--db=/tmp/x"]
        );

        let edit_args = build_things_cli_args(
            "edit",
            &json!({ "task": "- weekly review", "when": "tomorrow" }),
        )
        .unwrap();
        assert_eq!(
            edit_args,
            vec!["edit", "--json", "--when=tomorrow", "--", "- weekly review"]
        );

        let open_args = build_things_cli_args("open", &json!({ "task": "- inbox" })).unwrap();
        assert_eq!(open_args, vec!["open", "--", "- inbox"]);
    }
}
