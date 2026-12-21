use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

pub fn imessage_control_tool_def(readonly_only: bool) -> Value {
    let actions = if readonly_only {
        json!(["recent_chats", "read_chat", "search"])
    } else {
        json!(["recent_chats", "read_chat", "search", "send"])
    };
    let desc = if readonly_only {
        "Read macOS iMessage/SMS conversations directly from Messages chat.db with Contacts name resolution in ONE call (~40ms): recent_chats (with unread flags), read_chat (by contact name, phone, email, or chat_guid), and search."
    } else {
        "Read and send macOS iMessage/SMS directly in ONE call (~40ms, zero UI clicking): recent_chats, read_chat (by contact name, phone, email, or chat_guid), search, and send (harness ALWAYS prompts the user to confirm recipient + exact message text before sending)."
    };
    json!({
        "type": "function",
        "function": {
            "name": "imessage_control",
            "description": desc,
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": actions,
                        "description": "iMessage action to perform"
                    },
                    "contact": {
                        "type": "string",
                        "description": "Contact name (e.g. 'Alex'), phone number, or email (for read_chat or send)"
                    },
                    "chat_guid": {
                        "type": "string",
                        "description": "Optional exact chat_guid from recent_chats/search (for read_chat or send)"
                    },
                    "query": {
                        "type": "string",
                        "description": "Keyword to search across recent iMessages (for action='search')"
                    },
                    "text": {
                        "type": "string",
                        "description": "Exact message text to send (for action='send'; always user-confirmed)"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 40,
                        "description": "Max chats or messages to return (default 15)"
                    }
                },
                "required": ["action"]
            }
        }
    })
}

#[cfg(target_os = "macos")]
fn escape_applescript_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "")
        .replace('\n', "\\n")
}

fn chat_db_path() -> Option<PathBuf> {
    let p = dirs::home_dir()?.join("Library/Messages/chat.db");
    p.exists().then_some(p)
}

fn address_book_dbs() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let root = home.join("Library/Application Support/AddressBook");
    let mut out = Vec::new();
    let direct = root.join("AddressBook-v22.abcddb");
    if direct.exists() {
        out.push(direct);
    }
    if let Ok(entries) = std::fs::read_dir(root.join("Sources")) {
        for entry in entries.flatten() {
            let db = entry.path().join("AddressBook-v22.abcddb");
            if db.exists() {
                out.push(db);
            }
        }
    }
    out
}

