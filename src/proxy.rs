//! A small HTTP/1.1 proxy between a worker harness and Ollama, for two jobs:
//! * **measure**: per model request, how much of the prompt repeats the previous request of the same
//!   conversation byte-for-byte (prefix reuse: what lets Ollama skip re-prefilling), the time to the first
//!   response byte, and the usage numbers Ollama reports;
//! * **rewrite**: force thinking off (`thinking: {type: disabled}` / `reasoning_effort: none`). Claude Code
//!   cannot send that itself: omitting `thinking` leaves Ollama's default (on), and Ollama ignores
//!   `budget_tokens` (measured 2026-12-06: budget 1024 still produced 8,000 thinking tokens).
//!
//! Each connection carries one request (`Connection: close` both ways), which every client handles.
//!
//! The upstream may also be **https** (e.g. `https://api.anthropic.com`), to observe a frontier Claude Code
//! session: `ldg proxy --upstream https://api.anthropic.com` then `ANTHROPIC_BASE_URL=http://127.0.0.1:11435
//! claude`. Credentials pass through in headers and are never logged (only body-derived fields are).
//! Opt-in only: if the proxy dies, that session stalls.
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Default)]
pub struct ProxyOpts {
    pub think_off: bool,
    pub log: Option<PathBuf>,
    pub label: String,
}

pub struct Proxy {
    pub url: String,
    stop: Arc<AtomicBool>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

type Convs = Arc<Mutex<HashMap<String, String>>>;

/// Start on an ephemeral localhost port; stops accepting when the returned handle is dropped.
pub fn start(upstream: &str, o: ProxyOpts) -> Result<Proxy> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", l.local_addr()?);
    l.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (st, up) = (stop.clone(), upstream_addr(upstream)?);
    let convs: Convs = Arc::default();
    std::thread::spawn(move || {
        while !st.load(Ordering::Relaxed) {
            match l.accept() {
                Ok((c, _)) => {
                    let (up, o, convs) = (up.clone(), o.clone(), convs.clone());
                    std::thread::spawn(move || {
                        let _ = c.set_nonblocking(false);
                        let _ = handle(c, &up, &o, &convs);
                    });
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    });
    Ok(Proxy { url, stop })
}

/// `ldg run` / `ldg claude --proxy`: run `cmd` with its model traffic routed through a proxy that lives
/// as long as the command, then print a summary of the log. Returns the command's exit code.
pub fn run_with(upstream: &str, think_off: bool, log: Option<PathBuf>, mut cmd: std::process::Command)
                -> Result<i32> {
    let log = log.unwrap_or_else(|| {
        let d = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg/proxy");
        let _ = std::fs::create_dir_all(&d);
        d.join(format!("{}.jsonl", SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)))
    });
    let label = format!("run-{}", std::process::id());
    let p = start(upstream, ProxyOpts { think_off, log: Some(log.clone()), label: label.clone() })?;
    let v1 = format!("{}/v1", p.url);
    // the usual base-URL variables of Anthropic, OpenAI-compatible and Ollama clients
    cmd.env("ANTHROPIC_BASE_URL", &p.url).env("OPENAI_BASE_URL", &v1).env("OPENAI_API_BASE", &v1)
        .env("OLLAMA_HOST", &p.url).env("CODEX_OSS_BASE_URL", &v1);
    eprintln!("[ldg] proxy {} -> {upstream}{}  log: {}", p.url, if think_off { " (thinking off)" } else { "" },
              log.display());
    let code = cmd.status().with_context(|| format!("running {:?}", cmd.get_program()))?.code().unwrap_or(1);
    std::thread::sleep(Duration::from_millis(300)); // let the last request's log line land
    drop(p);
    eprintln!("[ldg] {}", summarize(&log, &label));
    Ok(code)
}

/// One-line summary of a proxy log (only lines with `label`).
pub fn summarize(log: &std::path::Path, label: &str) -> String {
    let lines: Vec<Value> = std::fs::read_to_string(log).unwrap_or_default().lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok()).filter(|v| v["label"] == label).collect();
    if lines.is_empty() {
        return "no model requests went through the proxy".into();
    }
    let kept: Vec<f64> = lines.iter().filter_map(|v| v["prefix_kept"].as_f64()).collect();
    let ttfb: Vec<f64> = lines.iter().filter_map(|v| v["ttfb_s"].as_f64()).collect();
    let sum = |k: &str| lines.iter().map(|v| v["usage"][k].as_u64().unwrap_or(0)).sum::<u64>();
    let (inp, out) = (sum("input_tokens") + sum("prompt_tokens"), sum("output_tokens") + sum("completion_tokens"));
    let (cr, cw) = (sum("cache_read_input_tokens"), sum("cache_creation_input_tokens"));
    let avg = |x: &[f64]| if x.is_empty() { 0.0 } else { x.iter().sum::<f64>() / x.len() as f64 };
    // prefix_kept exists only from a conversation's second request on
    let kept_s = if kept.is_empty() { "n/a (no follow-up requests)".to_string() } else {
        format!("{:.0}% avg (min {:.0}%)", avg(&kept) * 100.0, kept.iter().cloned().fold(1.0, f64::min) * 100.0)
    };
    let mut s = format!("{} requests, prefix kept {kept_s}, first byte {:.1}s avg, tokens in {} out {}",
        lines.len(), avg(&ttfb), inp, out);
    if cr + cw > 0 {
        s += &format!(", cache read {cr} / written {cw} ({:.0}% of input read from cache)",
                      cr as f64 / (cr + cw + sum("input_tokens")).max(1) as f64 * 100.0);
    }
    s
}

/// Foreground mode for `ldg proxy`.
pub fn serve(port: u16, upstream: &str, o: ProxyOpts) -> Result<()> {
    let upstream = upstream.trim_end_matches('/');
    let l = TcpListener::bind(("127.0.0.1", port))?;
    eprintln!("ldg proxy on http://127.0.0.1:{port} -> {upstream} (think_off={})", o.think_off);
    let up = upstream_addr(upstream)?;
    let convs: Convs = Arc::default();
    for c in l.incoming().flatten() {
        let (up, o, convs) = (up.clone(), o.clone(), convs.clone());
        std::thread::spawn(move || { let _ = handle(c, &up, &o, &convs); });
    }
    Ok(())
}

#[derive(Clone)]
enum Upstream {
    /// host:port, raw TCP passthrough (Ollama)
    Http(String),
    /// base URL, forwarded with ureq (TLS); responses are streamed back as they arrive
    Https(String),
}

fn upstream_addr(u: &str) -> Result<Upstream> {
    if u.starts_with("https://") {
        return Ok(Upstream::Https(u.trim_end_matches('/').to_string()));
    }
    let h = u.trim_start_matches("http://").trim_end_matches('/');
    Ok(Upstream::Http(if h.contains(':') { h.to_string() } else { format!("{h}:80") }))
}

fn tls_agent() -> &'static ureq::Agent {
    static A: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    A.get_or_init(|| ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0).build().into())
}

