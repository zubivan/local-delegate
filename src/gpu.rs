//! GPU gate: a machine-wide FIFO queue in front of local model work (design: docs/gpu-gate.md).
//! Slots are flock'ed files, so a crashed holder never blocks the gate; waiters queue as ticket files and only the
//! oldest live ticket may take slots.
use crate::progress::fmt_secs;
use serde_json::{Value, json};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Shared: one slot (normal tasks). Exclusive: all slots (benchmarks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Shared,
    Exclusive,
}

/// A slot holder or a queued waiter, as stored in `slot-<i>.json` / `queue/<ticket>.json`: {"pid", "label", "since"}.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub label: String,
    /// unix seconds
    pub since: u64,
}

/// Passed to `on_wait` while queued: `position` is 1 when this waiter is next in line.
#[derive(Debug, Clone)]
pub struct WaitInfo {
    pub position: usize,
    pub holders: Vec<Holder>,
    pub waited: Duration,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// current slot holders (live locks only)
    pub holders: Vec<Holder>,
    /// live waiters, first in line first
    pub queue: Vec<Holder>,
}

#[derive(Debug)]
pub enum GateError {
    Timeout { waited: Duration, holders: Vec<Holder> },
    Io(std::io::Error),
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateError::Timeout { waited, holders } => {
                write!(f, "GPU busy: waited {} for a slot", fmt_secs(waited.as_secs()))?;
                let h = dedup(holders);
                if !h.is_empty() {
                    let who: Vec<String> = h.iter().map(|h| format!("{:?} (pid {}, running {})", h.label, h.pid,
                                                                     fmt_secs(now().saturating_sub(h.since)))).collect();
                    write!(f, "; held by {}", who.join(", "))?;
                }
                Ok(())
            }
            GateError::Io(e) => write!(f, "GPU gate: {e}"),
        }
    }
}

impl std::error::Error for GateError {}

impl From<std::io::Error> for GateError {
    fn from(e: std::io::Error) -> Self {
        GateError::Io(e)
    }
}

pub struct Gate {
    pub dir: PathBuf,
    pub slots: usize,
    /// how often a waiter retries (default 250 ms)
    pub poll: Duration,
    /// how often `on_wait` is called while waiting (default 5 s); it is also called once right after queueing
    pub report_every: Duration,
}

/// Gate dirs this process holds exclusively: acquires on them are re-entrant no-ops (bench calls task_run in-process).
static EXCLUSIVE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static SEQ: AtomicU64 = AtomicU64::new(0);

/// Held slot(s); dropping it releases them and deletes their `slot-<i>.json`. A no-op guard (gate disabled, or
/// re-entrant acquire inside a process that holds the same gate exclusively) holds nothing.
pub struct Guard {
    held: Vec<(PathBuf, File)>,
    exclusive: Option<PathBuf>,
}

impl Guard {
    pub fn noop() -> Guard {
        Guard { held: vec![], exclusive: None }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        // un-mark first: once a slot is free, in-process acquires must queue like everyone else
        if let Some(d) = self.exclusive.take() {
            EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x != &d);
        }
        for (json, f) in self.held.drain(..) {
            let _ = std::fs::remove_file(json); // before unlocking, so a new holder's file is never removed
            let _ = f.unlock();
        }
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Whether `pid` is a running process. A zombie (exited, not yet reaped by its parent) is dead: `kill -0` alone
/// says alive, and a dead waiter at the head of the queue would block the gate for everyone (seen 2026-12-06).
pub fn pid_alive(pid: u32) -> bool {
    if pid == std::process::id() {
        return true;
    }
    pid > 0 && std::process::Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().ok()
        .is_some_and(|o| { let st = String::from_utf8_lossy(&o.stdout); !st.trim().is_empty() && !st.trim().starts_with('Z') })
}

fn alive(pid: u32) -> bool {
    pid_alive(pid)
}

fn read_holder(p: &Path) -> Option<Holder> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()?;
    Some(Holder { pid: v["pid"].as_u64()? as u32, label: v["label"].as_str().unwrap_or("").into(),
                  since: v["since"].as_u64().unwrap_or(0) })
}

fn write_holder(p: &Path, h: &Holder) -> std::io::Result<()> {
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, json!({"pid": h.pid, "label": h.label, "since": h.since}).to_string())?;
    std::fs::rename(tmp, p)
}