async fn run_sqlite_json(db_path: &Path, sql: &str) -> Result<Vec<Value>, String> {
    let mut cmd = tokio::process::Command::new("/usr/bin/sqlite3");
    cmd.arg("-readonly")
        .arg("-json")
        .arg(db_path)
        .arg(sql)
        .kill_on_drop(true);

    let out = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| format!("sqlite3 timed out reading {}", db_path.display()))?
        .map_err(|e| format!("failed to spawn sqlite3: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.contains("authorization denied")
            || stderr.contains("unable to open database")
            || stderr.contains("Operation not permitted")
        {
            return Err(format!(
                "Cannot read {} — grant Full Disk Access in System Settings ({stderr})",
                db_path.display()
            ));
        }
        return Err(format!("sqlite3 error: {stderr}"));
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<Value>>(trimmed)
        .map_err(|e| format!("failed to parse sqlite3 JSON: {e}"))
}

fn normalize_phone_key(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() < 7 {
        return None;
    }
    // Compare last 10 digits so "+1 (555) 234-5678" and "5552345678" always match.
    if digits.len() > 10 {
        Some(digits[digits.len() - 10..].to_string())
    } else {
        Some(digits)
    }
}

fn normalize_handle_key(handle: &str) -> String {
    let trimmed = handle.trim();
    if trimmed.contains('@') {
        trimmed.to_ascii_lowercase()
    } else {
        normalize_phone_key(trimmed).unwrap_or_else(|| trimmed.to_ascii_lowercase())
    }
}

/// Loads a lightweight `normalized_handle -> Display Name` map from macOS Contacts SQLite DBs.
/// Silently returns empty map if Contacts isn't readable (raw handles remain usable).
async fn load_contacts_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let sql = "SELECT r.ZFIRSTNAME AS first, r.ZLASTNAME AS last, r.ZNICKNAME AS nick, r.ZORGANIZATION AS org, \
               p.ZFULLNUMBER AS phone, NULL AS email \
               FROM ZABCDRECORD r JOIN ZABCDPHONENUMBER p ON p.ZOWNER = r.Z_PK \
               UNION ALL \
               SELECT r.ZFIRSTNAME AS first, r.ZLASTNAME AS last, r.ZNICKNAME AS nick, r.ZORGANIZATION AS org, \
               NULL AS phone, e.ZADDRESS AS email \
               FROM ZABCDRECORD r JOIN ZABCDEMAILADDRESS e ON e.ZOWNER = r.Z_PK;";
    for db in address_book_dbs() {
        let Ok(rows) = run_sqlite_json(&db, sql).await else {
            continue;
        };
        for row in rows {
            let first = row
                .get("first")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let last = row
                .get("last")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let nick = row
                .get("nick")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let org = row.get("org").and_then(|v| v.as_str()).unwrap_or("").trim();
            let name = if !first.is_empty() || !last.is_empty() {
                format!("{first} {last}").trim().to_string()
            } else if !nick.is_empty() {
                nick.to_string()
            } else if !org.is_empty() {
                org.to_string()
            } else {
                continue;
            };
            if let Some(phone) = row.get("phone").and_then(|v| v.as_str())
                && let Some(key) = normalize_phone_key(phone)
            {
                map.entry(key).or_insert_with(|| name.clone());
            }
            if let Some(email) = row.get("email").and_then(|v| v.as_str()) {
                let key = email.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    map.entry(key).or_insert_with(|| name.clone());
                }
            }
        }
    }
    map
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    let clean = hex.trim();
    if clean.is_empty() || !clean.len().is_multiple_of(2) {
        return None;
    }
    let bytes = clean.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

/// Decodes plain text from macOS Messages `attributedBody` (`NSArchiver` / `typedstream`) hex blobs
/// produced on macOS Ventura/Sonoma/Sequoia/Tahoe when `message.text` is NULL.
pub fn decode_attributed_body_hex(hex: &str) -> Option<String> {
    let bytes = decode_hex_bytes(hex)?;
    decode_attributed_body_bytes(&bytes)
}

pub fn decode_attributed_body_bytes(bytes: &[u8]) -> Option<String> {
    let marker = b"NSString";
    let start_pos = bytes.windows(marker.len()).position(|w| w == marker)?;
    let tail = &bytes[start_pos + marker.len()..];
    // Find the `+` (0x2b) typedstream string payload introducer shortly after NSString.
    let plus_pos = tail.iter().take(24).position(|&b| b == b'+')?;
    let mut idx = plus_pos + 1;
    let first_len_byte = *tail.get(idx)?;
    idx += 1;

    let str_len: usize = if first_len_byte < 0x80 {
        first_len_byte as usize
    } else if first_len_byte == 0x81 {
        let lo = *tail.get(idx)? as usize;
        let hi = *tail.get(idx + 1)? as usize;
        idx += 2;
        lo | (hi << 8)
    } else if first_len_byte == 0x82 {
        let b0 = *tail.get(idx)? as usize;
        let b1 = *tail.get(idx + 1)? as usize;
        let b2 = *tail.get(idx + 2)? as usize;
        let b3 = *tail.get(idx + 3)? as usize;
        idx += 4;
        b0 | (b1 << 8) | (b2 << 16) | (b3 << 24)
    } else {
        return None;
    };

    if str_len == 0 || idx.checked_add(str_len)? > tail.len() {
        return None;
    }
    let slice = &tail[idx..idx + str_len];
    let text = String::from_utf8_lossy(slice)
        .replace('\u{fffc}', "") // strip inline attachment placeholder char
        .trim()
        .to_string();
    if text.is_empty() { None } else { Some(text) }
}