const HOP: &[&str] = &["content-length", "transfer-encoding", "connection", "accept-encoding", "host",
                       "keep-alive", "proxy-connection", "upgrade", "te", "trailer"];

/// Forward one request over TLS and stream the response to the client. Returns time to first byte and
/// the response tail (for usage numbers).
fn forward_https(base: &str, start: &str, headers: &[(String, String)], body: Vec<u8>, c: &mut TcpStream,
                 t0: Instant) -> Result<(Option<f64>, Vec<u8>)> {
    let mut it = start.split_whitespace();
    let (method, path) = (it.next().unwrap_or("GET"), it.next().unwrap_or("/"));
    let mut b = ureq::http::Request::builder().method(method).uri(format!("{base}{path}"));
    for (k, v) in headers {
        if !HOP.contains(&k.to_ascii_lowercase().as_str()) {
            b = b.header(k, v);
        }
    }
    let resp = if body.is_empty() { tls_agent().run(b.body(())?)? } else { tls_agent().run(b.body(body)?)? };
    let st = resp.status();
    let mut head = format!("HTTP/1.1 {} {}\r\n", st.as_u16(), st.canonical_reason().unwrap_or(""));
    for (k, v) in resp.headers() {
        let lk = k.as_str().to_ascii_lowercase();
        // ureq already decoded gzip and de-chunked: drop framing/encoding headers, close delimits the body
        if HOP.contains(&lk.as_str()) || lk == "content-encoding" {
            continue;
        }
        head += &format!("{}: {}\r\n", k, v.to_str().unwrap_or(""));
    }
    head += "Connection: close\r\n\r\n";
    c.write_all(head.as_bytes())?;
    let mut r = resp.into_body().into_with_config().limit(u64::MAX).reader();
    let mut buf = [0u8; 16384];
    let (mut first, mut tail) = (None, vec![]);
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        first.get_or_insert_with(|| t0.elapsed().as_secs_f64());
        c.write_all(&buf[..n])?;
        c.flush()?;
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 65536 {
            tail.drain(..tail.len() - 32768);
        }
    }
    Ok((first, tail))
}

