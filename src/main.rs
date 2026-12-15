use anyhow::{Context, Result};
use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{header, Method, StatusCode},
    response::Response,
    routing::get,
    Json, Router,
};
use bytes::Bytes;
use chrono::Local;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event as TermEvent, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use futures_util::StreamExt;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{
        block::Title, Block, BorderType, Borders, Gauge, Paragraph, Sparkline, Wrap,
    },
    Frame, Terminal,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::{net::TcpListener, time};
use tower_http::cors::CorsLayer;

const UPSTREAM: &str = "http://127.0.0.1:1234";
const UPSTREAM_PORT: u16 = 1234;
const DEFAULT_PROXY_PORT: u16 = 1235;
const MAX_BODY: usize = 32 * 1024 * 1024;
const RATE_HISTORY_LEN: usize = 24;

// ── Mac-inspired palette ─────────────────────────────────────────────

mod palette {
    use ratatui::style::Color;
    pub const ACCENT: Color = Color::Rgb(10, 132, 255);    // iOS blue
    pub const GREEN: Color = Color::Rgb(48, 209, 88);       // iOS green
    pub const RED: Color = Color::Rgb(255, 69, 58);         // iOS red
    pub const ORANGE: Color = Color::Rgb(255, 159, 10);     // iOS orange
    pub const YELLOW: Color = Color::Rgb(255, 214, 10);     // iOS yellow
    pub const TEXT: Color = Color::Rgb(242, 242, 247);      // light text
    pub const MUTED: Color = Color::Rgb(142, 142, 147);     // secondary label
    pub const SUBTLE: Color = Color::Rgb(72, 72, 74);       // separator
    pub const LABEL: Color = Color::Rgb(199, 199, 204);     // secondary text
}

// ── Data structures ──────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SlotState {
    id: i32,
    #[serde(rename = "is_processing", default)]
    is_processing: bool,
    #[serde(rename = "n_ctx", default)]
    n_ctx: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
struct Stats {
    requests: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    estimated: bool,
    inflight: u64,
    ttft_ms_sum: u64,
    ttft_samples: u64,
    last_tps: f64,
    #[serde(skip)]
    last_request: Option<Instant>,
    errors: u64,
    #[serde(skip)]
    first_seen: Option<Instant>,
    #[serde(skip)]
    rate_history: [u64; RATE_HISTORY_LEN],
    #[serde(skip)]
    rate_idx: usize,
}

struct Shared {
    stats: Mutex<HashMap<String, Stats>>,
    errors: Mutex<Vec<String>>,
    proxy_port: u16,
    proxy_up: Mutex<bool>,
    requests_total: AtomicU64,
    started: Instant,
}

impl Shared {
    fn new(proxy_port: u16) -> Arc<Self> {
        Arc::new(Shared {
            stats: Mutex::new(HashMap::new()),
            errors: Mutex::new(Vec::new()),
            proxy_port,
            proxy_up: Mutex::new(false),
            requests_total: AtomicU64::new(0),
            started: Instant::now(),
        })
    }

    fn err(&self, msg: impl Into<String>) {
        let mut e = self.errors.lock().unwrap();
        e.push(msg.into());
        if e.len() > 12 {
            e.remove(0);
        }
    }

    fn with_stats<R>(&self, model: &str, f: impl FnOnce(&mut Stats) -> R) -> R {
        let mut m = self.stats.lock().unwrap();
        let s = m.entry(model.to_string()).or_default();
        if s.first_seen.is_none() {
            s.first_seen = Some(Instant::now());
        }
        f(s)
    }
}

struct App {
    shared: Arc<Shared>,
    client: Client,
}

// Records the tail of a request exactly once, on drop.
struct ReqGuard {
    shared: Arc<Shared>,
    model: String,
    started: Instant,
    prompt_estimate: u64,
    completion_chars: AtomicU64,
    ttft_ms: Mutex<Option<u64>>,
    usage: Mutex<Option<(u64, u64)>>,
    ok: Mutex<bool>,
    done: Mutex<bool>,
}

impl ReqGuard {
    fn new(
        shared: Arc<Shared>,
        model: String,
        prompt_estimate: u64,
        started: Instant,
    ) -> Arc<Self> {
        shared.with_stats(&model, |s| {
            s.requests += 1;
            s.inflight += 1;
            s.last_request = Some(Instant::now());
        });
        Arc::new(ReqGuard {
            shared,
            model,
            started,
            prompt_estimate,
            completion_chars: AtomicU64::new(0),
            ttft_ms: Mutex::new(None),
            usage: Mutex::new(None),
            ok: Mutex::new(true),
            done: Mutex::new(false),
        })
    }