/// An exclusive holder appears once per slot; show it once.
fn dedup(hs: &[Holder]) -> Vec<&Holder> {
    let mut v: Vec<&Holder> = vec![];
    for h in hs {
        if !v.contains(&h) {
            v.push(h);
        }
    }
    v
}

impl Gate {
    /// Gate in `dir` (created if missing) with `slots` slots (at least 1).
    pub fn open(dir: &Path, slots: usize) -> std::io::Result<Gate> {
        std::fs::create_dir_all(dir.join("queue"))?;
        Ok(Gate { dir: dir.to_path_buf(), slots: slots.max(1), poll: Duration::from_millis(250),
                  report_every: Duration::from_secs(5) })
    }

    /// The machine-wide gate: ~/.local/state/ldg/gpu, slots from LDG_GPU_SLOTS (default 1).
    pub fn machine() -> std::io::Result<Gate> {
        let dir = PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/state/ldg/gpu");
        let slots = std::env::var("LDG_GPU_SLOTS").ok().and_then(|s| s.trim().parse().ok()).unwrap_or(1);
        Gate::open(&dir, slots)
    }

    fn slot_json(&self, i: usize) -> PathBuf {
        self.dir.join(format!("slot-{i}.json"))
    }

    /// The slot's lock if it is free.
    fn try_slot(&self, i: usize) -> std::io::Result<Option<File>> {
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(self.dir.join(format!("slot-{i}.lock")))?;
        match f.try_lock() {
            Ok(()) => Ok(Some(f)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// Live tickets, first in line first; tickets of dead processes are deleted.
    fn live_queue(&self) -> Vec<(PathBuf, Holder)> {
        let mut v: Vec<(PathBuf, Holder)> = std::fs::read_dir(self.dir.join("queue")).into_iter().flatten().flatten()
            .map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| {
                let h = read_holder(&p)?;
                if alive(h.pid) { Some((p, h)) } else { let _ = std::fs::remove_file(&p); None }
            })
            .collect();
        v.sort_by(|a, b| a.0.file_name().cmp(&b.0.file_name()));
        v
    }

    /// Holders of locked slots; holder files of free slots are stale and deleted.
    fn holders(&self) -> Vec<Holder> {
        let mut v = vec![];
        for i in 0..self.slots {
            let json = self.slot_json(i);
            let Some(h) = read_holder(&json) else { continue };
            match self.try_slot(i) {
                Ok(Some(f)) => {
                    let _ = std::fs::remove_file(&json);
                    let _ = f.unlock();
                }
                Ok(None) => v.push(h),
                Err(_) => {}
            }
        }
        v
    }

    /// Wait in line for a slot (Shared) or all slots (Exclusive). Calls `on_wait` right after queueing if the slot
    /// is not free at once, then every `report_every`. Gives up after `max_wait`, removing its ticket.
    /// While this process holds this gate (same dir) exclusively, returns a no-op guard immediately.
    pub fn acquire(&self, label: &str, kind: Kind, max_wait: Duration, on_wait: &mut dyn FnMut(&WaitInfo))
                   -> Result<Guard, GateError> {
        if EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner()).contains(&self.dir) {
            return Ok(Guard::noop());
        }
        let me = Holder { pid: std::process::id(), label: label.into(), since: now() };
        let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        let ticket = self.dir.join("queue").join(format!("{millis:013}-{}-{:06}.json", me.pid,
                                                         SEQ.fetch_add(1, Ordering::Relaxed)));
        write_holder(&ticket, &me)?;
        let r = self.wait_in_line(&me, &ticket, kind, max_wait, on_wait);
        let _ = std::fs::remove_file(&ticket);
        r
    }

    fn wait_in_line(&self, me: &Holder, ticket: &Path, kind: Kind, max_wait: Duration,
                    on_wait: &mut dyn FnMut(&WaitInfo)) -> Result<Guard, GateError> {
        let need = if kind == Kind::Exclusive { self.slots } else { 1 };
        let t0 = Instant::now();
        let mut held: Vec<(usize, File)> = vec![]; // an exclusive waiter at the head keeps what it has
        let mut reported: Option<Instant> = None;
        loop {
            let q = self.live_queue();
            let position = match q.iter().position(|(p, _)| p == ticket) {
                Some(i) => i + 1,
                None => {
                    write_holder(ticket, me)?; // removed by someone else's cleanup: get back in line
                    continue;
                }
            };
            if position == 1 {
                for i in 0..self.slots {
                    if held.len() >= need {
                        break;
                    }
                    if !held.iter().any(|(j, _)| *j == i) {
                        if let Some(f) = self.try_slot(i)? {
                            held.push((i, f));
                        }
                    }
                }
                if held.len() >= need {
                    let mut g = Guard { held: vec![], exclusive: None };
                    let holder = Holder { since: now(), ..me.clone() }; // running time starts now, not at queueing
                    for (i, f) in held {
                        write_holder(&self.slot_json(i), &holder)?;
                        g.held.push((self.slot_json(i), f));
                    }
                    if kind == Kind::Exclusive {
                        EXCLUSIVE.lock().unwrap_or_else(|e| e.into_inner()).push(self.dir.clone());
                        g.exclusive = Some(self.dir.clone());
                    }
                    return Ok(g);
                }
            }
            let waited = t0.elapsed();
            if waited >= max_wait {
                return Err(GateError::Timeout { waited, holders: self.holders() });
            }
            if reported.is_none_or(|t| t.elapsed() >= self.report_every) {
                on_wait(&WaitInfo { position, holders: self.holders(), waited });
                reported = Some(Instant::now());
            }
            std::thread::sleep(self.poll.min(max_wait - waited));
        }
    }

    /// Current holders and queue. Removes stale files on the way: slot json whose lock is free, tickets of dead pids.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot { holders: self.holders(), queue: self.live_queue().into_iter().map(|(_, h)| h).collect() }
    }
}