fn read_head(r: &mut impl BufRead) -> Result<Option<(String, Vec<(String, String)>)>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let start = line.trim_end().to_string();
    let mut headers = vec![];
    loop {
        line.clear();
        r.read_line(&mut line)?;
        let t = line.trim_end();
        if t.is_empty() {
            break;
        }
        if let Some((k, v)) = t.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    Ok(Some((start, headers)))
}

fn header<'a>(h: &'a [(String, String)], k: &str) -> Option<&'a str> {
    h.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str())
}

fn read_body(r: &mut impl BufRead, h: &[(String, String)]) -> Result<Vec<u8>> {
    let mut body = vec![];
    if header(h, "transfer-encoding").is_some_and(|v| v.contains("chunked")) {
        loop {
            let mut size = String::new();
            r.read_line(&mut size)?;
            let n = usize::from_str_radix(size.trim().split(';').next().unwrap_or("0"), 16)?;
            if n == 0 {
                let mut end = String::new();
                r.read_line(&mut end)?;
                break;
            }
            let mut chunk = vec![0; n + 2];
            r.read_exact(&mut chunk)?;
            body.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(n) = header(h, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        body.resize(n, 0);
        r.read_exact(&mut body)?;
    }
    Ok(body)
}

/// Drop differences that don't change the prompt the model sees: Anthropic `cache_control` breakpoints
/// (Claude Code moves them to the newest message every turn) and the two spellings of text content
/// (`"content": "x"` vs `[{"type":"text","text":"x"}]`; Claude Code switches between them).
fn strip_volatile(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().filter(|(k, _)| k.as_str() != "cache_control")
            .map(|(k, v)| {
                let v = match (k.as_str(), v) {
                    ("content", Value::String(t)) => json!([{"type": "text", "text": t}]),
                    _ => v.clone(),
                };
                (k.clone(), strip_volatile(&v))
            }).collect()),
        Value::Array(a) => Value::Array(a.iter().map(strip_volatile).collect()),
        _ => v.clone(),
    }
}

/// The prompt as the model sees it, serialised in a stable order: system, tools, then messages.
fn prompt_text(b: &Value) -> String {
    let b = &strip_volatile(b);
    let mut s = String::new();
    for k in ["system", "instructions", "tools"] {
        if !b[k].is_null() {
            s += &b[k].to_string();
        }
    }
    for k in ["messages", "input"] {
        if let Some(a) = b[k].as_array() {
            for m in a {
                s += &m.to_string();
            }
        }
    }
    s
}

fn first_user(b: &Value) -> String {
    let msgs = b["messages"].as_array().or(b["input"].as_array());
    msgs.and_then(|a| a.iter().find(|m| m["role"] == "user")).map(|m| m.to_string()).unwrap_or_default()
}