    fn first_chunk(&self) {
        let mut t = self.ttft_ms.lock().unwrap();
        if t.is_none() {
            *t = Some(self.started.elapsed().as_millis() as u64);
        }
    }
}

impl Drop for ReqGuard {
    fn drop(&mut self) {
        let mut done = self.done.lock().unwrap();
        if *done {
            return;
        }
        *done = true;

        let ok = *self.ok.lock().unwrap();
        let ttft = *self.ttft_ms.lock().unwrap();
        let usage = *self.usage.lock().unwrap();
        let est = self.completion_chars.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed().as_secs_f64().max(0.001);

        self.shared.with_stats(&self.model, |s| {
            s.inflight = s.inflight.saturating_sub(1);
            match usage {
                Some((pt, ct)) => {
                    s.prompt_tokens += pt;
                    s.completion_tokens += ct;
                    s.last_tps = ct as f64 / elapsed;
                }
                None => {
                    s.prompt_tokens += self.prompt_estimate;
                    let ct = est / 4;
                    s.completion_tokens += ct;
                    s.estimated = true;
                    s.last_tps = (est as f64 / 4.0) / elapsed;
                }
            }
            // Record rate history (tokens/sec as u64)
            let tps = (s.last_tps * 10.0) as u64;
            s.rate_history[s.rate_idx % RATE_HISTORY_LEN] = tps;
            s.rate_idx = (s.rate_idx + 1) % RATE_HISTORY_LEN;
            if let Some(t) = ttft {
                s.ttft_ms_sum += t;
                s.ttft_samples += 1;
            }
            if !ok {
                s.errors += 1;
            }
        });
    }
}

// ── Proxy ────────────────────────────────────────────────────────────

fn estimate_prompt(v: &Value) -> u64 {
    v.get("messages")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("content"))
                .map(|c| c.as_str().map(|s| s.len()).unwrap_or(0))
                .sum::<usize>() as u64
                / 4
        })
        .unwrap_or(0)
}

/// Extract usage and generated-text length from one decoded JSON payload.
fn record(v: &Value, guard: &ReqGuard) {
    if let Some(u) = v.get("usage") {
        if let (Some(p), Some(c)) = (
            u.get("prompt_tokens").and_then(|x| x.as_u64()),
            u.get("completion_tokens").and_then(|x| x.as_u64()),
        ) {
            *guard.usage.lock().unwrap() = Some((p, c));
        }
    }
    let mut add = 0u64;
    if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
        for ch in choices {
            for key in ["delta", "message"] {
                if let Some(obj) = ch.get(key) {
                    for f in ["content", "reasoning_content"] {
                        if let Some(t) = obj.get(f).and_then(|x| x.as_str()) {
                            add += t.len() as u64;
                        }
                    }
                }
            }
        }
    }
    if add > 0 {
        guard.completion_chars.fetch_add(add, Ordering::Relaxed);
    }
}

/// Split `buf` into complete newline-terminated lines, removing them from
/// `buf`. A trailing partial line (no newline yet) stays buffered so a
/// multi-chunk SSE event is reassembled. Each line is returned exactly once;
/// a size cap prevents unbounded growth on a newline-less stream.
fn take_complete_lines(buf: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        let bytes: Vec<u8> = buf.drain(..=pos).collect();
        lines.push(String::from_utf8_lossy(&bytes).into_owned());
    }
    if buf.len() > 8192 {
        let cut = buf.len() - 8192;
        buf.drain(..cut);
    }
    lines
}

fn scan(buf: &mut Vec<u8>, chunk: &[u8], guard: &ReqGuard) {
    guard.first_chunk();
    buf.extend_from_slice(chunk);
    for line in take_complete_lines(buf) {
        let trimmed = line.trim();
        let payload = trimmed.strip_prefix("data:").unwrap_or(trimmed).trim();
        if payload.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(payload) {
                record(&v, guard);
            }
        }
    }
}

