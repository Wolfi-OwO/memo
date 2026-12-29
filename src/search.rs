//! Three rankings merged into one: exact words, parts of words, and meaning.

use crate::{data_dir, one_line, R};
use model2vec_rs::model::StaticModel;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};

/// Name of the folder under `models/`; vectors remember it, so changing it re-embeds everything.
const MODEL: &str = match option_env!("MEMO_MODEL") {
    Some(m) => m,
    None => "potion-base-8M",
};
/// Long records are cut here before embedding: the start carries the subject.
const EMBED_CHARS: usize = 2000;
const POOL: usize = 60;
const IN_PROJECT: &str = "(?2 IS NULL OR d.project = ?2 OR d.project LIKE ?2 || '/%')";

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    All,
    Words,
    Vector,
}

/// The documents table and its two indexes. Triggers keep the indexes current.
pub const SCHEMA: &str = "
CREATE TABLE docs(id INTEGER PRIMARY KEY, ref TEXT UNIQUE, project TEXT, date TEXT, title TEXT, body TEXT);
CREATE VIRTUAL TABLE words USING fts5(title, body, content=docs, content_rowid=id, tokenize='porter unicode61 remove_diacritics 2', prefix='3 4');
CREATE VIRTUAL TABLE parts USING fts5(title, body, content=docs, content_rowid=id, tokenize='trigram remove_diacritics 1');
CREATE TABLE vectors(id INTEGER PRIMARY KEY, model TEXT, v BLOB);
CREATE TABLE vocab(term TEXT PRIMARY KEY, n INTEGER) WITHOUT ROWID;
CREATE TRIGGER docs_added AFTER INSERT ON docs BEGIN
  INSERT INTO words(rowid, title, body) VALUES(new.id, new.title, new.body);
  INSERT INTO parts(rowid, title, body) VALUES(new.id, new.title, new.body);
END;
CREATE TRIGGER docs_removed AFTER DELETE ON docs BEGIN
  INSERT INTO words(words, rowid, title, body) VALUES('delete', old.id, old.title, old.body);
  INSERT INTO parts(parts, rowid, title, body) VALUES('delete', old.id, old.title, old.body);
  DELETE FROM vectors WHERE id = old.id;
END;";

pub fn add(
    c: &Connection,
    reference: &str,
    project: &str,
    date: &str,
    title: &str,
    body: &str,
) -> R<()> {
    c.prepare_cached(
        "INSERT OR IGNORE INTO docs(ref, project, date, title, body) VALUES(?1,?2,?3,?4,?5)",
    )?
    .execute(params![reference, project, date, title, body])?;
    Ok(())
}

