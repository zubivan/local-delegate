//! A worker asks its parent a question (docs/ask-parent.md, steps 1-2).
//!
//! Asking ends the attempt: the worker stops and closes its final message with
//!
//!     QUESTION: <one question>
//!     DEFAULT: <what it will do if there is no answer>
//!
//! ldg turns that into status `question`, keeps the task's record, and `local_task {continue, answer}` starts a new
//! worker on the same working tree with the answer. Nothing waits while the parent thinks: the GPU is free.
//! Smaller choices go in the report as `ASSUMED: <choice>` lines instead.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Questions a task may ask before the worker is told to decide on its own.
pub const MAX_QUESTIONS: usize = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub question: String,
    /// what the worker does without an answer; "" if it gave none
    pub default: String,
}

/// `QUESTION:` or `DEFAULT:` marker at the start of a line, allowing markdown decoration (`**QUESTION:**`, `- `,
/// `> `, `### `) and any case. Returns the text after the marker.
fn marker<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let t = line.trim_start().trim_start_matches(['#', '>', '-', '*', '_', ' ']);
    let head = t.get(..name.len())?;
    if !head.eq_ignore_ascii_case(name) {
        return None;
    }
    let rest = t[name.len()..].trim_start_matches(['*', '_']);
    let rest = rest.strip_prefix(':')?;
    Some(rest.trim_start_matches(['*', '_']).trim())
}

/// The question that closes a worker's final message, if any. Only a trailing block counts: a QUESTION line
/// followed by at most a few lines (its continuation and the DEFAULT), so a report that merely mentions
/// "QUESTION:" in its middle, or quotes one from the task, is not taken for a question.
pub fn parse(result: &str) -> Option<Question> {
    let lines: Vec<&str> = result.lines().filter(|l| !l.trim_start().starts_with("```")).collect();
    let i = lines.iter().rposition(|l| marker(l, "QUESTION").is_some())?;
    let tail = &lines[i..];
    if tail.iter().filter(|l| !l.trim().is_empty()).count() > 8 {
        return None;
    }
    let j = tail.iter().position(|l| marker(l, "DEFAULT").is_some()).unwrap_or(tail.len());
    let join = |ls: &[&str], first: &str| -> String {
        std::iter::once(first).chain(ls.iter().map(|l| l.trim())).filter(|s| !s.is_empty())
            .collect::<Vec<_>>().join(" ").trim_matches(['*', '_', ' ']).to_string()
    };
    let question = join(&tail[1..j], marker(tail[0], "QUESTION").unwrap_or(""));
    if question.is_empty() {
        return None;
    }
    let default = if j < tail.len() { join(&tail[j + 1..], marker(tail[j], "DEFAULT").unwrap_or("")) } else { String::new() };
    Some(Question { question, default })
}

/// `ASSUMED: <choice>` lines of a report: decisions the worker made on its own, for the parent to check.
pub fn assumptions(result: &str) -> Vec<String> {
    result.lines().filter_map(|l| marker(l, "ASSUMED")).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Worker guidance on asking, appended to the instructions of every worker.
pub fn guidance(allowed: bool) -> &'static str {
    if allowed {
        "If you are blocked by a decision that neither the task nor the files settle, and a wrong guess would waste \
the work, stop and end your final message with two lines:\nQUESTION: <one question, answerable in a sentence>\n\
DEFAULT: <what you will do if there is no answer>\nLeave your edits in place: you will be continued with the answer. \
Ask only then. For smaller choices decide yourself and list each one in your report as a line `ASSUMED: <choice>`. "
    } else {
        "Do not ask questions: nobody can answer during this task. Make reasonable decisions yourself and list each \
one in your report as a line `ASSUMED: <choice>`. "
    }
}

// ------------------------------------------------------------------ task records

/// Where records of tasks that asked are kept: `~/.local/state/ldg/questions/<task id>.json`.
pub fn dir() -> PathBuf {
    crate::progress::state_dir().join("questions")
}

/// The task id of a finished worker run: its step log's file stem (progress::tasks_dir).
pub fn task_id(log: &str) -> String {
    Path::new(log).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string()
}