async fn proxy(State(app): State<Arc<App>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let target = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "/".into());

    let raw = match to_bytes(body, MAX_BODY).await {
        Ok(b) => b,
        Err(e) => return text_resp(StatusCode::BAD_REQUEST, format!("body: {e}")),
    };

    let mut model = "unknown".to_string();
    let mut payload = raw.clone();
    let mut prompt_estimate = 0;

    if target.contains("completions") {
        if let Ok(mut v) = serde_json::from_slice::<Value>(&raw) {
            model = v
                .get("model")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown")
                .to_string();
            prompt_estimate = estimate_prompt(&v);
            if v.get("stream").and_then(|s| s.as_bool()).unwrap_or(false) {
                v["stream_options"] = serde_json::json!({ "include_usage": true });
                if let Ok(b) = serde_json::to_vec(&v) {
                    payload = Bytes::from(b);
                }
            }
        }
    }

    let mut rb = app
        .client
        .request(method.clone(), format!("{UPSTREAM}{target}"));
    for h in [header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(v) = parts.headers.get(&h) {
            rb = rb.header(h.as_str(), v.as_bytes());
        }
    }
    if method != Method::GET && method != Method::HEAD {
        rb = rb.body(payload);
    }

    let req_start = Instant::now();
    let resp = match rb.send().await {
        Ok(r) => r,
        Err(e) => {
            app.shared.err(format!("upstream: {e}"));
            return text_resp(StatusCode::BAD_GATEWAY, format!("upstream: {e}"));
        }
    };

    app.shared.requests_total.fetch_add(1, Ordering::Relaxed);

    let status = resp.status();
    let ctype = resp.headers().get(header::CONTENT_TYPE).cloned();
    let guard = ReqGuard::new(app.shared.clone(), model, prompt_estimate, req_start);
    if !status.is_success() {
        *guard.ok.lock().unwrap() = false;
    }

    let is_sse = ctype
        .as_ref()
        .and_then(|v| v.to_str().ok())
        .map(|v| v.contains("event-stream"))
        .unwrap_or(false);

    let mut builder = Response::builder().status(status);
    if let Some(ct) = ctype {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }

    if !is_sse {
        let body = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                *guard.ok.lock().unwrap() = false;
                return text_resp(StatusCode::BAD_GATEWAY, format!("read: {e}"));
            }
        };
        if let Ok(v) = serde_json::from_slice::<Value>(&body) {
            record(&v, &guard);
        }
        return builder
            .body(Body::from(body))
            .unwrap_or_else(|_| text_resp(StatusCode::INTERNAL_SERVER_ERROR, "build".into()));
    }

    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let stream = resp.bytes_stream().map(move |chunk| {
        if let Ok(c) = &chunk {
            scan(&mut buf, c, &guard);
        }
        chunk
    });

    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| text_resp(StatusCode::INTERNAL_SERVER_ERROR, "build".into()))
}

fn text_resp(code: StatusCode, msg: String) -> Response {
    Response::builder()
        .status(code)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(msg))
        .unwrap()
}

// ── Process discovery ────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
struct Backend {
    port: u16,
    name: String,
    pid: u32,
    key: String,
    from_upstream: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ModelListResponse {
    data: Vec<ModelListEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct ModelListEntry {
    id: String,
}

fn parse_ps_output(stdout: &str) -> Vec<Backend> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        if !line.contains("llama-server") || !line.contains("--model") {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 2 {
            continue;
        }
        let pid: u32 = match fields[1].parse() {
            Ok(p) if p > 0 => p,
            _ => continue,
        };
        let port = match extract_flag(line, "port").and_then(|s| s.parse::<u16>().ok()) {
            Some(p) => p,
            None => continue,
        };
        let path = match extract_flag(line, "model") {
            Some(p) => p,
            None => continue,
        };
        let key = extract_flag(line, "api-key").unwrap_or("").to_string();
        let stem = std::path::Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        if stem.contains("mmproj") || stem.contains("jinja") {
            continue;
        }
        let name = stem
            .split(".i1-")
            .next()
            .unwrap_or(stem)
            .split(".Q")
            .next()
            .unwrap_or(stem)
            .to_lowercase();
        out.push(Backend {
            port,
            name,
            pid,
            key,
            from_upstream: false,
        });
    }
    out.sort_by_key(|r| r.port);
    out.dedup_by_key(|r| r.port);
    out
}

fn merge_backends(ps: Vec<Backend>, upstream: Vec<String>) -> Vec<Backend> {
    let mut out = ps;
    for id in upstream {
        if out.iter().any(|b| b.name == id) {
            continue;
        }
        out.push(Backend {
            port: UPSTREAM_PORT,
            name: id,
            pid: 0,
            key: String::new(),
            from_upstream: true,
        });
    }
    out
}

async fn discover_backends(client: &Client) -> Result<Vec<Backend>> {
    let output = tokio::process::Command::new("ps")
        .args(["aux"])
        .output()
        .await
        .context("Failed to run ps aux")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let ps = parse_ps_output(&stdout);

    let mut upstream_ids = Vec::new();
    match client
        .get(format!("{UPSTREAM}/v1/models"))
        .timeout(Duration::from_secs(3))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            if let Ok(v) = resp.json::<ModelListResponse>().await {
                upstream_ids = v.data.into_iter().map(|m| m.id).collect();
            }
        }
        _ => {}
    }

    Ok(merge_backends(ps, upstream_ids))
}

