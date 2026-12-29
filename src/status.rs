//! The on-screen overview. It goes to the terminal only, never into the model's context.

use crate::digest::{has_table, headline, open_work, Outcome, SAME_PROJECT};
use crate::{one_line, R};
use rusqlite::{params, Connection};

/// Claude Code truncates a hook message at 10,000 characters.
const CAP: usize = 9_500;
const WIDTH: usize = 100;

struct Entry {
    id: String,
    /// Local time as "YYYY-MM-DD HH:MM".
    at: String,
    icon: &'static str,
    title: String,
    group: String,
    read: i64,
    work: i64,
}

/// Measured on real requests: the digest costs one token per 2.4 characters. The usual "4 per token"
/// understated it by 40%. Every figure derived from this is marked "≈".
pub fn tokens(chars: i64) -> i64 {
    chars * 5 / 12
}

pub fn thousands(n: i64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub fn short(n: i64) -> String {
    match n {
        0 => "–".into(),
        1..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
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
        _ => "›",
    }
}

/// "2026-12-23 21:04" -> ("Dec 23, 2026", "9:04 PM")
fn pretty(at: &str) -> (String, String) {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let part = |a: usize, b: usize| {
        at.get(a..b)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0)
    };
    let (month, day, hour) = (part(5, 7), part(8, 10), part(11, 13));
    let date = format!(
        "{} {day}, {}",
        MONTHS.get(month.wrapping_sub(1)).unwrap_or(&"?"),
        at.get(..4).unwrap_or("")
    );
    let time = format!(
        "{}:{} {}",
        (hour + 11) % 12 + 1,
        at.get(14..16).unwrap_or("00"),
        if hour < 12 { "AM" } else { "PM" }
    );
    (date, time)
}

fn file_in(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    v.get(0)?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn home_relative(path: &str) -> String {
    let home = crate::home().to_string_lossy().into_owned();
    match path.strip_prefix(&format!("{home}/")) {
        Some(rest) => format!("~/{rest}"),
        None => path.to_string(),
    }
}

/// memo's own entries: one per request, built from what was captured after it.
fn turns(c: &Connection, project: &str, after: &str, limit: usize) -> R<Vec<Entry>> {
    let since: String = c
        .query_row(
            &format!("SELECT ts FROM events WHERE {SAME_PROJECT} AND kind='prompt' ORDER BY ts DESC LIMIT 1 OFFSET ?2"),
            params![project, limit as i64],
            |r| r.get(0),
        )
        .unwrap_or_default();
    let since = if since.as_str() < after {
        after.to_string()
    } else {
        since
    };
    let mut q = c.prepare(&format!(
        "SELECT rowid, session, strftime('%Y-%m-%d %H:%M',ts,'localtime'), kind, text FROM events
         WHERE {SAME_PROJECT} AND ts > ?2 ORDER BY session, ts, rowid"
    ))?;
    let mut rows = q.query(params![project, since])?;

    struct Turn {
        row: i64,
        session: String,
        at: String,
        prompt: String,
        outcome: Outcome,
        file: Option<String>,
        tools: usize,
        chars: i64,
        work: i64,
    }
    let finish = |t: Turn, out: &mut Vec<Entry>| {
        let decision = t.prompt.starts_with("answer: ");
        let kind = if decision {
            "decision"
        } else if t.file.is_some() {
            "change"
        } else if t.tools > 0 {
            "discovery"
        } else {
            "prompt"
        };
        let said = headline(&t.outcome.get(), 160);
        let title = if decision {
            format!("Chose: {}", t.prompt.trim_start_matches("answer: "))
        } else if said.is_empty() {
            headline(&t.prompt, 160)
        } else {
            said
        };
        out.push(Entry {
            id: format!("#e{}", t.row),
            at: t.at,
            icon: icon(kind),
            title,
            group: t
                .file
                .map(|f| home_relative(&f))
                .unwrap_or_else(|| "General".into()),
            read: tokens(t.chars),
            work: t.work,
        });
    };
    let mut out = Vec::new();
    let mut turn: Option<Turn> = None;
    while let Some(r) = rows.next()? {
        let (row, session, at, kind, text): (i64, String, String, String, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        if turn
            .as_ref()
            .is_some_and(|t| t.session != session || kind == "prompt")
        {
            finish(turn.take().unwrap(), &mut out);
        }
        match kind.as_str() {
            "prompt" => {
                turn = Some(Turn {
                    row,
                    session,
                    at,
                    chars: text.len() as i64,
                    prompt: text,
                    outcome: Outcome::default(),
                    file: None,
                    tools: 0,
                    work: 0,
                })
            }
            _ => {
                let Some(t) = turn.as_mut() else { continue };
                match kind.as_str() {
                    "reply" => {
                        t.chars += text.len() as i64;
                        t.outcome.reply(text);
                    }
                    "tool" => {
                        t.tools += 1;
                        t.outcome.tool();
                        if t.file.is_none() {
                            t.file = text
                                .strip_prefix("Edit ")
                                .or_else(|| text.strip_prefix("Write "))
                                .map(String::from);
                        }
                    }
                    "usage" => t.work += text.parse::<i64>().unwrap_or(0),
                    _ => {}
                }
            }
        }
    }
    if let Some(t) = turn {
        finish(t, &mut out);
    }
    Ok(out)
}

fn entries(c: &Connection, project: &str, limit: usize) -> R<Vec<Entry>> {
    let mut list = Vec::new();
    let mut newest_import = String::new();
    if has_table(c, "cm_observations") {
        let mut q = c.prepare(&format!(
            "SELECT id, strftime('%Y-%m-%d %H:%M',created_at,'localtime'), type, title, files_modified,
                    length(concat_ws(' ', title, subtitle, narrative, text, facts)), discovery_tokens, created_at
             FROM cm_observations WHERE {SAME_PROJECT} AND title IS NOT NULL ORDER BY created_at_epoch DESC, id DESC LIMIT ?2"
        ))?;
        let mut rows = q.query(params![project, limit as i64])?;
        while let Some(r) = rows.next()? {
            if newest_import.is_empty() {
                newest_import = r.get(7)?;
            }
            list.push(Entry {
                id: format!("#{}", r.get::<_, i64>(0)?),
                at: r.get(1)?,
                icon: icon(&r.get::<_, Option<String>>(2)?.unwrap_or_default()),
                title: r.get(3)?,
                group: r
                    .get::<_, Option<String>>(4)?
                    .and_then(|f| file_in(&f))
                    .map(|f| home_relative(&f))
                    .unwrap_or_else(|| "General".into()),
                read: tokens(r.get::<_, Option<i64>>(5)?.unwrap_or(0)),
                work: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
            });
        }
    }
    // Where claude-mem already described the work, its entry stands; memo adds what came after.
    list.extend(turns(c, project, &newest_import, limit)?);
    list.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| b.id.cmp(&a.id)));
    list.truncate(limit);
    list.reverse();
    Ok(list)
}

