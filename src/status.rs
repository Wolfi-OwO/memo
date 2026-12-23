//! The on-screen overview. It goes to the terminal only, never into the model's context.

use crate::digest::{has_table, open_work, SAME_PROJECT};
use crate::{data_dir, one_line, R};
use rusqlite::{params, Connection};

const ROWS: usize = 30;

/// Rough rule for English text and code; every token figure printed here is marked "≈".
fn tokens(chars: i64) -> i64 {
    chars / 4
}

fn thousands(n: i64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn icon(kind: &str) -> &'static str {
    match kind {
        "bugfix" => "●",
        "feature" => "◆",
        "refactor" => "↻",
        "change" => "✓",
        "discovery" => "○",
        "decision" => "⚖",
        "security_alert" => "⚠",
        "security_note" => "⚷",
        "sensitive" => "⊘",
        "note" => "✎",
        _ => "›",
    }
}

fn number(c: &Connection, sql: &str, project: &str) -> i64 {
    c.query_row(sql, params![project], |r| r.get::<_, Option<i64>>(0)).ok().flatten().unwrap_or(0)
}

/// `loaded` is the number of characters handed to the model at session start.
pub fn build(c: &Connection, project: &str, loaded: usize) -> R<String> {
    let imported = has_table(c, "cm_observations");
    let now: String = c.query_row("SELECT strftime('%Y-%m-%d %H:%M','now','localtime')", [], |r| r.get(0))?;
    let mut out = format!(
        "[{project}] memo, {now}\n{}\nLegend: › prompt  ✎ note  ● bugfix  ◆ feature  ↻ refactor  ✓ change  ○ discovery  ⚖ decision  ⚠ alert  ⚷ security  ⊘ sensitive\n",
        "─".repeat(60)
    );

    // Newest entries of both sources; `full` is what reading each one completely would cost.
    let cm = if imported {
        format!(
            "SELECT 'obs:'||id AS ref, created_at AS ts, type AS kind, title AS text,
                    length(concat_ws(' ', title, subtitle, narrative, text, facts)) AS full
             FROM (SELECT * FROM cm_observations WHERE {SAME_PROJECT} AND title IS NOT NULL ORDER BY created_at_epoch DESC LIMIT {ROWS}) UNION ALL "
        )
    } else {
        String::new()
    };
    let sql = format!(
        "SELECT ref, strftime('%Y-%m-%d',ts,'localtime'), strftime('%H:%M',ts,'localtime'), kind, text, full FROM (
           {cm}SELECT '' AS ref, ts, kind, text, length(text) AS full FROM events WHERE {SAME_PROJECT} AND kind IN ('prompt','note')
         ) ORDER BY ts DESC, ref DESC LIMIT {ROWS}"
    );
    let mut q = c.prepare(&sql)?;
    let mut rows = q.query(params![project])?;
    let mut list = Vec::new();
    let mut full = 0;
    while let Some(r) = rows.next()? {
        full += r.get::<_, i64>(5)?;
        list.push((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?));
    }
    let mut day = String::new();
    let mut shown = 0;
    for (id, date, time, kind, text) in list.iter().rev() {
        if *date != day {
            out.push_str(&format!("\n{date}\n"));
            day = date.clone();
        }
        let line = format!("  {time}  {} {:<10} {}\n", icon(kind), id.trim_start_matches("obs:"), one_line(text, 90));
        shown += line.chars().count() as i64;
        out.push_str(&line);
    }

    let open = open_work(c, project, None)?;
    if !open.is_empty() {
        out.push_str("\nOpen work\n");
        for l in open.iter().take(5) {
            out.push_str(&format!("  {}\n", one_line(l, 110)));
        }
    }

    let mine = |kind: &str| number(c, &format!("SELECT count(*) FROM events WHERE {SAME_PROJECT} AND kind='{kind}'"), project);
    let today = number(c, &format!("SELECT count(*) FROM events WHERE {SAME_PROJECT} AND ts >= strftime('%Y-%m-%dT%H:%M:%SZ','now','localtime','start of day','utc')"), project);
    let summaries = if has_table(c, "cm_session_summaries") {
        number(c, &format!("SELECT count(*) FROM cm_session_summaries WHERE {SAME_PROJECT}"), project)
    } else {
        0
    };
    let mut stored = number(c, &format!("SELECT sum(length(text)) FROM events WHERE {SAME_PROJECT}"), project);
    let (mut observations, mut work) = (0, 0);
    if imported {
        let sql = format!("SELECT count(*), sum(length(concat_ws(' ', title, subtitle, narrative, text, facts))), sum(discovery_tokens) FROM cm_observations WHERE {SAME_PROJECT}");
        let (n, chars, spent) = c.query_row(&sql, params![project], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?)))?;
        observations = n;
        stored += chars.unwrap_or(0);
        work = spent.unwrap_or(0);
    }
    let disk = std::fs::metadata(data_dir().join("memo.db")).map(|m| m.len() / 1_000_000).unwrap_or(0);

    out.push_str("\nMemory saved for this project\n");
    out.push_str(&format!(
        "  imported: {} observations, {} summaries\n",
        thousands(observations),
        thousands(summaries)
    ));
    out.push_str(&format!(
        "  captured by memo: {} prompts, {} replies, {} tool calls ({} entries today)\n",
        thousands(mine("prompt")),
        thousands(mine("reply")),
        thousands(mine("tool")),
        thousands(today)
    ));
    out.push_str(&format!("  database: {} MB for all projects\n", thousands(disk as i64)));

    let read = tokens(loaded as i64);
    let listed = tokens(full);
    out.push_str("\nContext economics\n");
    out.push_str(&format!("  loaded into Claude: ≈{} tokens\n", thousands(read)));
    out.push_str(&format!("  all stored text: ≈{} tokens, kept out of context\n", thousands(tokens(stored))));
    if listed > 0 {
        out.push_str(&format!(
            "  the list above: ≈{} tokens on screen, ≈{} in full ({}% smaller)\n",
            thousands(tokens(shown)),
            thousands(listed),
            (100 - tokens(shown) * 100 / listed).max(0)
        ));
    }
    if work > 0 {
        out.push_str(&format!("  work behind the imported records: {} tokens (as recorded by claude-mem)\n", thousands(work)));
    }
    out.push_str("\nSearch: memo search words  ·  Open one: memo show obs:12  ·  This view: memo status");
    Ok(out)
}