/// Rebuilds the documents from the stored records, imported and captured.
pub fn reindex(c: &Connection) -> R<()> {
    let exists = |t: &str| {
        c.query_row("SELECT 1 FROM sqlite_master WHERE name = ?1", [t], |_| {
            Ok(())
        })
        .is_ok()
    };
    // Unchanged records keep their vectors: only rows whose text differs are replaced.
    c.execute_batch("CREATE TEMP TABLE IF NOT EXISTS fresh(ref TEXT PRIMARY KEY, project TEXT, date TEXT, title TEXT, body TEXT); DELETE FROM fresh;")?;
    for (table, sql) in [
        ("cm_observations", "SELECT 'obs:'||id, project, substr(created_at,1,10), coalesce(title,''), concat_ws(' ', subtitle, narrative, text, facts, concepts, files_read, files_modified) FROM cm_observations"),
        ("cm_session_summaries", "SELECT 'sum:'||id, project, substr(created_at,1,10), coalesce(request,''), concat_ws(' ', investigated, learned, completed, next_steps, notes) FROM cm_session_summaries"),
        ("cm_user_prompts", "SELECT 'prompt:'||id, coalesce((SELECT project FROM cm_sdk_sessions s WHERE s.id = t.session_db_id), ''), substr(created_at,1,10), '', coalesce(prompt_text,'') FROM cm_user_prompts t"),
        ("events", "SELECT 'event:'||uuid, project, substr(ts,1,10), '', text FROM events WHERE kind IN ('prompt','reply','note')"),
    ] {
        if exists(table) {
            c.execute_batch(&format!("INSERT OR REPLACE INTO fresh {sql}"))?;
        }
    }
    c.execute_batch(
        "DELETE FROM docs WHERE NOT EXISTS (SELECT 1 FROM fresh f WHERE f.ref = docs.ref AND f.title IS docs.title AND f.body IS docs.body AND f.project IS docs.project);
         INSERT OR IGNORE INTO docs(ref, project, date, title, body) SELECT ref, project, date, title, body FROM fresh;
         DROP TABLE fresh;
         -- Words as written (not stemmed), for spelling correction.
         CREATE VIRTUAL TABLE temp.plain USING fts5(title, body, content='', tokenize='unicode61');
         INSERT INTO temp.plain(rowid, title, body) SELECT id, title, body FROM docs;
         CREATE VIRTUAL TABLE temp.plain_terms USING fts5vocab('temp', 'plain', 'row');
         DELETE FROM vocab;
         INSERT INTO vocab SELECT term, doc FROM temp.plain_terms WHERE length(term) BETWEEN 3 AND 24 AND term NOT GLOB '*[0-9]*' AND doc > 1;
         DROP TABLE temp.plain_terms;
         DROP TABLE temp.plain;",
    )?;
    Ok(())
}

fn load_model() -> Option<StaticModel> {
    let dir = data_dir().join("models").join(MODEL);
    if !dir.join("model.safetensors").exists() {
        return None;
    }
    StaticModel::from_pretrained(dir, None, Some(true), None).ok()
}

fn quantize(v: &[f32]) -> Vec<u8> {
    v.iter()
        .map(|x| (x * 127.0).round().clamp(-127.0, 127.0) as i8 as u8)
        .collect()
}

/// Embeds what has no vector yet. Done here, not in the hooks, so capture stays instant.
pub fn embed_missing(c: &Connection, model: &StaticModel) -> R<usize> {
    let mut q = c.prepare("SELECT d.id, d.title || ' ' || substr(d.body, 1, ?2) FROM docs d LEFT JOIN vectors v ON v.id = d.id AND v.model = ?1 WHERE v.id IS NULL")?;
    let todo: Vec<(i64, String)> = q
        .query_map(params![MODEL, EMBED_CHARS as i64], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    if todo.is_empty() {
        return Ok(0);
    }
    let tx = c.unchecked_transaction()?;
    for chunk in todo.chunks(512) {
        let texts: Vec<String> = chunk.iter().map(|(_, t)| t.clone()).collect();
        for ((id, _), v) in chunk.iter().zip(model.encode(&texts)) {
            tx.prepare_cached("INSERT OR REPLACE INTO vectors VALUES(?1,?2,?3)")?
                .execute(params![id, MODEL, quantize(&v)])?;
        }
    }
    tx.commit()?;
    Ok(todo.len())
}

fn terms(query: &str) -> Vec<String> {
    query
        .split(|ch: char| {
            !(ch.is_alphanumeric() || ch == '_' || ch == '-' || ch == '.' || ch == '/')
        })
        .map(|w| w.trim_matches(['.', '-', '/']).to_lowercase())
        .filter(|w| w.chars().count() > 1)
        .collect()
}

/// Edits between two words, counting a swap of neighbouring letters as one.
fn distance(a: &[char], b: &[char]) -> usize {
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in 0..=a.len() {
        for j in 0..=b.len() {
            rows[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                let same = usize::from(a[i - 1] != b[j - 1]);
                let mut best = (rows[i - 1][j] + 1)
                    .min(rows[i][j - 1] + 1)
                    .min(rows[i - 1][j - 1] + same);
                if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                    best = best.min(rows[i - 2][j - 2] + 1);
                }
                best
            };
        }
    }
    rows[a.len()][b.len()]
}