fn extract_flag<'a>(line: &'a str, flag: &str) -> Option<&'a str> {
    let pat = format!("--{flag} ");
    let start = line.find(&pat)? + pat.len();
    let rest = &line[start..];
    Some(&rest[..rest.find(' ').unwrap_or(rest.len())])
}

async fn poll_slots(client: &Client, port: u16, key: &str) -> Result<Vec<SlotState>> {
    let resp = client
        .get(format!("http://127.0.0.1:{port}/slots"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .context("slots request")?;
    if !resp.status().is_success() {
        anyhow::bail!("HTTP {}", resp.status());
    }
    Ok(resp.json().await.context("parse slots")?)
}

// ── View model ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize)]
struct ModelView {
    name: String,
    pid: u32,
    port: u16,
    from_upstream: bool,
    slots: Vec<SlotState>,
    busy: bool,
    ctx: i64,
    stale: bool,
    stats: Stats,
}

#[derive(Debug, Clone, Default, Serialize)]
struct Totals {
    prompt: u64,
    completion: u64,
    requests: u64,
    inflight: u64,
}

#[derive(Debug, Clone)]
struct AppState {
    models: Vec<ModelView>,
    totals: Totals,
    errors: Vec<String>,
    polls: u32,
    proxy_port: u16,
    proxy_up: bool,
    started: Instant,
}

// ── TUI (Mac-inspired design) ────────────────────────────────────────

fn fmt_count(n: u64) -> String {
    match n {
        n if n >= 1_000_000_000 => format!("{:.1}B", n as f64 / 1e9),
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 1_000 => format!("{:.1}K", n as f64 / 1e3),
        n => n.to_string(),
    }
}

fn fmt_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s > 86400 {
        format!("{}d {}h", s / 86400, (s % 86400) / 3600)
    } else if s > 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s > 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn render_header(frame: &mut Frame, area: Rect, st: &AppState) {
    let title = format!(
        " lmmon  ·  proxy :{} {} ",
        st.proxy_port,
        if st.proxy_up { "ok" } else { "DOWN" }
    );
    let title_color = if st.proxy_up {
        palette::GREEN
    } else {
        palette::RED
    };

    // Stats row
    let uptime = fmt_duration(st.started.elapsed());
    let now = Local::now().format("%H:%M:%S").to_string();
    let stats_line = Line::from(vec![
        Span::styled(
            format!("◉ {} backends", st.models.len()),
            Style::default().fg(palette::TEXT),
        ),
        Span::raw("  "),
        Span::styled(
            format!("▼ {}  ", fmt_count(st.totals.prompt)),
            Style::default().fg(palette::YELLOW),
        ),
        Span::styled(
            format!("▲ {}  ", fmt_count(st.totals.completion)),
            Style::default().fg(palette::ACCENT),
        ),
        Span::styled(
            format!("⇄ {}  ", st.totals.requests),
            Style::default().fg(palette::LABEL),
        ),
        Span::styled(
            format!(
                "● {}",
                st.totals.inflight
            ),
            Style::default().fg(if st.totals.inflight > 0 {
                palette::GREEN
            } else {
                palette::MUTED
            }),
        ),
        Span::raw("  "),
        Span::styled(
            format!("⏱ {}", uptime),
            Style::default().fg(palette::MUTED),
        ),
        Span::raw("  "),
        Span::styled(now, Style::default().fg(palette::MUTED)),
    ]);

    let block = Block::default()
        .title(Title::from(
            Line::from(vec![
                Span::styled(" ", Style::default().fg(palette::ACCENT)),
                Span::styled(&title, Style::default().fg(title_color).bold()),
                Span::styled(
                    format!("  polls:{}", st.polls),
                    Style::default().fg(palette::MUTED),
                ),
            ])
            .alignment(Alignment::Left),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(palette::SUBTLE));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Render stats inside
    frame.render_widget(
        Paragraph::new(stats_line).alignment(Alignment::Center),
        inner,
    );
}

fn render_card(frame: &mut Frame, area: Rect, m: &ModelView) {
    let active = m.busy || m.stats.inflight > 0;
    let (border_color, dot, status_text) = if active {
        (palette::GREEN, "●", "SERVING")
    } else if m.stale {
        (palette::RED, "✖", "UNREACHABLE")
    } else {
        (palette::MUTED, "○", "resident")
    };

    let block = Block::default()
        .title(Title::from(
            Line::from(vec![
                Span::styled(
                    &m.name,
                    Style::default().fg(palette::TEXT).bold(),
                ),
                Span::raw("  "),
                Span::styled(
                    format!("{} {}", dot, status_text),
                    Style::default().fg(border_color),
                ),
            ])
            .alignment(Alignment::Left),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    // ── Card body ──
    let ago = m
        .stats
        .last_request
        .map(|t| format!("{} ago", fmt_duration(t.elapsed())))
        .unwrap_or_else(|| "—".into());

    let ttft = if m.stats.ttft_samples > 0 {
        format!("{}ms", m.stats.ttft_ms_sum / m.stats.ttft_samples)
    } else {
        "—".into()
    };

    let rate = m
        .stats
        .first_seen
        .filter(|_| m.stats.completion_tokens > 0)
        .map(|f| m.stats.completion_tokens as f64 / f.elapsed().as_secs_f64().max(1.0))
        .unwrap_or(0.0);

    // Row 1: meta info
    let meta_line = Line::from(vec![
        Span::styled(
            format!("pid:{}", m.pid),
            Style::default().fg(palette::MUTED),
        ),
        Span::raw("  "),
        Span::styled(
            format!("port:{}", m.port),
            Style::default().fg(palette::MUTED),
        ),
        Span::raw("  "),
        Span::styled(
            format!("last:{ago}"),
            Style::default().fg(palette::MUTED),
        ),
    ]);

    // Row 2: metrics
    let metric_line = Line::from(vec![
        Span::styled(
            format!("⇄ {}", m.stats.requests),
            Style::default().fg(palette::LABEL),
        ),
        Span::raw("  "),
        Span::styled(
            format!("▼{}", fmt_count(m.stats.prompt_tokens)),
            Style::default().fg(palette::YELLOW),
        ),
        Span::raw("  "),
        Span::styled(
            format!("▲{}", fmt_count(m.stats.completion_tokens)),
            Style::default().fg(palette::ACCENT),
        ),
        Span::styled(
            if m.stats.estimated { " (est)" } else { "" },
            Style::default().fg(palette::MUTED),
        ),
        Span::raw("  "),
        Span::styled(
            format!("{:.1} t/s", rate),
            Style::default().fg(palette::GREEN),
        ),
        Span::raw("  "),
        Span::styled(
            format!("ttft:{ttft}"),
            Style::default().fg(palette::ORANGE),
        ),
        Span::raw("  "),
        Span::styled(
            format!("● {}", m.stats.inflight),
            Style::default().fg(if m.stats.inflight > 0 {
                palette::GREEN
            } else {
                palette::MUTED
            }),
        ),
    ]);

    // Render rows
    let mut y = inner.y;
    frame.render_widget(Paragraph::new(meta_line), Rect::new(inner.x, y, inner.width, 1));
    y += 1;
    frame.render_widget(Paragraph::new(metric_line), Rect::new(inner.x, y, inner.width, 1));
    y += 1;

    // Gauge for context usage
    if m.ctx > 0 {
        let gauge = Gauge::default()
            .block(
                Block::default()
                    .borders(Borders::NONE)
                    .title(Line::from(vec![
                        Span::styled(" ctx", Style::default().fg(palette::MUTED)),
                    ]))
                    .title_alignment(Alignment::Left),
            )
            .gauge_style(
                Style::default()
                    .fg(if active { palette::GREEN } else { palette::ACCENT })
                    .bg(Color::Rgb(40, 40, 40)),
            )
            .percent((m.ctx.min(65536) as f64 / 65536.0 * 100.0) as u16)
            .label(format!(
                "{} / 64K",
                fmt_count(m.ctx.max(0) as u64)
            ));
        frame.render_widget(gauge, Rect::new(inner.x, y, inner.width, 1));
        y += 1;
    }

    // Sparkline for token rate history
    let has_history = m.stats.rate_history.iter().any(|&v| v > 0);
    if has_history {
        let data: Vec<u64> = m.stats.rate_history.iter().copied().collect();
        let spark = Sparkline::default()
            .block(
                Block::default()
                    .title(Line::from(vec![
                        Span::styled(" t/s →", Style::default().fg(palette::MUTED)),
                    ]))
                    .title_alignment(Alignment::Left)
                    .borders(Borders::NONE),
            )
            .style(Style::default().fg(palette::ACCENT))
            .data(&data)
            .max(data.iter().max().copied().unwrap_or(1).max(1));
        frame.render_widget(spark, Rect::new(inner.x, y, inner.width, 2));
        y += 2;
    }

    // Slots
    for slot in m.slots.iter().take(4) {
        let slot_dot = if slot.is_processing { "●" } else { "○" };
        let line = Line::from(vec![
            Span::styled(
                format!(" #{:<2}", slot.id),
                Style::default().fg(if slot.is_processing {
                    palette::GREEN
                } else {
                    palette::MUTED
                }),
            ),
            Span::styled(slot_dot, Style::default().fg(palette::MUTED)),
            Span::styled(
                format!(" ctx:{}", fmt_count(slot.n_ctx.max(0) as u64)),
                Style::default().fg(palette::MUTED),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), Rect::new(inner.x, y, inner.width, 1));
        y += 1;
    }
}

fn render_footer(frame: &mut Frame, area: Rect, st: &AppState) {
    let has_errors = !st.errors.is_empty();

    if has_errors {
        let lines: Vec<Line> = st
            .errors
            .iter()
            .rev()
            .take(2)
            .map(|e| {
                Line::from(Span::styled(
                    format!(" ⚠ {e}"),
                    Style::default().fg(palette::ORANGE),
                ))
            })
            .collect();

        let block = Block::default()
            .title(Title::from(
                Line::from(vec![
                    Span::styled("⚠ Errors", Style::default().fg(palette::ORANGE).bold()),
                ])
                .alignment(Alignment::Left),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(palette::ORANGE));

        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }),
            inner,
        );
    } else {
        let block = Block::default()
            .title(Title::from(
                Line::from(vec![
                    Span::styled(
                        format!(
                            " [q]uit  ·  proxy http://127.0.0.1:{}/v1  ·  ▼prompt  ▲completion",
                            st.proxy_port
                        ),
                        Style::default().fg(palette::MUTED),
                    ),
                ])
                .alignment(Alignment::Left),
            ))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(palette::SUBTLE));

        frame.render_widget(block, area);
    }
}

fn render(frame: &mut Frame, st: &AppState) {
    let area = frame.area();
    let has_errors = !st.errors.is_empty();

    let constraints = if has_errors {
        vec![
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(4),
        ]
    } else {
        vec![
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(3),
        ]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    // Header
    render_header(frame, chunks[0], st);

    // Body — model cards
    let body = chunks[1];
    if st.models.is_empty() {
        let msg = if st.polls == 0 {
            " Scanning for backends… "
        } else {
            " No backends found — load a model in LM Studio "
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(palette::SUBTLE));
        let inner = block.inner(body);
        frame.render_widget(block, body);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                Style::default().fg(palette::MUTED),
            )))
            .alignment(Alignment::Center),
            inner,
        );
    } else {
        let mut y = body.y;
        for m in &st.models {
            let slots_h = m.slots.len().min(4) as u16;
            let spark_h = if m.stats.rate_history.iter().any(|&v| v > 0) { 2 } else { 0 };
            let ctx_h = if m.ctx > 0 { 1 } else { 0 };
            let h: u16 = 4 + slots_h + spark_h + ctx_h;
            if y + h > body.y + body.height {
                break;
            }
            render_card(frame, Rect::new(body.x, y, body.width, h), m);
            y += h + 1;
        }
    }

    // Footer / errors
    render_footer(frame, chunks[2], st);
}

