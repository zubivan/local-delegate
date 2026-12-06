//! Server-side file attachment: paths, globs and `path:START-END` line ranges.
use std::fmt::Write;
use std::path::{Path, PathBuf};

fn parse_range(spec: &str) -> (&str, Option<(usize, usize)>) {
    if let Some((p, r)) = spec.rsplit_once(':') {
        let (a, b) = r.split_once('-').unwrap_or((r, r));
        if let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) {
            return (p, Some((a, b)));
        }
    }
    (spec, None)
}

fn expand(path: &str, base: &Path) -> PathBuf {
    let p = match path.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(path),
    };
    if p.is_absolute() { p } else { base.join(p) }
}

/// Returns (attachment blob, notes about missing/truncated files).
pub fn read_files(specs: &[String], base: &Path, budget: usize) -> (String, Vec<String>) {
    let mut parts = Vec::new();
    let mut notes = Vec::new();
    let mut total = 0usize;
    for spec in specs {
        let (path_s, range) = parse_range(spec);
        let p = expand(path_s, base);
        let matches: Vec<PathBuf> = if path_s.contains(['*', '?', '[']) {
            glob::glob(&p.to_string_lossy())
                .map(|g| g.filter_map(Result::ok).collect())
                .unwrap_or_default()
        } else {
            vec![p]
        };
        if matches.is_empty() {
            notes.push(format!("no match: {spec}"));
        }
        for m in matches {
            if m.is_dir() {
                continue;
            }
            let text = match std::fs::read(&m) {
                Ok(b) => String::from_utf8_lossy(&b).into_owned(),
                Err(e) => {
                    notes.push(format!("unreadable {}: {e}", m.display()));
                    continue;
                }
            };
            let lines: Vec<&str> = text.lines().collect();
            let (start, slice) = match range {
                Some((a, b)) => {
                    let a = a.max(1);
                    let lo = (a - 1).min(lines.len());
                    let hi = b.min(lines.len()).max(lo);
                    (a, &lines[lo..hi])
                }
                None => (1, &lines[..]),
            };
            let mut body = String::new();
            for (i, l) in slice.iter().enumerate() {
                let _ = writeln!(body, "{}\t{l}", start + i);
            }
            if total + body.len() > budget {
                notes.push(format!("truncated at {} (attachment budget {budget} chars)", m.display()));
                let mut cut = budget.saturating_sub(total);
                while !body.is_char_boundary(cut) {
                    cut -= 1;
                }
                body.truncate(cut);
            }
            total += body.len();
            let shown = m.strip_prefix(base).unwrap_or(&m).display().to_string();
            let attr = range.map(|(a, b)| format!(" lines=\"{a}-{b}\"")).unwrap_or_default();
            parts.push(format!("<file path=\"{shown}\"{attr}>\n{body}</file>"));
            if total >= budget {
                return (parts.join("\n\n"), notes);
            }
        }
    }
    (parts.join("\n\n"), notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("a.rs:10-20"), ("a.rs", Some((10, 20))));
        assert_eq!(parse_range("a.rs:7"), ("a.rs", Some((7, 7))));
        assert_eq!(parse_range("a.rs"), ("a.rs", None));
        assert_eq!(parse_range("C:weird"), ("C:weird", None));
    }

    #[test]
    fn reads_range_and_budget() {
        let dir = std::env::temp_dir().join(format!("ld-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.txt"), "a\nb\nc\nd\n").unwrap();
        let (blob, notes) = read_files(&["x.txt:2-3".into(), "nope.txt".into()], &dir, 10_000);
        assert!(blob.contains("2\tb\n3\tc\n") && !blob.contains("\ta\n"), "{blob}");
        assert_eq!(notes.len(), 1);
        let (_, notes) = read_files(&["*.txt".into()], &dir, 3);
        assert!(notes[0].contains("truncated"));
    }
}

pub const IMAGE_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

pub fn is_image(path: &str) -> bool {
    Path::new(path).extension().and_then(|e| e.to_str())
        .is_some_and(|e| IMAGE_EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// Standard base64 (for images sent to Ollama).
pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            out.push(if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// Rasterise an SVG to PNG (longest side `max_px`) with macOS `sips`, on a white background: vision models see a
/// transparent PNG as solid black. Works inside ldg's worker sandbox.
pub fn render_svg(svg: &Path, png: &Path, max_px: u32) -> anyhow::Result<()> {
    use anyhow::Context;
    let text = std::fs::read_to_string(svg).with_context(|| format!("reading {}", svg.display()))?;
    let open = text.find("<svg").context("no <svg> element")?;
    let end = open + text[open..].find('>').context("unterminated <svg> tag")? + 1;
    anyhow::ensure!(!text[..end].ends_with("/>"), "empty <svg/>");
    let flat = format!("{}<rect x=\"-1e6\" y=\"-1e6\" width=\"2e6\" height=\"2e6\" fill=\"white\"/>{}", &text[..end], &text[end..]);
    let tmp = png.with_extension("ldg-render.svg");
    std::fs::write(&tmp, flat).with_context(|| format!("writing {}", tmp.display()))?;
    let out = std::process::Command::new("sips").args(["-s", "format", "png", "-Z", &max_px.to_string()])
        .arg(&tmp).arg("--out").arg(png).output();
    let _ = std::fs::remove_file(&tmp);
    let out = out.context("running sips")?;
    anyhow::ensure!(out.status.success() && png.exists(), "sips could not render {}: {}", svg.display(),
                    String::from_utf8_lossy(&out.stderr).trim());
    Ok(())
}

#[cfg(test)]
mod b64 {
    #[test]
    fn base64_matches_known_values() {
        assert_eq!(super::base64(b""), "");
        assert_eq!(super::base64(b"f"), "Zg==");
        assert_eq!(super::base64(b"fo"), "Zm8=");
        assert_eq!(super::base64(b"foo"), "Zm9v");
        assert_eq!(super::base64(b"foobar"), "Zm9vYmFy");
    }
}