/// A word the embedding model knows is spelled right, even if nothing stored uses it.
fn real_word(word: &str) -> bool {
    std::fs::read(data_dir().join("models").join(MODEL).join("tokenizer.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .is_some_and(|t| t["model"]["vocab"].get(word).is_some())
}

/// The most used known word close to a word that occurs nowhere. None if the word is fine as it is.
fn correct(c: &Connection, word: &str) -> R<Option<String>> {
    let w: Vec<char> = word.chars().collect();
    if w.len() < 4 || !w.iter().all(|c| c.is_alphabetic()) {
        return Ok(None);
    }
    // Known, or the beginning of something known.
    if c.query_row(
        "SELECT 1 FROM parts WHERE parts MATCH ?1 LIMIT 1",
        [quoted(word)],
        |_| Ok(()),
    )
    .is_ok()
    {
        return Ok(None);
    }
    if real_word(word) {
        return Ok(None);
    }
    let allowed = if w.len() > 6 { 2 } else { 1 };
    // Typos rarely hit the first letter, and that keeps the list to scan short.
    let mut q = c.prepare("SELECT term, n FROM vocab WHERE term >= ?1 AND term < ?2 AND length(term) BETWEEN ?3 AND ?4")?;
    let next = char::from_u32(w[0] as u32 + 1).unwrap_or(w[0]);
    let mut rows = q.query(params![
        w[0].to_string(),
        next.to_string(),
        (w.len() - allowed) as i64,
        (w.len() + allowed) as i64
    ])?;
    let mut best: Option<(usize, i64, String)> = None;
    while let Some(r) = rows.next()? {
        let (term, n): (String, i64) = (r.get(0)?, r.get(1)?);
        let d = distance(&w, &term.chars().collect::<Vec<_>>());
        if d <= allowed
            && best
                .as_ref()
                .is_none_or(|b| d < b.0 || (d == b.0 && n > b.1))
        {
            best = Some((d, n, term));
        }
    }
    Ok(best.map(|b| b.2))
}

fn quoted(w: &str) -> String {
    format!("\"{}\"", w.replace('"', "\"\""))
}

fn matches(c: &Connection, table: &str, expr: &str, project: Option<&str>) -> R<Vec<i64>> {
    // A title hit says more about a record than a hit somewhere in its text.
    let sql = format!(
        "SELECT d.id FROM {table} JOIN docs d ON d.id = {table}.rowid
         WHERE {table} MATCH ?1 AND {IN_PROJECT} ORDER BY bm25({table}, 4.0, 1.0) LIMIT {POOL}"
    );
    let mut q = c.prepare(&sql)?;
    let found = q.query_map(params![expr, project], |r| r.get(0))?;
    Ok(found.collect::<Result<_, _>>()?)
}

/// Records with all words first, then records with some of them.
fn by_words(c: &Connection, terms: &[String], project: Option<&str>) -> R<Vec<i64>> {
    let each: Vec<String> = terms.iter().map(|w| format!("{}*", quoted(w))).collect();
    let mut out = matches(c, "words", &each.join(" AND "), project)?;
    if out.len() < POOL && each.len() > 1 {
        let seen: HashSet<i64> = out.iter().copied().collect();
        out.extend(
            matches(c, "words", &each.join(" OR "), project)?
                .into_iter()
                .filter(|i| !seen.contains(i)),
        );
    }
    Ok(out)
}

/// Substring matches: fragments of identifiers, file names and compounds.
fn by_parts(c: &Connection, terms: &[String], project: Option<&str>) -> R<Vec<i64>> {
    let each: Vec<String> = terms
        .iter()
        .filter(|w| w.chars().count() >= 3)
        .map(|w| quoted(w))
        .collect();
    if each.is_empty() {
        return Ok(Vec::new());
    }
    matches(c, "parts", &each.join(" OR "), project)
}

fn by_meaning(
    c: &Connection,
    model: &StaticModel,
    query: &str,
    project: Option<&str>,
) -> R<Vec<i64>> {
    let wanted: Vec<i8> = quantize(&model.encode_single(query))
        .into_iter()
        .map(|b| b as i8)
        .collect();
    // Without a project filter the documents table is not needed, and it is the large one.
    let sql = match project {
        Some(_) => format!("SELECT v.id, v.v FROM vectors v JOIN docs d ON d.id = v.id WHERE v.model = ?1 AND {IN_PROJECT}"),
        None => "SELECT id, v FROM vectors WHERE model = ?1 AND ?2 IS NULL".into(),
    };
    let mut q = c.prepare(&sql)?;
    let mut rows = q.query(params![MODEL, project])?;
    // A plain scan: a few milliseconds for tens of thousands of records, and exact.
    let mut scored: Vec<(i32, i64)> = Vec::new();
    while let Some(r) = rows.next()? {
        let v = r.get_ref(1)?.as_blob()?;
        let score = v
            .iter()
            .zip(&wanted)
            .map(|(a, b)| (*a as i8) as i32 * *b as i32)
            .sum();
        scored.push((score, r.get(0)?));
    }
    scored.sort_unstable_by(|a, b| b.cmp(a));
    Ok(scored.into_iter().take(POOL).map(|(_, id)| id).collect())
}

pub struct Hit {
    pub reference: String,
    pub date: String,
    pub project: String,
    pub text: String,
}

/// A window of the record around the first query word, or its beginning.
fn excerpt(title: &str, body: &str, terms: &[String]) -> String {
    if !title.is_empty() {
        return one_line(title, 200);
    }
    let lower = body.to_lowercase();
    let at = terms
        .iter()
        .filter_map(|w| lower.find(w.as_str()))
        .min()
        .unwrap_or(0);
    let mut start = at.saturating_sub(60).min(body.len());
    while !body.is_char_boundary(start) {
        start -= 1;
    }
    one_line(&body[start..], 200)
}

pub fn run(
    c: &Connection,
    query: &str,
    project: Option<&str>,
    mode: Mode,
    limit: usize,
) -> R<Vec<Hit>> {
    let mut terms = terms(query);
    for t in terms.iter_mut() {
        if let Some(right) = correct(c, t)? {
            eprintln!("memo: searching for '{right}' instead of '{t}'");
            *t = right;
        }
    }
    // Meaning search gets the words as typed, so a wrong correction cannot steer it too.
    let mut rankings: Vec<(f64, Vec<i64>)> = Vec::new();
    if mode != Mode::Vector && !terms.is_empty() {
        rankings.push((1.0, by_words(c, &terms, project)?));
        rankings.push((0.6, by_parts(c, &terms, project)?));
    }
    if mode != Mode::Words {
        match load_model() {
            Some(model) => {
                embed_missing(c, &model)?;
                rankings.push((1.0, by_meaning(c, &model, query, project)?));
            }
            None => eprintln!(
                "memo: no embedding model in {}, searching words only",
                data_dir().join("models").join(MODEL).display()
            ),
        }
    }
    // Reciprocal rank fusion: positions are comparable between rankings, raw scores are not.
    let mut score: HashMap<i64, f64> = HashMap::new();
    for (weight, ids) in &rankings {
        for (rank, id) in ids.iter().enumerate() {
            *score.entry(*id).or_default() += weight / (20.0 + rank as f64);
        }
    }
    let mut ordered: Vec<(i64, f64)> = score.into_iter().collect();
    ordered.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));

    let mut get = c.prepare("SELECT ref, date, project, title, body FROM docs WHERE id = ?1")?;
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    for (id, _) in ordered {
        if hits.len() == limit {
            break;
        }
        let (reference, date, project, title, body): (String, String, String, String, String) = get
            .query_row([id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
        // The same prompt is often stored twice, once imported and once captured.
        if seen.insert(format!(
            "{title}|{}",
            body.chars().take(200).collect::<String>()
        )) {
            hits.push(Hit {
                text: excerpt(&title, &body, &terms),
                reference,
                date,
                project,
            });
        }
    }
    Ok(hits)
}