// ── Poller ───────────────────────────────────────────────────────────

async fn poller(shared: Arc<Shared>, client: Client) {
    let mut interval = time::interval(Duration::from_secs(2));
    let mut polls = 0u64;

    loop {
        interval.tick().await;
        polls += 1;

        let procs = match discover_backends(&client).await {
            Ok(p) => p,
            Err(e) => {
                shared.err(format!("discovery: {e}"));
                continue;
            }
        };

        let mut views = Vec::new();
        for b in procs {
            if b.from_upstream {
                let stats = shared
                    .stats
                    .lock()
                    .unwrap()
                    .get(&b.name)
                    .cloned()
                    .unwrap_or_default();
                views.push(ModelView {
                    name: b.name,
                    pid: b.pid,
                    port: b.port,
                    from_upstream: true,
                    busy: false,
                    ctx: 0,
                    stale: false,
                    slots: Vec::new(),
                    stats,
                });
                continue;
            }
            let (slots, stale) = match poll_slots(&client, b.port, &b.key).await {
                Ok(s) => (s, false),
                Err(e) => {
                    shared.err(format!("{}:{}: {e}", b.name, b.port));
                    (Vec::new(), true)
                }
            };
            let ctx = slots.iter().map(|s| s.n_ctx).max().unwrap_or(0);
            let busy = slots.iter().any(|s| s.is_processing);
            let stats = shared
                .stats
                .lock()
                .unwrap()
                .get(&b.name)
                .cloned()
                .unwrap_or_default();
            views.push(ModelView {
                name: b.name,
                pid: b.pid,
                port: b.port,
                from_upstream: b.from_upstream,
                busy,
                ctx,
                stale,
                slots,
                stats,
            });
        }

        views.sort_by_key(|v| (v.name.clone(), v.stale));
        views.dedup_by_key(|v| v.name.clone());

        let totals = views.iter().fold(Totals::default(), |mut acc, v| {
            acc.prompt += v.stats.prompt_tokens;
            acc.completion += v.stats.completion_tokens;
            acc.requests += v.stats.requests;
            acc.inflight += v.stats.inflight;
            acc
        });

        POLLS.store(polls, Ordering::Relaxed);
        *VIEWS.lock().unwrap() = (views, totals);
    }
}

