//! A small HTTP/1.1 proxy between a worker harness and Ollama, for two jobs:
//! * **measure**: per model request, how much of the prompt repeats the previous request of the same
//!   conversation byte-for-byte (prefix reuse: what lets Ollama skip re-prefilling), the time to the first
//!   response byte, and the usage numbers Ollama reports;
//! * **rewrite**: force thinking off (`thinking: {type: disabled}` / `reasoning_effort: none`). Claude Code
//!   cannot send that itself: omitting `thinking` leaves Ollama's default (on), and Ollama ignores
//!   `budget_tokens` (a finite budget does not cap the thinking: 1024 still produced 8,000 thinking tokens).
//!
//! Each connection carries one request (`Connection: close` both ways), which every client handles.
//!
//! The upstream may also be **https** (e.g. `https://api.anthropic.com`), to observe a frontier Claude Code
//! session: `ldg proxy serve --upstream https://api.anthropic.com` then `ANTHROPIC_BASE_URL=http://127.0.0.1:11435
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

type RequestLine = (String, Vec<(String, String)>);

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

/// `ldg proxy run` / `ldg claude --proxy`: run `cmd` with its model traffic routed through a proxy that lives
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
    /// host:port and base path ("" or "/v1"), raw TCP passthrough (Ollama)
    Http(String, String),
    /// base URL, forwarded with ureq (TLS); responses are streamed back as they arrive
    Https(String),
}

