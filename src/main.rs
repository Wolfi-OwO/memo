//! Session memory for Claude Code without a language model: hooks store what happened, a digest replays it.

/// println! panics when the reader closes the pipe early (`memo search … | head`).
macro_rules! out {
    ($($a:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($a)*);
    }};
}

mod capture;
mod digest;
mod fact;
mod import;
mod search;
mod status;

use rusqlite::{params, Connection};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

pub type R<T> = Result<T, Box<dyn std::error::Error>>;

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("MEMO_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share/memo"))
}

pub fn open() -> R<Connection> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = data_dir();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let path = dir.join("memo.db");
    // Created by hand first so the file is never readable by others, not even briefly.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)?;
    let c = Connection::open(path)?;
    c.busy_timeout(std::time::Duration::from_secs(10))?;
    // Switching to WAL needs a write lock, so only do it once.
    let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if mode != "wal" {
        c.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    }
    c.execute_batch("PRAGMA synchronous=NORMAL;")?;
    let v: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v < 1 {
        c.execute_batch(
            "BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS events(uuid TEXT PRIMARY KEY, session TEXT, project TEXT, ts TEXT, kind TEXT, text TEXT);
             CREATE INDEX IF NOT EXISTS events_recent ON events(project, ts);
             CREATE INDEX IF NOT EXISTS events_session ON events(session, kind, ts);
             CREATE TABLE IF NOT EXISTS offsets(path TEXT PRIMARY KEY, pos INTEGER);
             CREATE TABLE IF NOT EXISTS state(id INTEGER PRIMARY KEY, project TEXT, list_name TEXT, fields TEXT, ts INTEGER);
             CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(ref UNINDEXED, project UNINDEXED, date UNINDEXED, body);
             PRAGMA user_version=1;
             COMMIT;",
        )?;
    }
    if v < 2 {
        c.execute_batch("BEGIN IMMEDIATE")?;
        // Another process may have upgraded while this one waited for the lock.
        if c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? < 2 {
            c.execute_batch(search::SCHEMA)?;
            search::reindex(&c)?;
            c.execute_batch("DROP TABLE IF EXISTS search; PRAGMA user_version=2;")?;
        }
        c.execute_batch("COMMIT")?;
        // The old index left free pages behind. Best effort: another open session may block it.
        let _ = c.execute_batch("VACUUM");
    }
    if v == 2 {
        c.execute_batch("BEGIN IMMEDIATE; CREATE TABLE IF NOT EXISTS vocab(term TEXT PRIMARY KEY, n INTEGER) WITHOUT ROWID;")?;
        search::reindex(&c)?;
        c.execute_batch("COMMIT")?;
        let _ = c.execute_batch("VACUUM");
    }
    if v < 3 {
        c.execute_batch("PRAGMA user_version=3")?;
    }
    Ok(c)
}

/// Repository name for a directory; a linked worktree counts as its main checkout.
pub fn project_of(cwd: &str) -> String {
    let mut d = Some(Path::new(cwd));
    while let Some(p) = d {
        let git = p.join(".git");
        if git.is_dir() {
            return name(p);
        }
        if let Ok(s) = std::fs::read_to_string(&git) {
            if let Some(main) = s
                .trim()
                .strip_prefix("gitdir: ")
                .and_then(|g| g.split_once("/.git/worktrees/"))
            {
                return name(Path::new(main.0));
            }
            return name(p);
        }
        d = p.parent();
    }
    name(Path::new(cwd))
}

fn name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn here() -> String {
    project_of(
        &std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy(),
    )
}

fn hook_input() -> serde_json::Value {
    let mut s = String::new();
    // Run by hand there is no hook input, and waiting for one would look like a hang.
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin().read_to_string(&mut s);
    }
    serde_json::from_str(&s).unwrap_or_default()
}

fn find(c: &Connection, args: &[String]) -> R<()> {
    let (mut project, mut tools, mut mode, mut words) =
        (None, false, search::Mode::All, Vec::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-p" => project = it.next().cloned(),
            "--tools" => tools = true,
            "--words" => mode = search::Mode::Words,
            "--meaning" => mode = search::Mode::Vector,
            w => words.push(w.to_string()),
        }
    }
    if words.is_empty() {
        return Err("usage: memo search [-p project] [--words|--meaning|--tools] words".into());
    }
    if tools {
        return find_tools(c, &words.join(" "));
    }
    for h in search::run(c, &words.join(" "), project.as_deref(), mode, 15)? {
        out!("{} {} {} {}", h.reference, h.date, h.project, h.text);
    }
    Ok(())
}

