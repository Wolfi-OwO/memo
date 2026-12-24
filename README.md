# memo

Session memory for Claude Code that uses no language model, so it never pauses for quota and nothing runs in the background.
Hooks read the new part of each transcript into a local SQLite database; a short digest can be loaded at session start.

## Commands

| Command | What it does |
|---|---|
| `memo resume` | Hook after a compaction (`asyncRewake`): wakes the session to finish open work, once per message of yours |
| `memo search [-p project] words` | Search by word, part of a word and meaning, with spelling correction; `--words` or `--meaning` for one kind |
| `memo reindex` | Rebuild the search indexes from the stored records |
| `memo search --tools words` | Scan raw tool calls |
| `memo show obs:12` | One full record (`sum:`, `prompt:`, `tool:`, `event:`) |
| `memo state <list> task=… status=…` | To-do and working state; `memo state` prints what is open |
| `memo note text` | Save a lesson |
| `memo status` | On-screen overview: recent entries, what is stored, token figures. Also shown at session start |
| `memo digest` | Preview the session-start text for this directory |
| `memo import` | Copy claude-mem's database. Refuses a source that holds fewer records than were already imported |
| `memo on` / `memo off` | Load the digest at session start, or not (off by default) |

## Coming from claude-mem

Run `memo import` while `~/.claude-mem` exists, then `claude plugin uninstall claude-mem@thedotmack` and `memo on`.
Stop claude-mem's worker and import once more, so nothing written in between is missed.

## Search

Words and fragments use SQLite FTS5. Meaning uses the static embedding model `minishlab/potion-base-8M` (MIT, 30 MB), a lookup table rather than a running model. Put its `config.json`, `tokenizer.json` and `model.safetensors` into `~/.local/share/memo/models/potion-base-8M/`; without them search falls back to words. It is an English model, so German questions about English records often miss.

## Setup

Run `cargo test`, then `cargo build --release`, link `target/release/memo` to `~/.local/bin/memo`, and add these command hooks to `~/.claude/settings.json`:
`SessionStart` (matcher `startup|clear|compact`): `memo digest --hook`; `Stop` (async), `PreCompact`, `SessionEnd`: `memo capture`.

To remove it, delete those four hooks (or restore `settings.json.bak-before-memo`), the link, and `~/.local/share/memo`.

## Data

`~/.local/share/memo/memo.db`, readable only by you. It holds prompts, replies, tool names with a short argument and, for history imported from claude-mem, raw tool output. Any of that can include secrets. Do not sync or publish it.
