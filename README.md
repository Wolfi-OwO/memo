<div align="center">

# memo

**Session memory for Claude Code that uses no language model**, so it never pauses for quota and nothing runs in the background.

[![CI](https://github.com/Wolfi-OwO/memo/actions/workflows/ci.yml/badge.svg)](https://github.com/Wolfi-OwO/memo/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Wolfi-OwO/memo?label=release&color=blue)](https://github.com/Wolfi-OwO/memo/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](./LICENSE)
[![Last commit](https://img.shields.io/github/last-commit/Wolfi-OwO/memo)](https://github.com/Wolfi-OwO/memo/commits/main)

![Rust](https://img.shields.io/badge/Rust-2021-000000?logo=rust&logoColor=white)
![SQLite](https://img.shields.io/badge/SQLite-FTS5-003B57?logo=sqlite&logoColor=white)
![model2vec](https://img.shields.io/badge/model2vec-potion--base--8M-ff6f00)
![Claude Code](https://img.shields.io/badge/Claude_Code-hooks-D97757?logo=claude&logoColor=white)
![Linux](https://img.shields.io/badge/Linux-FCC624?logo=linux&logoColor=black)

</div>

Hooks read the new part of each transcript into a local SQLite database; a short digest can be loaded at session start.

![Terminal: memo search finds five earlier records about an upload timeout, memo state lists one open task](docs/screenshots/terminal.png)

<sub>Real `memo` output for made-up sample records, coloured for readability.</sub>

## Why it is built this way

- **No language model.** Summaries are cut from what was really said, so capture costs nothing and cannot invent anything.
- **No daemon.** Each hook runs, writes and exits.
- **Local only.** One SQLite file, readable only by you.

## Getting started

You need a Rust toolchain.

```sh
git clone https://github.com/Wolfi-OwO/memo.git
cd memo
cargo test
cargo build --release
mkdir -p ~/.local/bin && ln -s "$PWD/target/release/memo" ~/.local/bin/memo
```

Then add the hooks to `~/.claude/settings.json` (merge them with any you already have):

```json
{
  "hooks": {
    "SessionStart": [{ "matcher": "startup|clear|compact", "hooks": [{ "type": "command", "command": "~/.local/bin/memo digest --hook" }] }],
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/memo fact" }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/memo capture", "async": true }] }],
    "PreCompact": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/memo capture" }] }],
    "SessionEnd": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/memo capture" }] }]
  }
}
```

To remove it, delete those hooks, the link, and `~/.local/share/memo`.

## Commands

| Command | What it does |
|---|---|
| `memo fact` | Prompt hook: every 5 to 10 prompts, or after 30 minutes, shows one figure on screen (tokens saved, records stored). Nothing is added to the model's context |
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

## Data

`~/.local/share/memo/memo.db`, readable only by you. It holds prompts, replies, tool names with a short argument and, for history imported from claude-mem, raw tool output. Any of that can include secrets. Do not sync or publish it.

## Project structure

```
src/            capture, digest, search, status, import and the command line
tests/          end-to-end tests against the real binary with made-up transcripts
.github/        CI and Dependabot
docs/           screenshot
```

## Documentation

| Document | Content |
|---|---|
| [Changelog](CHANGELOG.md) | What changed in each release |
| [Contributing](CONTRIBUTING.md) | Checks to run before a pull request |
| [Security](SECURITY.md) | How to report a vulnerability |

## License

[MIT](LICENSE)