/// False when LDG_GPU_GATE=off.
pub fn enabled() -> bool {
    std::env::var("LDG_GPU_GATE").map_or(true, |v| v.trim() != "off")
}

/// Human-readable lines for `ldg status`, e.g.
/// "GPU gate (1 slot): busy\n  running 3m12s: batch abc123 T3 (pid 123)\n  queued 1: local_ask · summarise (pid 456, 40s)"
/// or "GPU gate (1 slot): free".
pub fn describe(gate: &Gate, s: &Snapshot) -> String {
    let t = now();
    let state = if s.holders.is_empty() { "free" } else { "busy" };
    let mut o = format!("GPU gate ({} slot{}): {state}{}", gate.slots, if gate.slots == 1 { "" } else { "s" },
                        if enabled() { "" } else { " (disabled: LDG_GPU_GATE=off)" });
    for h in dedup(&s.holders) {
        o += &format!("\n  running {}: {} (pid {})", fmt_secs(t.saturating_sub(h.since)), h.label, h.pid);
    }
    for (i, h) in s.queue.iter().enumerate() {
        o += &format!("\n  queued {}: {} (pid {}, {})", i + 1, h.label, h.pid, fmt_secs(t.saturating_sub(h.since)));
    }
    o
}

/// Progress text while queued: `queued for the GPU 1m05s: 1st in line, behind "batch … T3" (running 4m)`.
pub fn waiting_message(w: &WaitInfo) -> String {
    let t = now();
    let who: Vec<String> = dedup(&w.holders).iter()
        .map(|h| format!("{:?} (running {})", h.label, fmt_secs(t.saturating_sub(h.since)))).collect();
    format!("queued for the GPU {}: {} in line{}", fmt_secs(w.waited.as_secs()), w.position,
            if who.is_empty() { String::new() } else { format!(", behind {}", who.join(", ")) })
}

/// Take `gate` (normally `Gate::machine()`) for `label`: the one entry point for ldg's GPU work.
/// Returns a no-op guard when the gate is disabled or broken (a broken gate must never block work; the problem
/// goes to `warn`), and the full timeout message as the error when the wait exceeds `max_wait`.
pub fn enter(gate: std::io::Result<Gate>, label: &str, kind: Kind, max_wait: Duration,
             on_wait: &mut dyn FnMut(&WaitInfo), warn: &mut dyn FnMut(String)) -> Result<Guard, String> {
    if !enabled() {
        return Ok(Guard::noop());
    }
    let gate = match gate {
        Ok(g) => g,
        Err(e) => {
            warn(format!("GPU gate unavailable, running without it: {e}"));
            return Ok(Guard::noop());
        }
    };
    match gate.acquire(label, kind, max_wait, on_wait) {
        Ok(g) => Ok(g),
        Err(e @ GateError::Timeout { .. }) => Err(e.to_string()),
        Err(GateError::Io(e)) => {
            warn(format!("GPU gate failed, running without it: {e}"));
            Ok(Guard::noop())
        }
    }
}

#[cfg(test)]
#[path = "gpu_tests.rs"]
mod tests;