fn common_prefix(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

fn rewrite(path: &str, b: &mut Value, think_off: bool) {
    if !think_off {
        return;
    }
    if path.contains("/messages") {
        b["thinking"] = json!({"type": "disabled"});
        if let Some(o) = b.as_object_mut() {
            o.remove("output_config");
        }
    } else if path.contains("/chat/completions") || path.contains("/responses") {
        b["reasoning_effort"] = json!("none");
        if path.contains("/responses") {
            b["reasoning"] = json!({"effort": "none"});
        }
    }
}

fn usage_from(tail: &str) -> Value {
    // last occurrence of each usage counter in the (possibly streamed) response
    let mut u = serde_json::Map::new();
    for k in ["input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens",
              "prompt_tokens", "completion_tokens", "cached_tokens"] {
        let pat = format!("\"{k}\":");
        if let Some(i) = tail.rfind(&pat) {
            let n: String = tail[i + pat.len()..].trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(v) = n.parse::<u64>() {
                u.insert(k.into(), v.into());
            }
        }
    }
    Value::Object(u)
}

fn handle(client: TcpStream, up: &Upstream, o: &ProxyOpts, convs: &Convs) -> Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(600)))?;
    let mut r = BufReader::new(client.try_clone()?);
    let Some((start, headers)) = read_head(&mut r)? else { return Ok(()) };
    let mut body = read_body(&mut r, &headers)?;
    let path = start.split_whitespace().nth(1).unwrap_or("").to_string();
    let mut rec = None;
    if let Ok(mut v) = serde_json::from_slice::<Value>(&body) {
        let model_call = v.get("messages").is_some() || v.get("input").is_some();
        if model_call {
            rewrite(&path, &mut v, o.think_off);
            body = serde_json::to_vec(&v)?;
            // debugging aid, opt-in: full request bodies (they contain the conversation) to a local dir
            if let Ok(dir) = std::env::var("LDG_PROXY_DUMP") {
                let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let _ = std::fs::create_dir_all(&dir);
                let _ = std::fs::write(PathBuf::from(dir).join(format!("{n}.json")), &body);
            }
            let text = prompt_text(&v);
            let key = first_user(&v);
            let mut cv = convs.lock().unwrap();
            let prev = cv.get(&key).cloned().unwrap_or_default();
            let reuse = common_prefix(&prev, &text);
            cv.insert(key, text.clone());
            rec = Some(json!({"label": o.label, "path": path, "prompt_chars": text.len(),
                              "prev_chars": prev.len(), "reused_chars": reuse,
                              // of what the previous request sent, how much survived unchanged at the front
                              "prefix_kept": if prev.is_empty() { Value::Null } else { json!((reuse as f64 / prev.len() as f64 * 1000.0).round() / 1000.0) },
                              "thinking": v.get("thinking").cloned().unwrap_or(Value::Null),
                              "reasoning_effort": v.get("reasoning_effort").cloned().unwrap_or(Value::Null)}));
        }
    }
    let t0 = Instant::now();
    let (first, tail) = match up {
        Upstream::Https(base) => {
            let mut c = client;
            forward_https(base, &start, &headers, body, &mut c, t0)?
        }
        Upstream::Http(addr) => forward_http(addr, &start, &headers, &body, client, t0)?,
    };
    if let (Some(mut rec), Some(log)) = (rec, &o.log) {
        rec["ttfb_s"] = json!(first.map(|x| (x * 100.0).round() / 100.0));
        rec["total_s"] = json!((t0.elapsed().as_secs_f64() * 100.0).round() / 100.0);
        rec["usage"] = usage_from(&String::from_utf8_lossy(&tail));
        rec["ts"] = json!(SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = writeln!(f, "{rec}");
        }
    }
    Ok(())
}

fn forward_http(up: &str, start: &str, headers: &[(String, String)], body: &[u8], client: TcpStream, t0: Instant)
                -> Result<(Option<f64>, Vec<u8>)> {
    let mut u = TcpStream::connect(up).with_context(|| format!("proxy upstream {up}"))?;
    let mut req = format!("{start}\r\n");
    for (k, v) in headers {
        let lk = k.to_ascii_lowercase();
        if lk == "content-length" || lk == "transfer-encoding" || lk == "connection" || lk == "accept-encoding" {
            continue;
        }
        req += &format!("{k}: {v}\r\n");
    }
    req += &format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    u.write_all(req.as_bytes())?;
    u.write_all(body)?;
    let mut c = client;
    let mut buf = [0u8; 16384];
    let mut first: Option<f64> = None;
    let mut tail: Vec<u8> = vec![];
    loop {
        let n = u.read(&mut buf)?;
        if n == 0 {
            break;
        }
        first.get_or_insert_with(|| t0.elapsed().as_secs_f64());
        c.write_all(&buf[..n])?;
        tail.extend_from_slice(&buf[..n]);
        if tail.len() > 65536 {
            tail.drain(..tail.len() - 32768);
        }
    }
    let _ = c.flush();
    Ok((first, tail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_thinking() {
        let mut a = json!({"messages": [], "thinking": {"type": "adaptive"}, "output_config": {"effort": "high"}});
        rewrite("/v1/messages?beta=true", &mut a, true);
        assert_eq!(a["thinking"]["type"], "disabled");
        assert!(a.get("output_config").is_none());
        let mut o = json!({"messages": []});
        rewrite("/v1/chat/completions", &mut o, true);
        assert_eq!(o["reasoning_effort"], "none");
    }

    #[test]
    fn usage_and_prefix() {
        let u = usage_from(r#"data: {"usage":{"input_tokens": 120,"output_tokens":7}}"#);
        assert_eq!((u["input_tokens"].as_u64(), u["output_tokens"].as_u64()), (Some(120), Some(7)));
        assert_eq!(common_prefix("abcdef", "abcxyz"), 3);
        let a = json!({"messages": [{"role": "user", "content": [{"type": "text", "text": "x", "cache_control": {"type": "ephemeral"}}]}]});
        let b = json!({"messages": [{"role": "user", "content": "x"}, {"role": "assistant", "content": "y"}]});
        assert!(prompt_text(&b).starts_with(&prompt_text(&a)));
    }
}