fn upstream_addr(u: &str) -> Result<Upstream> {
    if u.starts_with("https://") {
        return Ok(Upstream::Https(u.trim_end_matches('/').to_string()));
    }
    let rest = u.trim_start_matches("http://").trim_end_matches('/');
    // the base path is not part of the TCP address: it prefixes every request target, as for https
    let (h, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    let port_given = h.rsplit_once(':').is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    Ok(Upstream::Http(if port_given { h.to_string() } else { format!("{h}:80") }, path.to_string()))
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

fn read_head(r: &mut impl BufRead) -> Result<Option<RequestLine>> {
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
            let mut cv = convs.lock().unwrap_or_else(|e| e.into_inner());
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
        Upstream::Http(addr, base) => {
            let start = if base.is_empty() { start } else { prefix_target(&start, base) };
            forward_http(addr, &start, &headers, &body, client, t0)?
        }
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

/// Request line with `base` put before its target: "POST /api/chat HTTP/1.1" -> "POST /v1/api/chat HTTP/1.1".
fn prefix_target(start: &str, base: &str) -> String {
    let mut it = start.splitn(3, ' ');
    match (it.next(), it.next(), it.next()) {
        (Some(m), Some(t), Some(v)) if t.starts_with('/') => format!("{m} {base}{t} {v}"),
        _ => start.to_string(),
    }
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
    use std::io::Cursor;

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


    // ─── upstream_addr ───────────────────────────────────────────────────

    #[test]
    fn upstream_addr_http_simple() {
        let u = upstream_addr("http://localhost:11434").unwrap();
        match u {
            Upstream::Http(h, _) => assert_eq!(h, "localhost:11434"),
            _ => panic!("expected Http"),
        }
    }

    #[test]
    fn upstream_addr_https_simple() {
        let u = upstream_addr("https://api.anthropic.com").unwrap();
        match u {
            Upstream::Https(h) => assert_eq!(h, "https://api.anthropic.com"),
            _ => panic!("expected Https"),
        }
    }

    #[test]
    fn upstream_addr_no_port_http_defaults_to_80() {
        let u = upstream_addr("http://example.com").unwrap();
        match u {
            Upstream::Http(h, _) => assert_eq!(h, "example.com:80"),
            _ => panic!("expected Http"),
        }
    }

    #[test]
    fn upstream_addr_https_no_trailing_slash() {
        let u = upstream_addr("https://api.anthropic.com/").unwrap();
        match u {
            Upstream::Https(h) => assert_eq!(h, "https://api.anthropic.com"),
            _ => panic!("expected Https"),
        }
    }

    #[test]
    fn upstream_addr_http_no_trailing_slash() {
        let u = upstream_addr("http://localhost:11434/").unwrap();
        match u {
            Upstream::Http(h, _) => assert_eq!(h, "localhost:11434"),
            _ => panic!("expected Http"),
        }
    }

    #[test]
    fn upstream_addr_https_preserves_path_in_url() {
        let u = upstream_addr("https://api.example.com/v1").unwrap();
        match u {
            Upstream::Https(h) => assert_eq!(h, "https://api.example.com/v1"),
            _ => panic!("expected Https"),
        }
    }

    #[test]
    fn upstream_addr_http_with_path() {
        let u = upstream_addr("http://localhost:11434/v1").unwrap();
        match u {
            Upstream::Http(h, p) => assert_eq!((h.as_str(), p.as_str()), ("localhost:11434", "/v1")),
            _ => panic!("expected Http"),
        }
    }

    #[test]
    fn upstream_addr_http_path_without_port_and_ipv6() {
        match upstream_addr("http://example.com/base").unwrap() {
            Upstream::Http(h, p) => assert_eq!((h.as_str(), p.as_str()), ("example.com:80", "/base")),
            _ => panic!("expected Http"),
        }
        match upstream_addr("http://[::1]").unwrap() {
            Upstream::Http(h, _) => assert_eq!(h, "[::1]:80"),
            _ => panic!("expected Http"),
        }
    }

    #[test]
    fn prefix_target_puts_base_before_the_path() {
        assert_eq!(prefix_target("POST /api/chat HTTP/1.1", "/v1"), "POST /v1/api/chat HTTP/1.1");
        assert_eq!(prefix_target("garbage", "/v1"), "garbage");
    }

    // ─── read_head ───────────────────────────────────────────────────────

    #[test]
    fn read_head_basic_request_line() {
        let data = "POST /v1/messages HTTP/1.1\r\n";
        let mut cursor = Cursor::new(data.as_bytes());
        let result = read_head(&mut cursor).unwrap();
        assert!(result.is_some());
        let (start, headers) = result.unwrap();
        assert_eq!(start, "POST /v1/messages HTTP/1.1");
        assert!(headers.is_empty());
    }

    #[test]
    fn read_head_with_headers() {
        let data = "POST /v1/messages HTTP/1.1\r\nContent-Type: application/json\r\nHost: localhost\r\n\r\n";
        let mut cursor = Cursor::new(data.as_bytes());
        let result = read_head(&mut cursor).unwrap();
        let (start, headers) = result.unwrap();
        assert_eq!(start, "POST /v1/messages HTTP/1.1");
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0].0, "Content-Type");
        assert_eq!(headers[0].1, "application/json");
        assert_eq!(headers[1].0, "Host");
        assert_eq!(headers[1].1, "localhost");
    }

    #[test]
    fn read_head_empty_input_returns_none() {
        let data = "";
        let mut cursor = Cursor::new(data.as_bytes());
        let result = read_head(&mut cursor).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn read_head_header_case_insensitive() {
        let data = "POST /v1/messages HTTP/1.1\r\ncontent-type: application/json\r\nHOST: localhost\r\n\r\n";
        let mut cursor = Cursor::new(data.as_bytes());
        let result = read_head(&mut cursor).unwrap();
        let (_start, headers) = result.unwrap();
        assert!(header(&headers, "Content-Type").is_some());
        assert!(header(&headers, "host").is_some());
    }

    #[test]
    fn read_head_multiple_headers() {
        let data = "GET / HTTP/1.1\r\nA: 1\r\nB: 2\r\nC: 3\r\n\r\n";
        let mut cursor = Cursor::new(data.as_bytes());
        let result = read_head(&mut cursor).unwrap();
        let (_start, headers) = result.unwrap();
        assert_eq!(headers.len(), 3);
    }

    #[test]
    fn read_head_header_without_colon() {
        let data = "GET / HTTP/1.1\r\nBadHeader\r\n\r\n";
        let mut cursor = Cursor::new(data.as_bytes());
        let result = read_head(&mut cursor).unwrap();
        let (_start, headers) = result.unwrap();
        assert!(headers.is_empty());
    }

    // ─── read_body ───────────────────────────────────────────────────────

    #[test]
    fn read_body_content_length() {
        let headers = vec![("Content-Length".to_string(), "5".to_string())];
        let data = b"hello";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert_eq!(body, b"hello".to_vec());
    }

    #[test]
    fn read_body_content_length_zero() {
        let headers = vec![("Content-Length".to_string(), "0".to_string())];
        let data = b"";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert!(body.is_empty());
    }

    #[test]
    fn read_body_missing_content_length() {
        let headers: Vec<(String, String)> = vec![];
        let data = b"hello";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert!(body.is_empty());
    }

    #[test]
    fn read_body_chunked_transfer_encoding() {
        // Chunked: "5\r\nhello\r\n0\r\n\r\n" => body = "hello"
        let headers = vec![("Transfer-Encoding".to_string(), "chunked".to_string())];
        let data = b"5\r\nhello\r\n0\r\n\r\n";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert_eq!(body, b"hello".to_vec());
    }

    #[test]
    fn read_body_chunked_multiple_chunks() {
        // "3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n" => body = "abcdef"
        let headers = vec![("Transfer-Encoding".to_string(), "chunked".to_string())];
        let data = b"3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert_eq!(body, b"abcdef".to_vec());
    }

    #[test]
    fn read_body_chunked_with_trailing_params() {
        // "5;foo=bar\r\nhello\r\n0\r\n\r\n" => body = "hello"
        let headers = vec![("Transfer-Encoding".to_string(), "chunked".to_string())];
        let data = b"5;foo=bar\r\nhello\r\n0\r\n\r\n";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert_eq!(body, b"hello".to_vec());
    }

    #[test]
    fn read_body_content_length_overrides_chunked() {
        // When both exist, chunked is checked first per the code
        let headers = vec![
            ("Transfer-Encoding".to_string(), "chunked".to_string()),
            ("Content-Length".to_string(), "5".to_string()),
        ];
        let data = b"5\r\nhello\r\n0\r\n\r\n";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert_eq!(body, b"hello".to_vec());
    }

    #[test]
    fn read_body_content_length_large() {
        let headers = vec![("Content-Length".to_string(), "10".to_string())];
        let data = b"0123456789";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert_eq!(body.len(), 10);
    }

    #[test]
    fn read_body_header_case_insensitive() {
        let headers = vec![("content-length".to_string(), "5".to_string())];
        let data = b"hello";
        let mut cursor = Cursor::new(data);
        let body = read_body(&mut cursor, &headers).unwrap();
        assert_eq!(body, b"hello".to_vec());
    }

    // ─── strip_volatile ──────────────────────────────────────────────────

    #[test]
    fn strip_volatile_removes_cache_control() {
        let v = json!({"content": "test", "cache_control": {"type": "ephemeral"}});
        let result = strip_volatile(&v);
        assert!(result.get("cache_control").is_none());
        // content string gets normalized to array form
        assert!(result["content"].is_array());
        assert_eq!(result["content"][0]["text"], "test");
    }

    #[test]
    fn strip_volatile_normalizes_string_content() {
        let v = json!({"content": "hello world"});
        let result = strip_volatile(&v);
        assert!(result["content"].is_array());
        assert_eq!(result["content"][0]["text"], "hello world");
    }

    #[test]
    fn strip_volatile_leaves_array_content_unchanged() {
        let v = json!({"content": [{"type": "text", "text": "hi"}]});
        let result = strip_volatile(&v);
        assert!(result["content"].is_array());
    }

    #[test]
    fn strip_volatile_nested_objects() {
        let v = json!({"outer": {"inner": {"cache_control": {"type": "eph"}}}});
        let result = strip_volatile(&v);
        assert!(result["outer"]["inner"].get("cache_control").is_none());
    }

    #[test]
    fn strip_volatile_handles_array() {
        let v = json!([{"cache_control": {"type": "eph"}, "val": 1}]);
        let result = strip_volatile(&v);
        assert!(result[0].get("cache_control").is_none());
        assert_eq!(result[0]["val"], 1);
    }

    #[test]
    fn strip_volatile_primitives_pass_through() {
        let v = json!(42);
        let result = strip_volatile(&v);
        assert_eq!(result, 42);
    }

    // ─── prompt_text ─────────────────────────────────────────────────────

    #[test]
    fn prompt_text_messages() {
        let v = json!({"messages": [{"role": "user", "content": "hello"}]});
        let text = prompt_text(&v);
        assert!(text.contains("hello"));
    }

    #[test]
    fn prompt_text_system_and_messages() {
        let v = json!({
            "system": "sys text",
            "messages": [{"role": "user", "content": "msg"}]
        });
        let text = prompt_text(&v);
        assert!(text.contains("sys text"));
        assert!(text.contains("msg"));
    }

    #[test]
    fn prompt_text_input_field() {
        let v = json!({"input": [{"role": "user", "content": "x"}]});
        let text = prompt_text(&v);
        assert!(text.contains("x"));
    }

    #[test]
    fn prompt_text_empty_body() {
        let v = json!({});
        let text = prompt_text(&v);
        assert!(text.is_empty());
    }

    #[test]
    fn prompt_text_instructions_and_tools() {
        let v = json!({
            "instructions": "instr",
            "tools": ["tool1"],
            "messages": []
        });
        let text = prompt_text(&v);
        assert!(text.contains("instr"));
        assert!(text.contains("tool1"));
    }

    // ─── first_user ──────────────────────────────────────────────────────

    #[test]
    fn first_user_finds_user_role() {
        let v = json!({"messages": [
            {"role": "assistant", "content": "hi"},
            {"role": "user", "content": "hello"}
        ]});
        let text = first_user(&v);
        assert!(text.contains("hello"));
    }

    #[test]
    fn first_user_no_user_returns_empty() {
        let v = json!({"messages": [
            {"role": "assistant", "content": "hi"}
        ]});
        let text = first_user(&v);
        assert!(text.is_empty());
    }

    #[test]
    fn first_user_no_messages_returns_empty() {
        let v = json!({});
        let text = first_user(&v);
        assert!(text.is_empty());
    }

    #[test]
    fn first_user_input_field() {
        let v = json!({"input": [
            {"role": "user", "content": "from input"}
        ]});
        let text = first_user(&v);
        assert!(text.contains("from input"));
    }

    // ─── common_prefix ───────────────────────────────────────────────────

    #[test]
    fn common_prefix_empty_strings() {
        assert_eq!(common_prefix("", ""), 0);
    }

    #[test]
    fn common_prefix_empty_vs_nonempty() {
        assert_eq!(common_prefix("", "abc"), 0);
        assert_eq!(common_prefix("abc", ""), 0);
    }

    #[test]
    fn common_prefix_exact_match() {
        assert_eq!(common_prefix("abc", "abc"), 3);
    }

    #[test]
    fn common_prefix_no_match() {
        assert_eq!(common_prefix("abc", "xyz"), 0);
    }

    #[test]
    fn common_prefix_unicode_no_split_multi_byte() {
        // "café" in UTF-8 is 4 bytes: 0x63 0x61 0x66 0xED 0xA0 0x8D
        // "caf\u{0301}\u{0302}" would be different bytes
        let a = "café";
        let b = "caf\u{0301}x";
        // café = c a f é (é is 2 bytes: 0xC3 0xA9)
        // caf + combining acute (3 bytes: 0xCB 0x81) + x
        // The first 3 bytes (c,a,f) match, then é (0xC3) vs combining acute (0xCB) differ
        assert_eq!(common_prefix(a, b), 3);
    }

    #[test]
    fn common_prefix_multi_byte_exact_match() {
        let a = "日本語";
        let b = "日本語";
        assert_eq!(common_prefix(a, b), 9); // 3 chars × 3 bytes each
    }

    #[test]
    fn common_prefix_multi_byte_partial() {
        let a = "日本語";
        let b = "日中本";
        // '日' matches, '本' (0xE6) vs '中' (0xE4) differ
        assert_eq!(common_prefix(a, b), 3);
    }

    #[test]
    fn common_prefix_boundary_zero_length() {
        assert_eq!(common_prefix("a", "a"), 1);
    }

    // ─── rewrite ─────────────────────────────────────────────────────────

    #[test]
    fn rewrite_messages_sets_thinking_disabled() {
        let mut v = json!({"messages": []});
        rewrite("/v1/messages", &mut v, true);
        assert_eq!(v["thinking"]["type"], "disabled");
    }

    #[test]
    fn rewrite_messages_removes_output_config() {
        let mut v = json!({"messages": [], "output_config": {"effort": "high"}});
        rewrite("/v1/messages", &mut v, true);
        assert!(v.get("output_config").is_none());
    }

    #[test]
    fn rewrite_chat_completions_sets_reasoning_effort() {
        let mut v = json!({"messages": []});
        rewrite("/v1/chat/completions", &mut v, true);
        assert_eq!(v["reasoning_effort"], "none");
    }

    #[test]
    fn rewrite_responses_sets_both_reasoning_effort_and_reasoning() {
        let mut v = json!({"messages": []});
        rewrite("/v1/responses", &mut v, true);
        assert_eq!(v["reasoning_effort"], "none");
        assert_eq!(v["reasoning"]["effort"], "none");
    }

    #[test]
    fn rewrite_no_effect_when_think_off_false() {
        let mut v = json!({"messages": [], "thinking": {"type": "adaptive"}});
        rewrite("/v1/messages", &mut v, false);
        assert_eq!(v["thinking"]["type"], "adaptive");
    }

    #[test]
    fn rewrite_non_matching_path_untouched() {
        let mut v = json!({"messages": []});
        rewrite("/health", &mut v, true);
        assert!(v.get("thinking").is_none());
        assert!(v.get("reasoning_effort").is_none());
    }

    #[test]
    fn rewrite_messages_path_with_query() {
        let mut v = json!({"messages": []});
        rewrite("/v1/messages?beta=true&cache=true", &mut v, true);
        assert_eq!(v["thinking"]["type"], "disabled");
    }

    #[test]
    fn rewrite_chat_completions_path_with_query() {
        let mut v = json!({"messages": []});
        rewrite("/v1/chat/completions?stream=true", &mut v, true);
        assert_eq!(v["reasoning_effort"], "none");
    }

    // ─── usage_from ──────────────────────────────────────────────────────

    #[test]
    fn usage_from_with_usage() {
        let tail = r#"data: {"usage":{"input_tokens":100,"output_tokens":50}}"#;
        let u = usage_from(tail);
        assert_eq!(u["input_tokens"].as_u64(), Some(100));
        assert_eq!(u["output_tokens"].as_u64(), Some(50));
    }

    #[test]
    fn usage_from_without_usage() {
        let tail = r#"data: {"content":"hello"}"#;
        let u = usage_from(tail);
        assert!(u.as_object().unwrap().is_empty());
    }

    #[test]
    fn usage_from_malformed_json() {
        let tail = r#"data: {broken}"#;
        let u = usage_from(tail);
        // rfind will not find the key pattern, so empty
        assert!(u.as_object().unwrap().is_empty());
    }

    #[test]
    fn usage_from_last_occurrence_wins() {
        let tail = r#"data: {"usage":{"input_tokens":10}} data: {"usage":{"input_tokens":20}}"#;
        let u = usage_from(tail);
        assert_eq!(u["input_tokens"].as_u64(), Some(20));
    }

    #[test]
    fn usage_from_all_keys() {
        let tail = r#"data: {"usage":{"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":4,"prompt_tokens":5,"completion_tokens":6,"cached_tokens":7}}"#;
        let u = usage_from(tail);
        assert_eq!(u["input_tokens"].as_u64(), Some(1));
        assert_eq!(u["output_tokens"].as_u64(), Some(2));
        assert_eq!(u["cache_read_input_tokens"].as_u64(), Some(3));
        assert_eq!(u["cache_creation_input_tokens"].as_u64(), Some(4));
        assert_eq!(u["prompt_tokens"].as_u64(), Some(5));
        assert_eq!(u["completion_tokens"].as_u64(), Some(6));
        assert_eq!(u["cached_tokens"].as_u64(), Some(7));
    }

    #[test]
    fn usage_from_empty_string() {
        let u = usage_from("");
        assert!(u.as_object().unwrap().is_empty());
    }

    #[test]
    fn usage_from_streamed_response() {
        let tail = r#"data: {"delta":"hi"}\ndata: {"usage":{"output_tokens":5}}"#;
        let u = usage_from(tail);
        assert_eq!(u["output_tokens"].as_u64(), Some(5));
    }

    #[test]
    fn usage_from_non_numeric_value() {
        let tail = r#"data: {"usage":{"input_tokens":"not a number"}}"#;
        let u = usage_from(tail);
        // "not a number" starts with 'n' which is not ascii_digit, so empty
        assert!(u.as_object().unwrap().is_empty());
    }

    // ─── summarize ───────────────────────────────────────────────────────

    #[test]
    fn summarize_empty_log() {
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-empty-{}", std::process::id()));
        std::fs::write(&tmp, "").unwrap();
        let result = summarize(&tmp, "any-label");
        assert!(result.contains("no model requests"));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn summarize_no_matching_label() {
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-nomatch-{}", std::process::id()));
        let line = r#"{"label":"other","prefix_kept":50.0,"ttfb_s":0.5,"usage":{"input_tokens":10}}"#;
        std::fs::write(&tmp, line).unwrap();
        let result = summarize(&tmp, "my-label");
        assert!(result.contains("no model requests"));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn summarize_one_request() {
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-one-{}", std::process::id()));
        let line = r#"{"label":"my-label","prefix_kept":75.0,"ttfb_s":0.3,"usage":{"input_tokens":100,"output_tokens":50}}"#;
        std::fs::write(&tmp, line).unwrap();
        let result = summarize(&tmp, "my-label");
        assert!(result.contains("1 requests"));
        assert!(result.contains("tokens in 100 out 50"));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn summarize_multiple_requests() {
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-multi-{}", std::process::id()));
        let line1 = r#"{"label":"my-label","prefix_kept":80.0,"ttfb_s":0.2,"usage":{"input_tokens":100,"output_tokens":50}}"#;
        let line2 = r#"{"label":"my-label","prefix_kept":90.0,"ttfb_s":0.4,"usage":{"input_tokens":200,"output_tokens":100}}"#;
        std::fs::write(&tmp, format!("{}\n{}", line1, line2)).unwrap();
        let result = summarize(&tmp, "my-label");
        assert!(result.contains("2 requests"));
        assert!(result.contains("tokens in 300 out 150"));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn summarize_with_cache_info() {
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-cache-{}", std::process::id()));
        let line = r#"{"label":"my-label","prefix_kept":50.0,"ttfb_s":0.1,"usage":{"cache_read_input_tokens":40,"cache_creation_input_tokens":10,"input_tokens":50}}"#;
        std::fs::write(&tmp, line).unwrap();
        let result = summarize(&tmp, "my-label");
        assert!(result.contains("cache read 40 / written 10"));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn summarize_no_prefix_kept() {
        // First request in a conversation has no prefix_kept
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-noprefix-{}", std::process::id()));
        let line = r#"{"label":"my-label","ttfb_s":0.1,"usage":{"input_tokens":100}}"#;
        std::fs::write(&tmp, line).unwrap();
        let result = summarize(&tmp, "my-label");
        assert!(result.contains("n/a (no follow-up requests)"));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn summarize_malformed_lines_ignored() {
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-malformed-{}", std::process::id()));
        let line1 = r#"not-json"#;
        let line2 = r#"{"label":"my-label","prefix_kept":50.0,"ttfb_s":0.1,"usage":{"input_tokens":10}}"#;
        std::fs::write(&tmp, format!("{}\n{}", line1, line2)).unwrap();
        let result = summarize(&tmp, "my-label");
        assert!(result.contains("1 requests"));
        std::fs::remove_file(&tmp).ok();
    }

    #[test]
    fn summarize_partial_json_fields() {
        let tmp = std::env::temp_dir().join(format!("ldg-summarize-partial-{}", std::process::id()));
        // Missing prefix_kept and ttfb_s, only has label and usage
        let line = r#"{"label":"my-label","usage":{"input_tokens":5,"output_tokens":3}}"#;
        std::fs::write(&tmp, line).unwrap();
        let result = summarize(&tmp, "my-label");
        assert!(result.contains("1 requests"));
        assert!(result.contains("tokens in 5 out 3"));
        std::fs::remove_file(&tmp).ok();
    }

    // ─── header helper ───────────────────────────────────────────────────

    #[test]
    fn header_case_insensitive_lookup() {
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Host".to_string(), "localhost".to_string()),
        ];
        assert_eq!(header(&headers, "content-type"), Some("application/json"));
        assert_eq!(header(&headers, "HOST"), Some("localhost"));
        assert_eq!(header(&headers, "x-missing"), None);
    }

    #[test]
    fn header_empty_headers() {
        let headers: Vec<(String, String)> = vec![];
        assert!(header(&headers, "anything").is_none());
    }

    #[test]
    fn header_value_with_colon() {
        let headers = vec![("Authorization".to_string(), "Bearer token:with:colons".to_string())];
        assert_eq!(header(&headers, "authorization"), Some("Bearer token:with:colons"));
    }
}
