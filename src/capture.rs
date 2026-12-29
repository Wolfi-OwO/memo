//! Reads only the new part of a transcript, so the cost does not grow with session length.

use crate::{one_line, project_of, R};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

pub fn run(c: &mut Connection, hook: &Value) -> R<()> {
    let Some(path) = hook["transcript_path"].as_str() else {
        return Ok(());
    };
    // Sessions another memory plugin starts for its own model calls are not the user's work.
    if path.contains("observer-sessions") {
        return Ok(());
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return Ok(());
    };
    let len = file.metadata()?.len();
    // Immediate: two hooks on the same file must not read the same offset.
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut pos: u64 = tx
        .query_row("SELECT pos FROM offsets WHERE path = ?1", [path], |r| {
            r.get::<_, i64>(0)
        })
        .map(|v| v as u64)
        .unwrap_or(0);
    if pos > len {
        pos = 0; // rewritten file; the uuid key drops what is already stored
    }
    file.seek(SeekFrom::Start(pos))?;
    let mut reader = BufReader::with_capacity(1 << 16, file);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader.read_until(b'\n', &mut line)?;
        // A line without its newline is still being written; take it next time.
        if n == 0 || line.last() != Some(&b'\n') {
            break;
        }
        pos += n as u64;
        if let Ok(v) = serde_json::from_slice::<Value>(&line) {
            store(&tx, &v)?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO offsets VALUES(?1, ?2)",
        params![path, pos as i64],
    )?;
    tx.commit()?;
    Ok(())
}

fn store(c: &Connection, v: &Value) -> R<()> {
    let kind = v["type"].as_str().unwrap_or("");
    // Typed while Claude was working: stored as an attachment, not as a user turn.
    let queued = &v["attachment"];
    let queued = (kind == "attachment"
        && queued["type"] == "queued_command"
        && queued["origin"]["kind"] == "human")
        .then(|| &queued["prompt"]);
    if !(queued.is_some() || kind == "user" || kind == "assistant")
        || v["isSidechain"] == true
        || v["isMeta"] == true
        || v["isCompactSummary"] == true
    {
        return Ok(());
    }
    let (Some(uuid), Some(session)) = (v["uuid"].as_str(), v["sessionId"].as_str()) else {
        return Ok(());
    };
    // One project per session: the first one seen, so a `cd` does not split the history.
    let project: String = c
        .query_row(
            "SELECT project FROM events WHERE session = ?1 LIMIT 1",
            [session],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| project_of(v["cwd"].as_str().unwrap_or("")));
    let ts = v["timestamp"].as_str().unwrap_or("");
    let content = queued.unwrap_or(&v["message"]["content"]);
    let kind = if queued.is_some() { "user" } else { kind };
    // New tokens this answer cost. Every block of a message repeats the figure, so keep one per message.
    if let (Some(id), Some(u)) = (
        v["message"]["id"].as_str(),
        v["message"]["usage"].as_object(),
    ) {
        let spent: u64 = [
            "input_tokens",
            "cache_creation_input_tokens",
            "output_tokens",
        ]
        .iter()
        .filter_map(|k| u.get(*k).and_then(Value::as_u64))
        .sum();
        c.execute(
            "INSERT INTO events VALUES(?1,?2,?3,?4,'usage',?5)
             ON CONFLICT(uuid) DO UPDATE SET text = max(CAST(text AS INTEGER), CAST(excluded.text AS INTEGER))",
            params![format!("usage:{id}"), session, project, ts, spent.to_string()],
        )?;
    }
    let blocks: Vec<Value> = match content {
        Value::String(s) => vec![serde_json::json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        _ => return Ok(()),
    };
    // A choice made in a question dialog is the user's decision, though it arrives as a tool result.
    if let Some(answers) = v["toolUseResult"]["answers"].as_object() {
        let text = answers
            .iter()
            .map(|(q, a)| {
                format!(
                    "answer: {} ({})",
                    a.as_str().unwrap_or(""),
                    one_line(q, 160)
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        insert(
            c,
            &format!("{uuid}:answer"),
            session,
            &project,
            ts,
            "prompt",
            &text,
        )?;
    }
    for (i, b) in blocks.iter().enumerate() {
        let (what, text) = match (kind, b["type"].as_str()) {
            ("user", Some("text")) => {
                let t = b["text"].as_str().unwrap_or("").trim();
                // Harness messages arrive as user turns wrapped in tags or brackets.
                if (t.starts_with('<') && !t.starts_with("<pasted_content"))
                    || t.starts_with("[Request")
                    || t.starts_with("Caveat:")
                {
                    continue;
                }
                ("prompt", t.to_string())
            }
            ("assistant", Some("text")) => {
                ("reply", b["text"].as_str().unwrap_or("").trim().to_string())
            }
            ("assistant", Some("tool_use")) => {
                let input = &b["input"];
                let arg = [
                    "file_path",
                    "command",
                    "code",
                    "description",
                    "pattern",
                    "url",
                    "query",
                    "prompt",
                    "skill",
                ]
                .iter()
                .find_map(|k| input[*k].as_str())
                .unwrap_or("");
                (
                    "tool",
                    format!(
                        "{} {}",
                        b["name"].as_str().unwrap_or("?"),
                        one_line(arg, 300)
                    ),
                )
            }
            _ => continue,
        };
        insert(
            c,
            &format!("{uuid}:{i}"),
            session,
            &project,
            ts,
            what,
            &text,
        )?;
    }
    Ok(())
}

fn insert(
    c: &Connection,
    id: &str,
    session: &str,
    project: &str,
    ts: &str,
    what: &str,
    text: &str,
) -> R<()> {
    if text.is_empty() {
        return Ok(());
    }
    let added = c.execute(
        "INSERT OR IGNORE INTO events VALUES(?1,?2,?3,?4,?5,?6)",
        params![id, session, project, ts, what, text],
    )?;
    if added == 1 && what != "tool" {
        crate::search::add(
            c,
            &format!("event:{id}"),
            project,
            ts.get(..10).unwrap_or(""),
            "",
            text,
        )?;
    }
    Ok(())
}
