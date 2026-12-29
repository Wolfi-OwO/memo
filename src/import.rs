//! Copies every claude-mem table that holds rows, from a consistent snapshot. Re-runnable.

use crate::{data_dir, R};
use rusqlite::{Connection, OpenFlags};
use std::path::PathBuf;

pub fn run(c: &Connection, source: PathBuf) -> R<()> {
    let snapshot = data_dir().join(format!("snapshot-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&snapshot);
    {
        let src = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        src.busy_timeout(std::time::Duration::from_secs(30))?;
        src.execute("VACUUM INTO ?1", [snapshot.to_string_lossy()])?;
    }
    let done = copy(c, &snapshot);
    let _ = c.execute_batch("DETACH src");
    let _ = std::fs::remove_file(&snapshot);
    done
}

fn copy(c: &Connection, snapshot: &std::path::Path) -> R<()> {
    c.execute("ATTACH ?1 AS src", [snapshot.to_string_lossy()])?;
    let tables: Vec<(String, String)> = c
        .prepare("SELECT name, sql FROM src.sqlite_master WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL%' AND name NOT LIKE 'sqlite%' AND name NOT LIKE '%\\_fts%' ESCAPE '\\' ORDER BY name")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    // A recreated claude-mem database numbers its records from 1 again and would overwrite imported ones.
    let highest = |sql: &str| {
        c.query_row(sql, [], |r| r.get::<_, Option<i64>>(0))
            .ok()
            .flatten()
            .unwrap_or(0)
    };
    let (theirs, ours) = (
        highest("SELECT max(id) FROM src.observations"),
        highest("SELECT max(id) FROM cm_observations"),
    );
    if theirs < ours {
        return Err(format!("refused: the source stops at observation {theirs}, memo already holds {ours}; it is not the database that was imported").into());
    }
    for (table, _) in tables {
        let in_source: i64 =
            c.query_row(&format!("SELECT count(*) FROM src.\"{table}\""), [], |r| {
                r.get(0)
            })?;
        if in_source == 0 {
            continue;
        }
        let columns: Vec<(String, i64)> = c
            .prepare("SELECT name, pk FROM pragma_table_info(?1, 'src')")?
            .query_map([&table], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let names = columns
            .iter()
            .map(|(n, _)| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(",");
        let keys = columns
            .iter()
            .filter(|(_, pk)| *pk > 0)
            .map(|(n, _)| format!("\"{n}\""))
            .collect::<Vec<_>>();
        c.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS \"cm_{table}\" AS SELECT * FROM src.\"{table}\" WHERE 0"
        ))?;
        // Columns added by a later claude-mem version.
        for (n, _) in &columns {
            let _ = c.execute_batch(&format!("ALTER TABLE \"cm_{table}\" ADD COLUMN \"{n}\""));
        }
        if keys.is_empty() {
            c.execute_batch(&format!("DELETE FROM \"cm_{table}\""))?;
        } else {
            c.execute_batch(&format!(
                "CREATE UNIQUE INDEX IF NOT EXISTS \"cm_{table}_key\" ON \"cm_{table}\"({})",
                keys.join(",")
            ))?;
        }
        c.execute_batch(&format!(
            "INSERT OR REPLACE INTO \"cm_{table}\"({names}) SELECT {names} FROM src.\"{table}\""
        ))?;
        let kept: i64 = c.query_row(&format!("SELECT count(*) FROM \"cm_{table}\""), [], |r| {
            r.get(0)
        })?;
        println!("{table}: source {in_source}, stored {kept}");
    }
    index(c)
}

fn index(c: &Connection) -> R<()> {
    let exists = |t: &str| {
        c.query_row("SELECT 1 FROM sqlite_master WHERE name = ?1", [t], |_| {
            Ok(())
        })
        .is_ok()
    };
    c.execute_batch("BEGIN IMMEDIATE")?;
    crate::search::reindex(c)?;
    for table in ["cm_observations", "cm_session_summaries"] {
        if exists(table) {
            c.execute_batch(&format!(
                "CREATE INDEX IF NOT EXISTS {table}_recent ON {table}(created_at_epoch)"
            ))?;
        }
    }
    c.execute_batch("COMMIT")?;
    Ok(())
}