/// Raw tool traffic is large and unindexed on purpose: a plain scan, only when asked.
fn find_tools(c: &Connection, words: &str) -> R<()> {
    let like = format!("%{words}%");
    for (table, sql) in [
        ("tool", "SELECT id, project, substr(created_at,1,10), tool_name||' '||substr(coalesce(tool_input,''),1,160) FROM cm_tool_uses WHERE (tool_input LIKE ?1 OR tool_response LIKE ?1) ORDER BY id DESC LIMIT 20"),
        ("event", "SELECT uuid, project, substr(ts,1,10), substr(text,1,200) FROM events WHERE kind='tool' AND text LIKE ?1 ORDER BY ts DESC LIMIT 20"),
    ] {
        let Ok(mut q) = c.prepare(sql) else { continue };
        let mut rows = q.query(params![like])?;
        while let Some(r) = rows.next()? {
            let id: rusqlite::types::Value = r.get(0)?;
            let id = match id {
                rusqlite::types::Value::Integer(i) => i.to_string(),
                rusqlite::types::Value::Text(t) => t,
                _ => String::new(),
            };
            out!("{table}:{id} {} {} {}", r.get::<_, String>(2)?, r.get::<_, String>(1)?, one_line(&r.get::<_, String>(3)?, 160));
        }
    }
    Ok(())
}

fn show(c: &Connection, id: &str) -> R<()> {
    // The overview's own numbering: #12838, #S1068, #e42.
    let id = id.trim_start_matches('#');
    if let Some(row) = id.strip_prefix('e').and_then(|n| n.parse::<i64>().ok()) {
        return show_turn(c, row);
    }
    let (kind, n) = match id.split_once(':') {
        Some(pair) => pair,
        None => match id.strip_prefix('S') {
            Some(n) => ("sum", n),
            None => ("obs", id),
        },
    };
    let (table, key) = match kind {
        "obs" => ("cm_observations", "id"),
        "sum" => ("cm_session_summaries", "id"),
        "prompt" => ("cm_user_prompts", "id"),
        "tool" => ("cm_tool_uses", "id"),
        "event" => ("events", "uuid"),
        _ => return Err("unknown kind".into()),
    };
    let mut q = c.prepare(&format!("SELECT * FROM {table} WHERE {key} = ?1"))?;
    let cols: Vec<String> = q.column_names().map(str::to_string).collect();
    let mut rows = q.query(params![n])?;
    while let Some(r) = rows.next()? {
        for (i, col) in cols.iter().enumerate() {
            match r.get::<_, rusqlite::types::Value>(i)? {
                rusqlite::types::Value::Text(t) if !t.is_empty() => out!("{col}: {t}"),
                rusqlite::types::Value::Integer(v) => out!("{col}: {v}"),
                _ => {}
            }
        }
    }
    Ok(())
}

/// A captured request with everything that followed it, up to the next one.
fn show_turn(c: &Connection, row: i64) -> R<()> {
    let mut q = c.prepare(
        "SELECT kind, text, rowid FROM events
         WHERE session = (SELECT session FROM events WHERE rowid = ?1) AND ts >= (SELECT ts FROM events WHERE rowid = ?1) AND kind != 'usage'
         ORDER BY ts, rowid",
    )?;
    let mut rows = q.query(params![row])?;
    while let Some(r) = rows.next()? {
        let kind: String = r.get(0)?;
        if kind == "prompt" && r.get::<_, i64>(2)? != row {
            break;
        }
        out!("{kind}: {}", r.get::<_, String>(1)?);
    }
    Ok(())
}