fn extract_message_text(row: &Value) -> String {
    if let Some(t) = row.get("text").and_then(|v| v.as_str()) {
        let clean = t.replace('\u{fffc}', "").trim().to_string();
        if !clean.is_empty() {
            return clean;
        }
    }
    if let Some(hex) = row.get("body_hex").and_then(|v| v.as_str())
        && let Some(decoded) = decode_attributed_body_hex(hex)
    {
        return decoded;
    }
    if row
        .get("has_attachments")
        .and_then(|v| v.as_i64())
        .unwrap_or(0)
        > 0
    {
        "[attachment]".into()
    } else {
        String::new()
    }
}

/// Lists recent iMessage/SMS chats with resolved contact names and decoded last-message previews.
pub async fn list_recent_imessage_chats(limit: usize) -> Result<Vec<Value>, String> {
    let db = chat_db_path()
        .ok_or_else(|| "Messages database ~/Library/Messages/chat.db not found".to_string())?;
    let capped = limit.clamp(1, 40);
    let sql = format!(
        "SELECT \
           c.guid AS chat_guid, \
           c.chat_identifier AS chat_identifier, \
           c.display_name AS display_name, \
           c.service_name AS service, \
           m.text AS text, \
           hex(m.attributedBody) AS body_hex, \
           m.is_from_me AS is_from_me, \
           m.is_read AS is_read, \
           m.cache_has_attachments AS has_attachments, \
           datetime(m.date / 1000000000 + 978307200, 'unixepoch', 'localtime') AS last_time \
         FROM chat c \
         JOIN chat_message_join cmj ON cmj.chat_id = c.ROWID \
         JOIN message m ON m.ROWID = cmj.message_id \
         WHERE cmj.message_id = ( \
           SELECT MAX(cmj2.message_id) FROM chat_message_join cmj2 WHERE cmj2.chat_id = c.ROWID \
         ) \
         ORDER BY m.date DESC \
         LIMIT {capped};"
    );

    let (rows_res, contacts) = tokio::join!(run_sqlite_json(&db, &sql), load_contacts_map());
    let rows = rows_res?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let chat_guid = row
            .get("chat_guid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let ident = row
            .get("chat_identifier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let display = row
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let resolved_name = if !display.is_empty() {
            display
        } else {
            contacts
                .get(&normalize_handle_key(&ident))
                .cloned()
                .unwrap_or_else(|| ident.clone())
        };
        let is_from_me = row.get("is_from_me").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
        let is_read = row.get("is_read").and_then(|v| v.as_i64()).unwrap_or(1) != 0;
        let preview: String = extract_message_text(&row).chars().take(160).collect();
        let last_time = row
            .get("last_time")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        out.push(json!({
            "chat_guid": chat_guid,
            "contact": resolved_name,
            "handle": ident,
            "unread": !is_from_me && !is_read,
            "last_from_me": is_from_me,
            "last_time": last_time,
            "preview": preview,
        }));
    }
    Ok(out)
}

pub fn format_imessage_recent_briefing(chats: &[Value]) -> String {
    if chats.is_empty() {
        return "No recent iMessages found.".into();
    }
    let unread_count = chats
        .iter()
        .filter(|c| c.get("unread").and_then(|v| v.as_bool()).unwrap_or(false))
        .count();
    let header = if unread_count > 0 {
        format!("Recent iMessages ({unread_count} unread):")
    } else {
        "Recent iMessages (all read):".to_string()
    };
    let mut lines = vec![header];
    for c in chats.iter().take(6) {
        let who = c
            .get("contact")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown");
        let unread_tag = if c.get("unread").and_then(|v| v.as_bool()).unwrap_or(false) {
            " *(unread)*"
        } else {
            ""
        };
        let preview = c.get("preview").and_then(|v| v.as_str()).unwrap_or("");
        let short_prev: String = preview.chars().take(90).collect();
        lines.push(format!("- **{who}**{unread_tag}: {short_prev}"));
    }
    lines.join("\n")
}

async fn resolve_chat_guid(
    contact_or_guid: &str,
    contacts: &HashMap<String, String>,
) -> Result<(String, String), String> {
    let needle = contact_or_guid.trim();
    if needle.is_empty() {
        return Err("contact or chat_guid is required".into());
    }
    let recent = list_recent_imessage_chats(40).await?;
    let lower = needle.to_ascii_lowercase();
    let phone_needle = normalize_phone_key(needle);

    for c in &recent {
        let guid = c.get("chat_guid").and_then(|v| v.as_str()).unwrap_or("");
        let contact = c.get("contact").and_then(|v| v.as_str()).unwrap_or("");
        let handle = c.get("handle").and_then(|v| v.as_str()).unwrap_or("");
        if guid.eq_ignore_ascii_case(needle)
            || contact.to_ascii_lowercase().contains(&lower)
            || handle.to_ascii_lowercase().contains(&lower)
            || phone_needle
                .as_deref()
                .is_some_and(|pn| normalize_handle_key(handle) == pn)
        {
            return Ok((guid.to_string(), contact.to_string()));
        }
    }

    // Fallback: match against Contacts map (even if outside last 40 chats)
    for (handle_key, name) in contacts {
        if name.to_ascii_lowercase().contains(&lower) {
            return Ok((handle_key.clone(), name.clone()));
        }
    }

    Err(format!("No recent iMessage chat matching '{needle}'"))
}

pub async fn read_imessage_chat(contact_or_guid: &str, limit: usize) -> Result<Value, String> {
    let db = chat_db_path()
        .ok_or_else(|| "Messages database ~/Library/Messages/chat.db not found".to_string())?;
    let contacts = load_contacts_map().await;
    let (guid, contact_name) = resolve_chat_guid(contact_or_guid, &contacts).await?;
    let capped = limit.clamp(1, 50);
    let safe_guid = guid.replace('\'', "''");
    let sql = format!(
        "SELECT \
           m.text AS text, \
           hex(m.attributedBody) AS body_hex, \
           m.is_from_me AS is_from_me, \
           m.cache_has_attachments AS has_attachments, \
           h.id AS sender_handle, \
           datetime(m.date / 1000000000 + 978307200, 'unixepoch', 'localtime') AS sent_at \
         FROM message m \
         JOIN chat_message_join cmj ON cmj.message_id = m.ROWID \
         JOIN chat c ON c.ROWID = cmj.chat_id \
         LEFT JOIN handle h ON h.ROWID = m.handle_id \
         WHERE c.guid = '{safe_guid}' \
         ORDER BY m.date DESC \
         LIMIT {capped};"
    );
    let mut rows = run_sqlite_json(&db, &sql).await?;
    rows.reverse(); // chronological order for easy reading
    let messages: Vec<Value> = rows
        .iter()
        .filter_map(|r| {
            let text = extract_message_text(r);
            if text.is_empty() {
                return None;
            }
            let from_me = r.get("is_from_me").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
            let from = if from_me {
                "Me".to_string()
            } else {
                let sh = r
                    .get("sender_handle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                contacts
                    .get(&normalize_handle_key(sh))
                    .cloned()
                    .unwrap_or_else(|| {
                        if !contact_name.is_empty() {
                            contact_name.clone()
                        } else {
                            sh.to_string()
                        }
                    })
            };
            Some(json!({
                "from": from,
                "time": r.get("sent_at").and_then(|v| v.as_str()).unwrap_or(""),
                "text": text,
            }))
        })
        .collect();
    Ok(json!({
        "ok": true,
        "chat_guid": guid,
        "contact": contact_name,
        "count": messages.len(),
        "messages": messages,
    }))
}

pub async fn search_imessages(query: &str, limit: usize) -> Result<Value, String> {
    let db = chat_db_path()
        .ok_or_else(|| "Messages database ~/Library/Messages/chat.db not found".to_string())?;
    let q_lower = query.trim().to_ascii_lowercase();
    if q_lower.is_empty() {
        return Err("imessage_control(action='search') requires non-empty 'query'".into());
    }
    let capped = limit.clamp(1, 30);
    // Scan recent 600 messages in Rust so both `text` and `attributedBody` blobs are searchable!
    let sql = "SELECT \
           c.guid AS chat_guid, \
           c.chat_identifier AS chat_identifier, \
           c.display_name AS display_name, \
           m.text AS text, \
           hex(m.attributedBody) AS body_hex, \
           m.is_from_me AS is_from_me, \
           datetime(m.date / 1000000000 + 978307200, 'unixepoch', 'localtime') AS sent_at \
         FROM message m \
         JOIN chat_message_join cmj ON cmj.message_id = m.ROWID \
         JOIN chat c ON c.ROWID = cmj.chat_id \
         ORDER BY m.date DESC \
         LIMIT 600;";
    let (rows_res, contacts) = tokio::join!(run_sqlite_json(&db, sql), load_contacts_map());
    let rows = rows_res?;

    let mut matches = Vec::new();
    for r in rows {
        let text = extract_message_text(&r);
        if text.is_empty() || !text.to_ascii_lowercase().contains(&q_lower) {
            continue;
        }
        let ident = r
            .get("chat_identifier")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let display = r
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let who = if !display.is_empty() {
            display.to_string()
        } else {
            contacts
                .get(&normalize_handle_key(ident))
                .cloned()
                .unwrap_or_else(|| ident.to_string())
        };
        let from_me = r.get("is_from_me").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
        matches.push(json!({
            "chat_guid": r.get("chat_guid").and_then(|v| v.as_str()).unwrap_or(""),
            "contact": who,
            "from": if from_me { "Me" } else { who.as_str() },
            "time": r.get("sent_at").and_then(|v| v.as_str()).unwrap_or(""),
            "text": text.chars().take(200).collect::<String>(),
        }));
        if matches.len() >= capped {
            break;
        }
    }
    Ok(json!({
        "ok": true,
        "query": query,
        "count": matches.len(),
        "matches": matches,
    }))
}

/// Sends an iMessage/SMS via `Messages.app` AppleScript.
/// Callers MUST obtain explicit user confirmation via `ConfirmationHandler` before calling this!
pub async fn send_imessage(recipient_or_guid: &str, text: &str) -> Result<Value, String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (recipient_or_guid, text);
        Err("imessage_control send is macOS-only".into())
    }
    #[cfg(target_os = "macos")]
    {
        let body = text.trim();
        if body.is_empty() {
            return Err("cannot send an empty iMessage".into());
        }
        let target = recipient_or_guid.trim();
        if target.is_empty() {
            return Err("recipient or chat_guid is required".into());
        }
        let contacts = load_contacts_map().await;
        // Resolve human name ("Alex") to an existing chat_guid when available.
        let resolved_guid = if target.contains(";-;") || target.contains(";+;") {
            Some(target.to_string())
        } else {
            resolve_chat_guid(target, &contacts)
                .await
                .ok()
                .filter(|(g, _)| g.contains(";-;") || g.contains(";+;"))
                .map(|(g, _)| g)
        };

        let esc_body = escape_applescript_str(body);
        let script = if let Some(guid) = &resolved_guid {
            let esc_guid = escape_applescript_str(guid);
            format!(
                r#"tell application "Messages"
  set targetChat to text chat id "{esc_guid}"
  send "{esc_body}" to targetChat
end tell"#
            )
        } else {
            let esc_target = escape_applescript_str(target);
            format!(
                r#"tell application "Messages"
  set targetService to 1st account whose service type = iMessage
  set targetBuddy to participant "{esc_target}" of targetService
  send "{esc_body}" to targetBuddy
end tell"#
            )
        };

        let mut cmd = tokio::process::Command::new("/usr/bin/osascript");
        cmd.arg("-e").arg(&script).kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(6), cmd.output())
            .await
            .map_err(|_| "Messages.app send timed out after 6s".to_string())?
            .map_err(|e| format!("failed to launch osascript: {e}"))?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Ok(json!({
            "ok": true,
            "sent": true,
            "target": resolved_guid.unwrap_or_else(|| target.to_string()),
        }))
    }
}