/// Session headlines: (local time, label, request).
fn sessions(c: &Connection, project: &str) -> R<Vec<(String, String, String)>> {
    let mut sql = format!(
        "SELECT strftime('%Y-%m-%d %H:%M',min(ts),'localtime') AS at, '#e'||min(rowid), text FROM events
         WHERE {SAME_PROJECT} AND kind='prompt' GROUP BY session"
    );
    if has_table(c, "cm_session_summaries") {
        sql.push_str(&format!(
            " UNION ALL SELECT strftime('%Y-%m-%d %H:%M',created_at,'localtime'), '#S'||id, request FROM cm_session_summaries
             WHERE id IN (SELECT id FROM cm_session_summaries WHERE {SAME_PROJECT} ORDER BY created_at_epoch DESC LIMIT 6) AND request IS NOT NULL"
        ));
    }
    let mut q = c.prepare(&format!("SELECT * FROM ({sql}) ORDER BY at DESC LIMIT 6"))?;
    let found = q.query_map(params![project], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        ))
    })?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// `loaded` is the number of characters handed to the model at session start.
pub fn build(c: &Connection, project: &str, loaded: usize) -> R<String> {
    let mut limit = 50;
    loop {
        let out = render(c, project, loaded, limit)?;
        if out.chars().count() <= CAP || limit <= 5 {
            return Ok(out);
        }
        limit -= 5;
    }
}