pub fn one_line(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

/// `memo state <list> key=value …` appends; without pairs it prints the open entries.
fn state(c: &Connection, args: &[String]) -> R<()> {
    let project = here();
    if args.len() < 2 {
        for line in digest::open_work(c, &project, args.first().map(String::as_str))? {
            out!("{line}");
        }
        return Ok(());
    }
    let mut map = serde_json::Map::new();
    for kv in &args[1..] {
        let (k, v) = kv.split_once('=').ok_or("expected key=value")?;
        map.insert(k.into(), v.into());
    }
    c.execute(
        "INSERT INTO state(project, list_name, fields, ts) VALUES(?1,?2,?3,unixepoch()*1000)",
        params![project, args[0], serde_json::Value::Object(map).to_string()],
    )?;
    Ok(())
}

const RESUME: &str = "Automatic notice after compaction: the user has a standing instruction that work carries on by itself after a compaction. \
If any requested work is still unfinished, do it now. Stop if everything is finished, or a question or approval you asked for is still unanswered. \
This notice approves no risky or irreversible action.";

/// At most one wake per message of the user. A wake can fill the context enough to compact
/// again, and without this limit the two feed each other for as long as the session is open.
fn resume(c: &Connection, hook: &serde_json::Value) -> R<bool> {
    let Some(session) = hook["session_id"].as_str() else {
        return Ok(false);
    };
    c.execute_batch("CREATE TABLE IF NOT EXISTS resumed(session TEXT PRIMARY KEY, prompt TEXT)")?;
    let changed = c.execute(
        "INSERT INTO resumed SELECT ?1, uuid FROM events WHERE session = ?1 AND kind = 'prompt' ORDER BY ts DESC, rowid DESC LIMIT 1
         ON CONFLICT(session) DO UPDATE SET prompt = excluded.prompt WHERE prompt IS NOT excluded.prompt",
        [session],
    )?;
    Ok(changed == 1)
}

fn run(args: &[String]) -> R<()> {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("capture") => capture::run(&mut open()?, &hook_input()),
        Some("digest") => {
            // Only a hook sends input. A script with an open pipe would otherwise wait forever.
            let input = if rest.iter().any(|a| a == "--hook") {
                hook_input()
            } else {
                Default::default()
            };
            // Injection stays off until `memo on`, so it never doubles another memory plugin.
            if rest.iter().any(|a| a == "--hook") && !data_dir().join("inject").exists() {
                return Ok(());
            }
            let cwd = input["cwd"].as_str().map(project_of).unwrap_or_else(here);
            let c = open()?;
            let text = digest::build(&c, &cwd)?;
            if rest.iter().any(|a| a == "--hook") {
                // Two channels: the overview is for the person, only the short text reaches the model.
                let message = status::build(&c, &cwd, text.len())?;
                print!(
                    "{}",
                    serde_json::json!({
                        "systemMessage": message,
                        "hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": text},
                    })
                );
            } else {
                print!("{text}");
            }
            Ok(())
        }
        Some("fact") => {
            // A prompt hook: plain output would reach the model, `systemMessage` only the screen.
            if let Some(line) = fact::tick(&open()?)? {
                print!("{}", serde_json::json!({ "systemMessage": line }));
            }
            Ok(())
        }
        Some("resume") => {
            // Runs after a compaction as an asyncRewake hook: exit code 2 wakes the session.
            if resume(&open()?, &hook_input())? {
                std::thread::sleep(std::time::Duration::from_secs(3));
                eprint!("{RESUME}");
                std::process::exit(2);
            }
            Ok(())
        }
        Some("status") => {
            let c = open()?;
            let project = here();
            let loaded = digest::build(&c, &project)?.len();
            out!("{}", status::build(&c, &project, loaded)?);
            Ok(())
        }
        Some("import") => import::run(
            &open()?,
            rest.first()
                .map(PathBuf::from)
                .unwrap_or_else(|| home().join(".claude-mem/claude-mem.db")),
        ),
        Some("search") => find(&open()?, rest),
        Some("reindex") => {
            let c = open()?;
            let tx = c.unchecked_transaction()?;
            search::reindex(&tx)?;
            tx.commit()?;
            Ok(())
        }
        Some("show") => show(&open()?, rest.first().ok_or("missing id")?),
        Some("state") => state(&open()?, rest),
        Some("note") => {
            let c = open()?;
            let text = rest.join(" ");
            c.execute(
                "INSERT INTO events VALUES('note-'||lower(hex(randomblob(8))), 'manual', ?1, strftime('%Y-%m-%dT%H:%M:%fZ'), 'note', ?2)",
                params![here(), text],
            )?;
            let (id, date): (String, String) = c.query_row(
                "SELECT uuid, substr(ts,1,10) FROM events WHERE rowid = last_insert_rowid()",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            search::add(&c, &format!("event:{id}"), &here(), &date, "", &text)?;
            Ok(())
        }
        Some("on") => Ok(std::fs::write(data_dir().join("inject"), "")?),
        Some("off") => Ok(std::fs::remove_file(data_dir().join("inject"))?),
        _ => Err(
            "memo capture|digest|status|fact|import|reindex|search|show|state|note|on|off".into(),
        ),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("memo: {e}");
        // A failing hook must never disturb the session.
        if !matches!(
            args.first().map(String::as_str),
            Some("capture" | "digest" | "fact")
        ) {
            std::process::exit(1);
        }
    }
}