static POLLS: AtomicU64 = AtomicU64::new(0);
static VIEWS: Mutex<(Vec<ModelView>, Totals)> = Mutex::new((
    Vec::new(),
    Totals {
        prompt: 0,
        completion: 0,
        requests: 0,
        inflight: 0,
    },
));

// ── Stats endpoint (for GUI) ─────────────────────────────────────────

async fn stats_handler(State(app): State<Arc<App>>) -> Json<Value> {
    let (models, totals) = VIEWS.lock().unwrap().clone();
    let errors = app.shared.errors.lock().unwrap().clone();
    let proxy_up = *app.shared.proxy_up.lock().unwrap();
    let json = serde_json::json!({
        "proxy_up": proxy_up,
        "proxy_port": app.shared.proxy_port,
        "polls": POLLS.load(Ordering::Relaxed),
        "errors": errors,
        "totals": totals,
        "models": models,
    });
    Json(json)
}

// ── Main ─────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    let port: u16 = std::env::var("LMMON_PROXY_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_PROXY_PORT);

    let shared = Shared::new(port);
    let client = Client::builder()
        .timeout(Duration::from_secs(600))
        .pool_idle_timeout(Duration::from_secs(30))
        .build()?;

    // Proxy listener
    {
        let app = Arc::new(App {
            shared: shared.clone(),
            client: client.clone(),
        });
        let sh = shared.clone();
        tokio::spawn(async move {
            match TcpListener::bind(("127.0.0.1", port)).await {
                Ok(listener) => {
                    *sh.proxy_up.lock().unwrap() = true;
                    let router = Router::new()
                        .route("/stats", get(stats_handler))
                        .fallback(proxy)
                        .layer(CorsLayer::permissive())
                        .with_state(app);
                    if let Err(e) = axum::serve(listener, router).await {
                        *sh.proxy_up.lock().unwrap() = false;
                        sh.err(format!("proxy died: {e}"));
                    }
                }
                Err(e) => sh.err(format!("bind :{port} failed: {e}")),
            }
        });
    }

    let headless = std::env::var("LMMON_HEADLESS").is_ok();

    let poll_handle = {
        let sh = shared.clone();
        let c = client.clone();
        tokio::spawn(poller(sh, c))
    };

    if headless {
        // Headless mode: run proxy + poller until Ctrl+C
        let _ = tokio::signal::ctrl_c().await;
        poll_handle.abort();
        return Ok(());
    }

    if !std::io::IsTerminal::is_terminal(&std::io::stdin())
        || !std::io::IsTerminal::is_terminal(&std::io::stdout())
    {
        eprintln!("lmmon: the interactive TUI needs a terminal (stdin/stdout is not a TTY).");
        eprintln!(
            "  Run it in a real terminal, or set LMMON_HEADLESS=1 to run the proxy without the UI."
        );
        std::process::exit(1);
    }

    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;
    terminal.clear()?;

    let res = run_tui(&mut terminal, shared.clone()).await;

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;
    poll_handle.abort();

    res
}