/// Read-only dispatcher for `imessage_control` (`recent_chats`, `read_chat`, `search`).
/// (`send` is handled inside `Agent` so it always passes through `ConfirmationHandler` first.)
pub async fn run_imessage_readonly(args: &Value) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(|v| v.as_str())
        .unwrap_or("recent_chats")
        .trim()
        .to_ascii_lowercase();
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .unwrap_or(15);

    match action.as_str() {
        "recent_chats" => {
            let chats = list_recent_imessage_chats(limit).await?;
            Ok(json!({
                "ok": true,
                "count": chats.len(),
                "chats": chats,
            }))
        }
        "read_chat" => {
            let who = args
                .get("contact")
                .or_else(|| args.get("chat_guid"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            read_imessage_chat(who, limit).await
        }
        "search" => {
            let q = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            search_imessages(q, limit).await
        }
        "send" => Err("imessage_control(action='send') requires foreground confirmation".into()),
        other => Err(format!(
            "unsupported imessage_control action '{other}' (expected recent_chats|read_chat|search|send)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_short_and_u16_attributed_body_blobs() {
        // Short (<128 bytes) typedstream payload
        let mut short = b"streamtyped\x81\xe8\x03\x84\x01@\x84\x84\x84\x12NSAttributedString\x00\x84\x84\x08NSObject\x00\x85\x92\x84\x84\x84\x08NSString\x01\x94\x84\x01+".to_vec();
        let msg = "On my way home!";
        short.push(msg.len() as u8);
        short.extend_from_slice(msg.as_bytes());
        short.extend_from_slice(b"\x86\x84\x02iI");
        assert_eq!(decode_attributed_body_bytes(&short).as_deref(), Some(msg));

        // Longer (>=128 bytes) typedstream payload with 0x81 u16 length
        let mut long = b"headerNSString\x01\x94\x84\x01+".to_vec();
        let long_msg = "Picking up groceries — milk, eggs, coffee, bread, apples, and snacks for the weekend road trip before heading back home around 6pm!";
        assert!(long_msg.len() > 127);
        long.push(0x81);
        long.push((long_msg.len() & 0xff) as u8);
        long.push(((long_msg.len() >> 8) & 0xff) as u8);
        long.extend_from_slice(long_msg.as_bytes());
        long.push(0x86);
        assert_eq!(
            decode_attributed_body_bytes(&long).as_deref(),
            Some(long_msg)
        );
    }

    #[test]
    fn normalizes_phone_numbers_and_formats_briefing() {
        assert_eq!(normalize_handle_key("+1 (555) 234-0199"), "5552340199");
        assert_eq!(normalize_handle_key("555-234-0199"), "5552340199");
        assert_eq!(normalize_handle_key("Alex@Example.org"), "alex@example.org");
        let chats = vec![
            json!({ "contact": "Alex", "unread": true, "preview": "Can you grab milk?" }),
            json!({ "contact": "Sam Taylor", "unread": false, "preview": "Policy updated." }),
        ];
        let b = format_imessage_recent_briefing(&chats);
        assert!(b.contains("1 unread"));
        assert!(b.contains("**Alex** *(unread)*: Can you grab milk?"));
    }
}
