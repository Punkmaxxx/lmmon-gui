# HANDOFF.md

> Read this first if you are taking over this project. It captures the current
> state, how to run things, the traps, and what is worth doing next.

## Project at a glance

| | |
|---|---|
| **Name** | lmmon-gui (`lmmon`) |
| **What it is** | Real-time terminal monitor + transparent proxy for local LLM backends (LM Studio / llama.cpp) |
| **Language** | Rust (edition 2021), single binary |
| **Local path** | `/home/zoat/Public/sandbox/lmmon` |
| **Remote** | https://github.com/Punkmaxxx/lmmon-gui (public, branch `master`) |
| **Owner** | Punkmaxxx |
| **Entry point** | `src/main.rs` (everything lives here) |

## Current state (handoff snapshot)

- `cargo build` succeeds with **zero warnings** (cleaned all dead-code).
- `cargo test`: **7/7 unit tests pass** (ps parsing, upstream merge/dedup, `/v1/models` parsing, SSE buffering).
- Verified end-to-end on 2026-12-14: TUI listed **17 LM Studio models** from `http://127.0.0.1:1234/v1/models`; a real completion through the proxy (`:1235`) updated the header to `▼ 10 ▲ 5 ⇄ 1`.
- **GUI overhaul** — macOS-inspired design applied on 2026-12-14:
  - iOS color palette (`#0A84FF` blue, `#30D158` green, `#FF453A` red, etc.)
  - Rounded borders (`BorderType::Rounded`) on all panels
  - Unicode glyphs (◉, ▼, ▲, ⇄, ●, ⏱)
  - **Context gauge** — `Gauge` widget showing context usage per backend
  - **Token-rate sparkline** — 24-sample history plotted per model card
  - Refactored rendering: `render_header`, `render_card`, `render_footer`
- Git: `master` clean, README + HANDOFF committed with updated docs.

## What it does

```
client ──▶ lmmon proxy :1235 ──▶ LM Studio / llama-server :1234
                 │
                 ├─ parses JSON + SSE responses → token stats
                 └─ TUI polls every 2s → model cards + totals
```

- **Discovery** (`discover_backends`): scans `ps aux` for
  `llama-server … --model/--port/--api-key` processes, then merges in every
  model id from `GET {UPSTREAM}/v1/models` (flagged `from_upstream`), deduped
  by name.
- **Slot polling** (`poll_slots`): only for non-upstream backends;
  `GET http://127.0.0.1:<port>/slots`.
- **Proxy** (`proxy`): axum fallback handler; forwards to `UPSTREAM`; a
  `ReqGuard` accumulates usage/TTFT/generated chars and commits on drop.
  Streaming completion requests get `stream_options.include_usage = true`.
- **TUI**: ratatui + crossterm; macOS-inspired design with header, model cards
  (context gauge + token-rate sparkline), error panel; quit with `q`/`Esc`.

## Runbook

```bash
cd /home/zoat/Public/sandbox/lmmon

cargo build --release && ./target/release/lmmon
LMMON_PROXY_PORT=1240 cargo run         # alternate proxy port
cargo test                             # unit tests
```

Point clients at `http://127.0.0.1:1235/v1`.

## Gotchas (important)

1. **The TUI needs a real TTY.** Running it from a non-interactive tool call
   fails with `No such device or address (os error 6)` (from
   `enable_raw_mode`). To test headlessly, fake a pty:
   ```bash
   script -qec "stty cols 140 rows 45; timeout 6 ./target/debug/lmmon" /dev/null > /tmp/lmmon_out.txt 2>&1
   ```
   (Without `stty` sizing the pty is 0×0 and ratatui draws nothing.)
2. **LM Studio's server is a catch-all.** Unknown endpoints return HTTP 200
   with `{"error": "Unexpected endpoint or method..."}` instead of a 404. Do
   not trust status codes alone when probing it.
3. **LM Studio has no `/slots`.** Upstream models therefore get no slot/busy
   info; they are skipped by the poller so they are not marked unreachable.
4. **LM Studio spawns `llama-server` when a model loads**, and that process
   answers **HTTP 503 on `/slots`**. The app shows a yellow warning in the
   error panel and marks the card unreachable. Cosmetic, but a good cleanup
   candidate (e.g. treat 503 as "no slot info").
5. **Hardcoded upstream**: `UPSTREAM` and `UPSTREAM_PORT` are constants
   (`127.0.0.1:1234`). Making them configurable is an obvious improvement.
6. **Stats are in-memory only** and reset when the process exits.
7. **The workspace may be shared.** During development the working tree was
   changed by another session while editing (files appeared/modified). Run
   `git status` / re-read files before editing; git is the source of truth.
8. `src/bin/test_discover.rs` and `tests/test_discover.rs` are diagnostic
   helpers (they print discovered processes), not real tests.

## Next steps / ideas

- Suppress or downgrade the `/slots` 503 warning; add a per-backend
  "slots unavailable" state instead of UNREACHABLE.
- Make upstream host/port configurable (env var or config file), and only
  list models that are actually loaded.
- Persist stats across restarts (SQLite or JSONL) if long-term token totals
  matter.
- Filter noisy duplicate model names (ps names vs `/v1/models` ids can differ,
  e.g. `qwen3-0.6b-abliterated-q8_0` vs `qwen3-0.6b-abliterated`).
- Add integration tests for the proxy using a mock upstream (e.g. axum test
  server) instead of relying on a live LM Studio.
- Add a `--color-scheme` flag to switch between light/dark palettes.

## Environment notes

- Dev machine: Linux (Ubuntu-based), user `zoat`.
- LM Studio installed at `/opt/LM-Studio`, API on `127.0.0.1:1234`.
- The sandbox root `/home/zoat/Public/sandbox` has an `AGENTS.md` with
  workspace rules (Venice watcher) — respect it.
- Toolchain: recent stable Rust; `cargo` available on PATH.