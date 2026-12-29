//! Now and then, one figure about the memory, shown to the person and never to the model.

use crate::digest::has_table;
use crate::status::{short, thousands, tokens};
use crate::R;
use rusqlite::{params, Connection, OptionalExtension};

/// Prompts between two facts are picked from this range, so they do not arrive like clockwork.
const FEWEST: i64 = 5;
const MOST: i64 = 10;
/// A fact is also due after this long, however few prompts there were.
const EVERY_SECONDS: i64 = 30 * 60;

/// Counts one prompt and returns a fact when one is due.
pub fn tick(c: &Connection) -> R<Option<String>> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS fact(id INTEGER PRIMARY KEY, prompts INTEGER, target INTEGER, shown INTEGER, next INTEGER)",
    )?;
    let range = MOST - FEWEST + 1;
    c.execute(
        "INSERT OR IGNORE INTO fact VALUES(1, 0, ?1 + abs(random() % ?2), unixepoch(), 0)",
        params![FEWEST, range],
    )?;
    c.execute("UPDATE fact SET prompts = prompts + 1", [])?;
    let due = c
        .query_row(
            "SELECT next FROM fact WHERE prompts >= target OR unixepoch() - shown >= ?1",
            [EVERY_SECONDS],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    let Some(next) = due else {
        return Ok(None);
    };
    c.execute(
        "UPDATE fact SET prompts = 0, target = ?1 + abs(random() % ?2), shown = unixepoch(), next = next + 1",
        params![FEWEST, range],
    )?;
    let all = facts(c)?;
    Ok(all
        .get(next as usize % all.len().max(1))
        .map(|f| format!("memo · {f}")))
}

/// Every fact that currently has something to say. Token figures are estimates and marked "≈".
fn facts(c: &Connection) -> R<Vec<String>> {
    let number = |sql: &str| -> R<i64> { Ok(c.query_row(sql, [], |r| r.get(0))?) };
    let mut out = Vec::new();

    let chars = number(
        "SELECT coalesce(sum(length(text)),0) FROM events WHERE kind IN ('prompt','reply','note')",
    )?;
    if chars > 0 {
        out.push(format!(
            "≈{} tokens a summarising model did not have to read: memo keeps your sessions without one",
            short(tokens(chars))
        ));
    }
    let records = number("SELECT count(*) FROM docs")?;
    if records > 0 {
        out.push(format!(
            "{} records are searchable by word, fragment and meaning",
            thousands(records)
        ));
    }
    let week = number("SELECT count(*) FROM events WHERE kind='prompt' AND ts >= strftime('%Y-%m-%dT%H:%M:%SZ','now','-7 days')")?;
    if week > 0 {
        out.push(format!(
            "{} requests stored in the last 7 days",
            thousands(week)
        ));
    }
    let busiest: Option<(String, i64)> = c
        .query_row(
            "SELECT project, count(*) FROM events WHERE kind='prompt' AND project <> '' GROUP BY project ORDER BY 2 DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((project, n)) = busiest {
        out.push(format!(
            "your busiest project is {project}, with {} requests",
            thousands(n)
        ));
    }
    if has_table(c, "cm_observations") {
        let work = number("SELECT coalesce(sum(discovery_tokens),0) FROM cm_observations")?;
        if work > 0 {
            out.push(format!(
                "≈{} tokens of earlier research are one search away instead of being redone",
                short(work)
            ));
        }
    }
    Ok(out)
}