/// Save what is needed to continue the task: the caller's original arguments, every question with its answer so
/// far (the last one open), and the worker's last report.
pub fn save(dir: &Path, id: &str, args: &Value, history: &[Value], q: &Question, report: &str, verify: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let mut h = history.to_vec();
    h.push(json!({"question": q.question, "default": q.default, "answer": null}));
    let rec = json!({"id": id, "args": args, "history": h, "report": report, "verify": verify,
                     "asked_at": crate::handoff::now()});
    let p = dir.join(format!("{id}.json"));
    std::fs::write(&p, serde_json::to_string_pretty(&rec)?)?;
    prune(dir, 200);
    Ok(p)
}

pub fn load(dir: &Path, id: &str) -> Result<Value> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("bad task id {id:?}");
    }
    let p = dir.join(format!("{id}.json"));
    let text = std::fs::read_to_string(&p).with_context(|| format!("no open question for task {id} ({})", p.display()))?;
    serde_json::from_str(&text).with_context(|| format!("reading {}", p.display()))
}

fn prune(dir: &Path, keep: usize) {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
    if files.len() > keep {
        files.sort(); // ids start with a millisecond timestamp
        for p in &files[..files.len() - keep] {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The record's history with `answer` filled in for the open question ("default" or "" = go on with the default).
pub fn answered(rec: &Value, answer: &str) -> Result<Vec<Value>> {
    let mut h = rec["history"].as_array().cloned().unwrap_or_default();
    let last = h.last_mut().context("the record has no question")?;
    if !last["answer"].is_null() {
        bail!("task {} has no open question: its last question was already answered", rec["id"].as_str().unwrap_or("?"));
    }
    let a = answer.trim();
    last["answer"] = if a.is_empty() || a.eq_ignore_ascii_case("default") { json!({"default": true}) } else { json!(a) }.into();
    Ok(h)
}

/// The task text for the worker that continues: the original task, every question with its answer, and the
/// previous report (clipped).
pub fn resume_prompt(task: &str, history: &[Value], report: &str) -> String {
    let mut s = format!("{}\n\nYou worked on this task before and stopped to ask:\n", task.trim());
    for h in history {
        let q = h["question"].as_str().unwrap_or("");
        let a = match &h["answer"] {
            Value::String(a) => a.clone(),
            _ => format!("no answer: go on with your default ({}) and list it as ASSUMED in your report",
                         h["default"].as_str().filter(|d| !d.is_empty()).unwrap_or("your best judgement")),
        };
        s += &format!("QUESTION: {q}\nANSWER: {a}\n");
    }
    let report: String = report.trim().chars().take(3000).collect();
    s += "\nYour earlier edits are still in the working tree (`git status` and `git diff` show them): continue from \
them, do not start over.";
    if !report.is_empty() {
        s += &format!("\n\nYour previous report:\n{report}");
    }
    s
}

/// Whether `q` repeats a question already answered in `history` (case and spacing ignored).
pub fn repeated(history: &[Value], q: &Question) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    let n = norm(&q.question);
    history.iter().any(|h| !h["answer"].is_null() && h["question"].as_str().is_some_and(|x| norm(x) == n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(question: &str, default: &str) -> Option<Question> {
        Some(Question { question: question.into(), default: default.into() })
    }

    #[test]
    fn parses_a_trailing_question_with_default() {
        let r = "Read src/a.rs. Two config formats exist.\n\nQUESTION: Should the new key go in TOML or JSON?\nDEFAULT: TOML, like the rest.";
        assert_eq!(parse(r), q("Should the new key go in TOML or JSON?", "TOML, like the rest."));
    }

    #[test]
    fn tolerates_markdown_case_and_continuation_lines() {
        let r = "report\n\n**Question:** keep the old API\nas a deprecated alias?\n- **default**: yes, for one release\n";
        assert_eq!(parse(r), q("keep the old API as a deprecated alias?", "yes, for one release"));
        let r = "report\n```\nQUESTION: which file?\nDEFAULT: a.rs\n```";
        assert_eq!(parse(r), q("which file?", "a.rs"));
    }

    #[test]
    fn missing_default_is_empty_and_empty_question_is_none() {
        assert_eq!(parse("x\nQUESTION: which one?"), q("which one?", ""));
        assert_eq!(parse("x\nQUESTION:\nDEFAULT: a"), None);
    }

    #[test]
    fn a_question_in_the_middle_of_a_report_is_not_one() {
        let mut r = String::from("The task said\nQUESTION: whether to keep it\n");
        for i in 0..10 {
            r += &format!("did step {i}\n");
        }
        assert_eq!(parse(&r), None);
        assert_eq!(parse("no questions here"), None);
        assert_eq!(parse("QUESTIONS remain: none"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn the_last_question_wins() {
        assert_eq!(parse("QUESTION: a?\nDEFAULT: x\nQUESTION: b?\nDEFAULT: y"), q("b?", "y"));
    }

    #[test]
    fn unicode_does_not_panic() {
        assert_eq!(parse("отчёт\nQUESTION: файл или каталог?\nDEFAULT: файл"), q("файл или каталог?", "файл"));
        assert_eq!(parse("é"), None);
        assert_eq!(marker("Qé", "QUESTION"), None);
    }

    #[test]
    fn collects_assumptions() {
        let r = "Done.\nASSUMED: UTC timestamps\n- **Assumed:** keep the old flag\nassumed nothing else";
        assert_eq!(assumptions(r), vec!["UTC timestamps".to_string(), "keep the old flag".to_string()]);
    }

    #[test]
    fn records_round_trip_and_answers_fill_the_open_question() {
        let d = std::env::temp_dir().join(format!("ldg-question-records-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let args = json!({"task": "do x", "cwd": "/w"});
        let qq = Question { question: "a or b?".into(), default: "a".into() };
        save(&d, "17-1", &args, &[], &qq, "report", "[ok]").unwrap();
        let rec = load(&d, "17-1").unwrap();
        assert_eq!(rec["args"], args);
        let h = answered(&rec, "b").unwrap();
        assert_eq!(h[0]["answer"], "b");
        assert!(repeated(&h, &Question { question: "A  or B?".into(), default: String::new() }));
        assert!(!repeated(&rec["history"].as_array().unwrap().clone(), &qq)); // not answered yet: not a repeat
        // a second question keeps the first answer
        save(&d, "17-1", &args, &h, &Question { question: "c?".into(), default: String::new() }, "r2", "").unwrap();
        let rec = load(&d, "17-1").unwrap();
        assert_eq!(rec["history"].as_array().unwrap().len(), 2);
        let h = answered(&rec, "default").unwrap();
        assert_eq!(h[1]["answer"], json!({"default": true}));
        let mut done = rec.clone();
        done["history"] = json!(h);
        assert!(answered(&done, "x").is_err()); // nothing open any more
        assert!(load(&d, "../etc/passwd").is_err() && load(&d, "nope").is_err() && load(&d, "").is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn resume_prompt_carries_answers_defaults_and_report() {
        let h = vec![json!({"question": "a or b?", "default": "a", "answer": "b"}),
                     json!({"question": "keep x?", "default": "yes", "answer": {"default": true}})];
        let p = resume_prompt("Do the thing.", &h, &"r".repeat(5000));
        assert!(p.starts_with("Do the thing.\n"));
        assert!(p.contains("QUESTION: a or b?\nANSWER: b\n"));
        assert!(p.contains("ANSWER: no answer: go on with your default (yes)"));
        assert!(p.contains("continue from them"));
        assert!(p.len() < 4000, "report is clipped");
    }

    #[test]
    fn prune_keeps_the_newest() {
        let d = std::env::temp_dir().join(format!("ldg-question-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        for i in 10..15 {
            std::fs::write(d.join(format!("{i}-1.json")), "{}").unwrap();
        }
        prune(&d, 2);
        let mut left: Vec<String> = std::fs::read_dir(&d).unwrap().flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, vec!["13-1.json", "14-1.json"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn task_id_is_the_log_stem() {
        assert_eq!(task_id("/h/.local/state/ldg/tasks/1796642372963-2767.log"), "1796642372963-2767");
        assert_eq!(task_id(""), "");
    }
}
