//! Reads only the new part of a transcript, so the cost does not grow with session length.

use crate::{one_line, project_of, R};
use rusqlite::{params, Connection, TransactionBehavior};
use serde_json::Value;
use std::io::{BufRead, BufReader, Seek, SeekFrom};

pub fn run(c: &mut Connection, hook: &Value) -> R<()> {
    let Some(path) = hook["transcript_path"].as_str() else { return Ok(()) };
    // Sessions another memory plugin starts for its own model calls are not the user's work.
    if path.contains("observer-sessions") {
        return Ok(());
    }
    let Ok(mut file) = std::fs::File::open(path) else { return Ok(()) };
    let len = file.metadata()?.len();
    // Immediate: two hooks on the same file must not read the same offset.
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut pos: u64 = tx
        .query_row("SELECT pos FROM offsets WHERE path = ?1", [path], |r| r.get::<_, i64>(0))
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
    tx.execute("INSERT OR REPLACE INTO offsets VALUES(?1, ?2)", params![path, pos as i64])?;
    tx.commit()?;
    Ok(())
}

fn store(c: &Connection, v: &Value) -> R<()> {
    let kind = v["type"].as_str().unwrap_or("");
    if !(kind == "user" || kind == "assistant") || v["isSidechain"] == true || v["isMeta"] == true || v["isCompactSummary"] == true {
        return Ok(());
    }
    let (Some(uuid), Some(session)) = (v["uuid"].as_str(), v["sessionId"].as_str()) else { return Ok(()) };
    let project = project_of(v["cwd"].as_str().unwrap_or(""));
    let ts = v["timestamp"].as_str().unwrap_or("");
    let content = &v["message"]["content"];
    let blocks: Vec<Value> = match content {
        Value::String(s) => vec![serde_json::json!({"type": "text", "text": s})],
        Value::Array(a) => a.clone(),
        _ => return Ok(()),
    };
    for (i, b) in blocks.iter().enumerate() {
        let (what, text) = match (kind, b["type"].as_str()) {
            ("user", Some("text")) => {
                let t = b["text"].as_str().unwrap_or("").trim();
                // Harness messages arrive as user turns wrapped in tags or brackets.
                if t.starts_with('<') || t.starts_with("[Request") || t.starts_with("Caveat:") {
                    continue;
                }
                ("prompt", t.to_string())
            }
            ("assistant", Some("text")) => ("reply", b["text"].as_str().unwrap_or("").trim().to_string()),
            ("assistant", Some("tool_use")) => {
                let input = &b["input"];
                let arg = ["file_path", "command", "description", "pattern", "url", "query", "skill"]
                    .iter()
                    .find_map(|k| input[*k].as_str())
                    .unwrap_or("");
                ("tool", format!("{} {}", b["name"].as_str().unwrap_or("?"), one_line(arg, 300)))
            }
            _ => continue,
        };
        if text.is_empty() {
            continue;
        }
        let id = format!("{uuid}:{i}");
        let added = c.execute("INSERT OR IGNORE INTO events VALUES(?1,?2,?3,?4,?5,?6)", params![id, session, project, ts, what, text])?;
        if added == 1 && what != "tool" {
            c.execute("INSERT INTO search VALUES(?1,?2,?3,?4)", params![format!("event:{id}"), project, ts.get(..10).unwrap_or(""), text])?;
        }
    }
    Ok(())
}
