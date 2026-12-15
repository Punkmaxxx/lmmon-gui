# lmmon-gui

**Real-time terminal monitor and transparent proxy for local LLM backends** — built for LM Studio and llama.cpp servers.

`lmmon` gives you a live dashboard of every local model backend on the machine: which models are resident, which are serving right now, context size, and per-model token I/O (prompt/completion tokens, requests, tokens/sec, time-to-first-token) plus an overall total. It also runs a transparent proxy in front of your model server, so every request your tools send through it is measured without changing anything on the client side.

![Rust](https://img.shields.io/badge/Rust-2021-orange) ![TUI](https://img.shields.io/badge/UI-ratatui%2Fcrossterm-blue)

## Features

- **Terminal UI** (ratatui + crossterm) — macOS-inspired design with iOS color palette, rounded borders, Unicode glyphs, and live sparklines
  - Header: proxy status, backend count, running totals (▼ prompt / ▲ completion), clock, uptime
  - Per-model cards: name, status (● SERVING / ○ resident / ✖ UNREACHABLE), pid, port, last activity
  - **Context gauge** — progress bar showing context usage per backend
  - **Token-rate sparkline** — 24-sample history of tokens/sec plotted inline
  - Footer with key hints and live error panel
- **Automatic backend discovery**
  - parses `ps aux` for `llama-server --model … --port … --api-key «redacted-secret» processes (llama.cpp-style servers), and
  - falls back to `GET /v1/models` on the upstream server (`http://127.0.0.1:1234`) so models managed by **LM Studio** are listed even when no `llama-server` process is visible.
- **Slot polling**: for real `llama-server` backends it polls `/slots` every 2 seconds to show busy/idle state and context size.
- **Transparent proxy**: listens on `127.0.0.1:1235` and forwards all traffic to `127.0.0.1:1234`. Point any OpenAI-compatible client at the proxy and it keeps working unchanged.
- **Accurate token accounting**: reads `usage` from JSON responses and SSE streams (it adds `stream_options.include_usage` to streaming completion requests), and falls back to character-based estimates when a server reports no usage.
- **Per-model metrics**: requests, prompt tokens (▼), completion tokens (▲), tokens/sec, TTFT (time to first token), in-flight requests, last activity.
- **Overall totals** across all models since the app started, shown in the header.
- **No configuration required** for the common case: LM Studio on `:1234`, proxy on `:1235`.

## Requirements

- Rust (any recent stable toolchain; edition 2021)
- Linux or macOS (process discovery uses `ps aux`)
- A local model server: LM Studio (default `http://127.0.0.1:1234`) and/or `llama-server` processes

## Build & run

```bash
cargo build --release
./target/release/lmmon
```

or during development:

```bash
cargo run
```

Change the proxy port with an environment variable:

```bash
LMMON_PROXY_PORT=1240 cargo run
```

Quit with `q` or `Esc`.

## Pointing your tools at it

Any OpenAI-compatible client works — use the proxy as the base URL:

```
http://127.0.0.1:1235/v1
```

For example, set `OPENAI_BASE_URL=http://127.0.0.1:1235/v1` (or the equivalent
`base_url` in your SDK / agent config). Requests are forwarded verbatim to
`http://127.0.0.1:1234`, and the monitor attributes token usage to the model
named in each request.

## UI guide

### Header

| Element | Meaning |
|---------|---------|
| `◉ N backends` | Number of discovered backends/models |
| `▼ N` | Total prompt tokens |
| `▲ N` | Total completion tokens |
| `⇄ N` | Total requests |
| `● N` | In-flight requests (green when active) |
| `⏱ uptime` | How long the proxy has been running |
| `polls:N` | Poll cycles since start |

### Model card

| Element | Meaning |
|---------|---------|
| `● SERVING` | Backend is processing a request right now |
| `○ resident` | Backend is available but idle |
| `✖ UNREACHABLE` | Backend was discovered but its API did not answer |
| Context gauge | Progress bar showing `ctx / 64K` |
| Sparkline | 24-sample token-rate history (t/s →) |
| pid / port | Backend process ID and port |
| ⇄ N | Requests served |
| ▼N / ▲N | Prompt / completion tokens |
| ttft:N | Average time to first token (ms) |
| ● N | In-flight requests |

Two polls of the same data source can show a transient warning in the error
panel (for example, LM Studio's internally spawned `llama-server` answers
HTTP 503 on `/slots`); the model itself stays usable.

## How it works

```
client ──▶ lmmon proxy :1235 ──▶ LM Studio / llama-server :1234
                 │
                 ├─ parses responses (JSON + SSE) → token stats
                 └─ TUI polls every 2s → model cards + totals
```

- **Discovery** (`discover_backends`): `ps aux` scan → `Backend { port, name, pid, key, from_upstream }`, merged with the upstream model list (`GET /v1/models`), de-duplicated by model name.
- **Slot polling** (`poll_slots`): `GET http://127.0.0.1:<port>/slots` for non-upstream backends only.
- **Proxy** (`proxy`): axum fallback handler on the configured port; streams responses through while a `ReqGuard` records usage, TTFT and generated characters, committing them exactly once when the request ends.
- **Rendering** (`render`, `render_header`, `render_card`, `render_footer`): ratatui frame built from a global `AppState` snapshot updated by the poller task. macOS-inspired design with `Gauge` and `Sparkline` widgets.

## Project layout

| File | Purpose |
|---|---|
| `src/main.rs` | Everything: discovery, proxy, stats, TUI |
| `src/bin/test_discover.rs` | Diagnostic helper that prints detected `llama-server` processes |
| `tests/test_discover.rs` | Standalone process-discovery experiment |

## Tests

```bash
cargo test
```

Unit tests cover `ps` output parsing, upstream-model merging (including
de-duplication), and `/v1/models` response parsing.

## Limitations

- Stats are kept in memory for the lifetime of the process only.
- Only the first model name per backend is tracked; aliases share their card.
- The proxy caps request bodies at 32 MB.
- Token counts for servers that omit `usage` are estimates (marked as such by
  the `estimated` flag internally).
- `/slots` details are unavailable through LM Studio's server, so models
  discovered upstream show no slot/busy information.

## License

No license file is included in this repository. All rights reserved by the
author unless a license is added.
