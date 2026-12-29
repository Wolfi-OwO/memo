//! Runs the real binary against a throwaway MEMO_DIR, fed the way the hooks feed it.

use rusqlite::Connection;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

struct Memo {
    root: PathBuf,
}

impl Memo {
    fn new(name: &str) -> Memo {
        let root = std::env::temp_dir().join(format!("memo-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("proj/.git")).unwrap();
        // Only the vocabulary: without model weights search uses words, which keeps tests offline.
        let model = root.join("data/models/potion-base-8M");
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(
            model.join("tokenizer.json"),
            r#"{"model":{"vocab":{"heron":1}}}"#,
        )
        .unwrap();
        Memo { root }
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_memo"))
            .args(args)
            .env("MEMO_DIR", self.root.join("data"))
            .env("HOME", &self.root)
            .current_dir(self.root.join("proj"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // A command that reads no input may exit before this is written.
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn out(&self, args: &[&str]) -> String {
        String::from_utf8(self.run(args, "").stdout).unwrap()
    }

    /// Each step is (kind, text); "tool" stands for a tool call.
    fn capture(&self, session: &str, steps: &[(&str, &str)]) {
        let path = self.root.join(format!("{session}.jsonl"));
        let cwd = self.root.join("proj");
        let lines: String = steps
            .iter()
            .enumerate()
            .map(|(i, (kind, text))| {
                let (role, content) = match *kind {
                    "prompt" => ("user", serde_json::json!(text)),
                    "reply" => ("assistant", serde_json::json!([{"type": "text", "text": text}])),
                    _ => ("assistant", serde_json::json!([{"type": "tool_use", "name": "Bash", "input": {"command": text}}])),
                };
                let line = serde_json::json!({"type": role, "uuid": format!("{session}-{i}"), "sessionId": session, "cwd": cwd,
                    "timestamp": format!("2026-01-01T10:{:02}:00Z", i), "message": {"content": content}});
                format!("{line}\n")
            })
            .collect();
        std::fs::write(&path, lines).unwrap();
        let hook = serde_json::json!({"transcript_path": path, "session_id": session, "cwd": cwd})
            .to_string();
        let done = self.run(&["capture"], &hook);
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
    }

    fn count(&self, sql: &str) -> i64 {
        Connection::open(self.root.join("data/memo.db"))
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}

impl Drop for Memo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn summary_names_the_request_and_its_outcome() {
    let memo = Memo::new("digest");
    memo.capture(
        "s1",
        &[
            ("prompt", "Fix the login page"),
            (
                "reply",
                "I will look at the form first and then change it, which may take a while.",
            ),
            ("tool", "cat login.html"),
            (
                "reply",
                "The **login page** works again. The button was outside the form.",
            ),
            ("prompt", "COntinue!"),
            ("reply", "Nothing changed."),
        ],
    );
    let digest = memo.out(&["digest"]);
    assert!(digest.contains("asked: Fix the login page | result: The login page works again. The button was outside the form."), "{digest}");
    assert!(digest.len() <= 4800);
    assert_eq!(digest, memo.out(&["digest"]));
}

#[test]
fn a_session_of_only_go_ahead_prompts_keeps_one() {
    let memo = Memo::new("filler");
    memo.capture(
        "s1",
        &[("prompt", "continue"), ("reply", "Done with the rest.")],
    );
    assert!(memo
        .out(&["digest"])
        .contains("asked: continue | result: Done with the rest."));
}

#[test]
fn capture_is_repeatable_and_keeps_messages_that_start_with_a_paste() {
    let memo = Memo::new("capture");
    let steps = [
        (
            "prompt",
            "<pasted_content id=\"a\">\nerror log\n</pasted_content id=\"a\">\nwhy does this fail?",
        ),
        ("reply", "A port clash."),
    ];
    memo.capture("s1", &steps);
    memo.capture("s1", &steps);
    assert_eq!(memo.count("SELECT count(*) FROM events"), 2);
    assert!(
        memo.out(&["digest"])
            .contains("asked: why does this fail? |"),
        "{}",
        memo.out(&["digest"])
    );
}

#[test]
fn an_open_request_keeps_the_earlier_result() {
    let memo = Memo::new("open");
    memo.capture(
        "s1",
        &[
            ("prompt", "Open the pull request"),
            ("reply", "It is open as a draft."),
            ("prompt", "What do I tell the reviewer?"),
            ("reply", "Let me look."),
            ("tool", "ls"),
        ],
    );
    let digest = memo.out(&["digest"]);
    assert!(digest.contains("asked: What do I tell the reviewer? | result: no final reply yet; before that: It is open as a draft."), "{digest}");
}

#[test]
fn a_session_is_woken_once_per_message() {
    let memo = Memo::new("resume");
    let hook = r#"{"session_id":"s1"}"#;
    let woken = || memo.run(&["resume"], hook).status.code() == Some(2);
    assert!(!woken(), "nothing was asked yet");
    memo.capture("s1", &[("prompt", "Build the page")]);
    assert!(woken());
    assert!(!woken(), "a second compaction must not wake it again");
    memo.capture(
        "s1",
        &[
            ("prompt", "Build the page"),
            ("reply", "Started."),
            ("prompt", "Add a footer"),
        ],
    );
    assert!(woken());
}

#[test]
fn spelling_is_corrected_but_real_words_are_kept() {
    let memo = Memo::new("spelling");
    memo.capture(
        "s1",
        &[
            (
                "prompt",
                "the scan reported a positive match for the hero image",
            ),
            ("reply", "A false positive on the hero image."),
        ],
    );
    assert!(memo.run(&["reindex"], "").status.success());
    let typo = memo.run(&["search", "--words", "positve"], "");
    assert!(String::from_utf8_lossy(&typo.stderr).contains("'positive' instead of 'positve'"));
    assert!(!typo.stdout.is_empty());
    let real = memo.run(&["search", "--words", "heron"], "");
    assert!(!String::from_utf8_lossy(&real.stderr).contains("instead of"));
}

#[test]
fn import_refuses_a_source_that_is_behind() {
    let memo = Memo::new("import");
    let source = |name: &str, ids: &[i64]| {
        let path = memo.root.join(name);
        let c = Connection::open(&path).unwrap();
        c.execute_batch("CREATE TABLE observations(id INTEGER PRIMARY KEY, project TEXT, created_at TEXT, created_at_epoch INTEGER, title TEXT, subtitle TEXT, narrative TEXT, text TEXT, facts TEXT, concepts TEXT, files_read TEXT, files_modified TEXT)").unwrap();
        for id in ids {
            c.execute("INSERT INTO observations(id, project, created_at, title) VALUES(?1, 'proj', '2026-01-01', 'kept')", [id]).unwrap();
        }
        path.to_string_lossy().into_owned()
    };
    let full = source("full.db", &[1, 2, 3]);
    let first = memo.run(&["import", &full], "");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let behind = source("behind.db", &[1]);
    assert!(!memo.run(&["import", &behind], "").status.success());
    assert_eq!(memo.count("SELECT count(*) FROM cm_observations"), 3);
}

#[test]
fn a_fact_comes_within_ten_prompts_and_not_on_the_first() {
    let memo = Memo::new("fact");
    memo.capture(
        "s1",
        &[
            ("prompt", "why is the upload slow"),
            ("reply", "the proxy limits it"),
        ],
    );
    let shown: Vec<String> = (0..10).map(|_| memo.out(&["fact"])).collect();
    assert_eq!(shown[0], "");
    let first = shown.iter().position(|s| !s.is_empty()).unwrap();
    assert!((4..10).contains(&first), "prompt {first}");
    assert!(shown[first].contains("systemMessage") && shown[first].contains("memo · "));
}