fn render(c: &Connection, project: &str, loaded: usize, limit: usize) -> R<String> {
    let now: String = c.query_row(
        "SELECT strftime('%Y-%m-%d %H:%M','now','localtime')",
        [],
        |r| r.get(0),
    )?;
    let (today, clock) = pretty(&now);
    let list = entries(c, project, limit)?;
    let rule = "─".repeat(WIDTH);

    let mut stored: i64 = c
        .query_row(&format!("SELECT coalesce(sum(length(text)),0) FROM events WHERE {SAME_PROJECT} AND kind IN ('prompt','reply','note')"), params![project], |r| r.get(0))?;
    let (mut observations, mut work) = (0i64, 0i64);
    if has_table(c, "cm_observations") {
        let sql = format!("SELECT count(*), sum(length(concat_ws(' ', title, subtitle, narrative, text, facts))), sum(discovery_tokens) FROM cm_observations WHERE {SAME_PROJECT}");
        let (n, chars, spent) = c.query_row(&sql, params![project], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?;
        observations = n;
        stored += chars.unwrap_or(0);
        work = spent.unwrap_or(0);
    }
    let count = |kind: &str| -> R<i64> {
        Ok(c.query_row(
            &format!("SELECT count(*) FROM events WHERE {SAME_PROJECT} AND kind=?2"),
            params![project, kind],
            |r| r.get(0),
        )?)
    };
    work += c.query_row(&format!("SELECT coalesce(sum(CAST(text AS INTEGER)),0) FROM events WHERE {SAME_PROJECT} AND kind='usage'"), params![project], |r| r.get::<_, i64>(0))?;

    let read: i64 = list.iter().map(|e| e.read).sum();
    let spent: i64 = list.iter().map(|e| e.work).sum();
    let savings = if spent > read {
        100 - read * 100 / spent
    } else {
        0
    };
    let last = list.last().map(|e| {
        let (date, time) = pretty(&e.at);
        format!("{date}, {time}")
    });

    let mut out = format!(
        "[{project}] recent context, {today} {clock}\nMemory: memo · local, no language model, never paused · last entry {}\n{rule}\n\n\
         Legend: #S session  › request  ● bugfix  ◆ feature  ↻ refactor  ✓ change  ○ discovery  ⚖ decision  ⚠ alert  ⚷ security  ⊘ sensitive\n\n\
         Column Key\n  Read: tokens to read the whole record   Work: tokens spent producing it\n\n\
         Context Index: titles, types and files are usually enough to understand past work.\n  Details: memo show 12838 · memo show S1068 · memo show e42      History: memo search words\n\n\
         Context Economics\n  Loading:          ≈{} tokens into Claude ({} entries listed here, on screen only)\n",
        last.unwrap_or_else(|| "none".into()),
        thousands(tokens(loaded as i64)),
        list.len(),
    );
    out.push_str(&format!(
        "  Work investment:  {} tokens spent on the listed entries\n",
        thousands(spent)
    ));
    if savings > 0 {
        out.push_str(&format!("  Your savings:     {savings}% fewer tokens than redoing that work (≈{} to read these entries in full)\n", thousands(read)));
    }
    out.push_str(&format!(
        "  Stored:           {} observations, {} requests, {} replies, {} tool calls (≈{} tokens of text)\n",
        thousands(observations),
        thousands(count("prompt")?),
        thousands(count("reply")?),
        thousands(count("tool")?),
        short(tokens(stored)),
    ));

    let heads = sessions(c, project)?;
    let mut day = String::new();
    let (mut group, mut shown_time) = (String::new(), String::new());
    // Sessions and entries share one timeline.
    let mut head = heads.iter().rev().peekable();
    let first = list.first().map(|e| e.at.clone()).unwrap_or_default();
    while head.peek().is_some_and(|h| h.0 < first) {
        let (at, id, request) = head.next().unwrap();
        let (date, time) = pretty(at);
        out.push_str(&format!(
            "\n{id}  {} ({date}, {time})",
            one_line(request, 70)
        ));
    }
    for e in &list {
        let (date, time) = pretty(&e.at);
        if date != day {
            out.push_str(&format!("\n\n{date}\n"));
            day = date;
            group.clear();
            shown_time.clear();
        }
        while head.peek().is_some_and(|h| h.0 <= e.at) {
            let (at, id, request) = head.next().unwrap();
            let (d, t) = pretty(at);
            out.push_str(&format!("\n{id}  {} ({d}, {t})\n", one_line(request, 70)));
            group.clear();
        }
        if e.group != group {
            out.push_str(&format!("\n{}\n", e.group));
            group = e.group.clone();
            shown_time.clear();
        }
        // A repeated time stays blank, so the eye finds where it changes.
        let t = if time == shown_time { "" } else { &time };
        out.push_str(&format!(
            "  {:<7} {:>8}  {}  {:>5} {:>6}  {}\n",
            e.id,
            t,
            e.icon,
            short(e.read),
            short(e.work),
            one_line(&e.title, 70)
        ));
        shown_time = time;
    }

    let open = open_work(c, project, None)?;
    if !open.is_empty() {
        out.push_str(&format!("\nOpen work ({})\n", open.len()));
        for l in open.iter().take(5) {
            out.push_str(&format!("  {}\n", one_line(l, WIDTH)));
        }
        if open.len() > 5 {
            out.push_str("  … all of it: memo state\n");
        }
    }
    out.push_str(&format!(
        "\n{rule}\n{} tokens of past research and decisions, for ≈{} tokens at session start.",
        short(work),
        thousands(tokens(loaded as i64))
    ));
    Ok(out)
}