async fn run_tui(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    shared: Arc<Shared>,
) -> Result<()> {
    loop {
        terminal.draw(|frame| {
            let (models, totals) = VIEWS.lock().unwrap().clone();
            let st = AppState {
                models,
                totals,
                errors: shared.errors.lock().unwrap().clone(),
                polls: POLLS.load(Ordering::Relaxed) as u32,
                proxy_port: shared.proxy_port,
                proxy_up: *shared.proxy_up.lock().unwrap(),
                started: shared.started,
            };
            render(frame, &st);
        })?;

        if event::poll(Duration::from_millis(500))? {
            if let TermEvent::Key(key) = event::read()? {
                if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    // unit tests for discovery helpers
    use super::*;

    #[test]
    fn parse_ps_output_extracts_llama_server_backends() {
        let stdout = "zoat 4242 ? 0:00 /usr/bin/llama-server --model /models/foo.Q4_K_M --port 8080 --api-key secret";
        let backs = parse_ps_output(stdout);
        assert_eq!(backs.len(), 1);
        assert_eq!(backs[0].port, 8080);
        assert_eq!(backs[0].pid, 4242);
        assert_eq!(backs[0].name, "foo");
        assert_eq!(backs[0].key, "secret");
        assert!(!backs[0].from_upstream);
    }

    #[test]
    fn parse_ps_output_skips_lines_without_port() {
        let stdout = "zoat 111 ? 0:00 /usr/bin/llama-server --model /models/bar.Q4_K_M";
        assert!(parse_ps_output(stdout).is_empty());
    }

    #[test]
    fn parse_ps_output_ignores_unrelated_lines() {
        let stdout = "zoat 222 ? 0:00 bash";
        assert!(parse_ps_output(stdout).is_empty());
    }

    #[test]
    fn merge_backends_adds_upstream_models() {
        let backs = merge_backends(
            Vec::new(),
            vec!["huihui-qwen3.5-0.8b-abliterated".to_string()],
        );
        assert_eq!(backs.len(), 1);
        assert!(backs[0].from_upstream);
        assert_eq!(backs[0].port, UPSTREAM_PORT);
        assert_eq!(backs[0].pid, 0);
        assert_eq!(backs[0].name, "huihui-qwen3.5-0.8b-abliterated");
    }

    #[test]
    fn merge_backends_dedups_by_name() {
        let ps = vec![Backend {
            port: 8080,
            name: "foo".to_string(),
            pid: 4242,
            key: "secret".to_string(),
            from_upstream: false,
        }];
        let backs = merge_backends(ps, vec!["foo".to_string(), "bar".to_string()]);
        assert_eq!(backs.len(), 2);
        assert!(!backs[0].from_upstream);
        assert!(backs.iter().any(|b| b.from_upstream && b.name == "bar"));
    }

    #[test]
    fn parses_model_list_response() {
        let json = r#"{"data":[{"id":"a","object":"model"},{"id":"b"}]}"#;
        let v: ModelListResponse = serde_json::from_str(json).expect("valid model list");
        let ids: Vec<String> = v.data.into_iter().map(|m| m.id).collect();
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn sse_lines_are_drained_once_and_partial_tail_retained() {
        // First chunk: one complete event plus the start of another.
        let mut buf = b"data: {\"a\":1}\ndata: {\"b\":".to_vec();
        let lines = take_complete_lines(&mut buf);
        assert_eq!(lines.len(), 1, "only the newline-terminated event is taken");
        assert!(lines[0].contains("\"a\":1"));
        let tail = String::from_utf8_lossy(&buf);
        assert!(
            tail.contains("\"b\":"),
            "partial event stays buffered: {tail:?}"
        );
        assert!(!tail.contains('\n'), "partial tail has no complete line");

        // Completing the partial event yields only that second line; the
        // first must not be re-parsed from a retained tail.
        buf.extend_from_slice(b"2}\n");
        let lines = take_complete_lines(&mut buf);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"b\":2"));
        assert!(buf.is_empty());
    }
}
