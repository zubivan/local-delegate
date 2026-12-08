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

/// Expand one file spec the way `read_files` does: `~/`, globs, and `path:START-END` ranges.
/// Returns the matched paths, the range (if any), and a note when a glob matched nothing. A plain
/// path is returned as-is even when it does not exist, so the caller reports it unreadable.
pub fn expand_spec(spec: &str, base: &Path) -> (Vec<PathBuf>, Option<(usize, usize)>, Option<String>) {
    let (path_s, range) = parse_range(spec);
    let p = expand(path_s, base);
    if path_s.contains(['*', '?', '[']) {
        let matches: Vec<PathBuf> = glob::glob(&p.to_string_lossy())
            .map(|g| g.filter_map(Result::ok).collect())
            .unwrap_or_default();
        if matches.is_empty() {
            (vec![], range, Some(format!("no match: {spec}")))
        } else {
            (matches, range, None)
        }
    } else {
        (vec![p], range, None)
    }
}

/// Split file specs into image paths and text specs, expanding globs/`~/`/ranges first: a glob
/// such as `*.png` yields image paths, `*` yields images and text files by their extensions,
/// `photo.png:1-2` yields the image (ranges don't apply to pictures), `~/photo.png` expands.
/// Returns (image paths, text specs, notes). Directories are skipped silently, as in `read_files`.
/// Text specs come back as expanded paths (with any range re-attached) for `read_files`.
pub fn expand_images_and_texts(specs: &[String], base: &Path) -> (Vec<PathBuf>, Vec<String>, Vec<String>) {
    let mut images = Vec::new();
    let mut texts = Vec::new();
    let mut notes = Vec::new();
    for spec in specs {
        let (matches, range, note) = expand_spec(spec, base);
        if let Some(n) = note {
            notes.push(n);
        }
        for m in matches {
            if m.is_dir() {
                continue;
            }
            if is_image(&m.to_string_lossy()) {
                images.push(m);
            } else {
                texts.push(match range {
                    Some((a, b)) => format!("{}:{a}-{b}", m.display()),
                    None => m.display().to_string(),
                });
            }
        }
    }
    (images, texts, notes)
}

/// Returns (attachment blob, notes about missing/truncated files).
pub fn read_files(specs: &[String], base: &Path, budget: usize) -> (String, Vec<String>) {
    let mut parts = Vec::new();
    let mut notes = Vec::new();
    let mut total = 0usize;
    for spec in specs {
        let (matches, range, note) = expand_spec(spec, base);
        if let Some(n) = note {
            notes.push(n);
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


    // ── parse_range ────────────────────────────────────────────────

    #[test]
    fn parse_range_normal() {
        assert_eq!(parse_range("a.rs:10-20"), ("a.rs", Some((10, 20))));
        assert_eq!(parse_range("src/main.rs:1-5"), ("src/main.rs", Some((1, 5))));
    }

    #[test]
    fn parse_range_single_line() {
        // "path:5" → no '-' → ("5","5") → Some((5,5))
        assert_eq!(parse_range("a.rs:7"), ("a.rs", Some((7, 7))));
        assert_eq!(parse_range("file.txt:1"), ("file.txt", Some((1, 1))));
    }

    #[test]
    fn parse_range_no_colon() {
        assert_eq!(parse_range("a.rs"), ("a.rs", None));
        assert_eq!(parse_range("no_range"), ("no_range", None));
    }

    #[test]
    fn parse_range_invalid_range() {
        // "C:weird" → p="C", r="weird" → no '-' → ("weird","weird") → parse fails
        assert_eq!(parse_range("C:weird"), ("C:weird", None));
    }

    #[test]
    fn parse_range_trailing_dash() {
        // "path:10-" → p="path", r="10-" → split_once('-') → ("10","") → parse fails
        assert_eq!(parse_range("path:10-"), ("path:10-", None));
    }

    #[test]
    fn parse_range_colon_in_filename() {
        // rsplit_once picks LAST colon: "file:10:20" → p="file:10", r="20"
        // r="20" has no '-' → ("20","20") → both parse → Some((20,20))
        let (p, r) = parse_range("file:10:20");
        assert_eq!(p, "file:10");
        assert_eq!(r, Some((20, 20)));
    }

    #[test]
    fn parse_range_inverted_range() {
        // a > b is accepted; the caller clamps via min/max
        let (p, r) = parse_range("a.rs:20-10");
        assert_eq!(p, "a.rs");
        assert_eq!(r, Some((20, 10)));
    }

    #[test]
    fn parse_range_zero_range() {
        let (p, r) = parse_range("a.rs:0-0");
        assert_eq!(p, "a.rs");
        assert_eq!(r, Some((0, 0)));
    }

    #[test]
    fn parse_range_empty_range() {
        assert_eq!(parse_range("a.rs:-"), ("a.rs:-", None));
    }

    #[test]
    fn parse_range_non_numeric() {
        assert_eq!(parse_range("a.rs:abc-def"), ("a.rs:abc-def", None));
    }

    // ── expand ─────────────────────────────────────────────────────

    #[test]
    fn expand_absolute_path() {
        let base = PathBuf::from("/base");
        assert_eq!(expand("/abs/file", &base), PathBuf::from("/abs/file"));
    }

    #[test]
    fn expand_relative_path() {
        let base = PathBuf::from("/base");
        assert_eq!(expand("rel/file", &base), PathBuf::from("/base/rel/file"));
    }

    // ── read_files ─────────────────────────────────────────────────

    #[test]
    fn read_files_line_range_clipping() {
        let dir = std::env::temp_dir().join(format!("ld-files-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.txt"), "a\nb\nc\nd\ne\n").unwrap();

        // Range past EOF: request lines 2-100 but file has 5 lines
        let (blob, notes) = read_files(&["x.txt:2-100".into()], &dir, 10_000);
        assert!(blob.contains("2\tb\n3\tc\n4\td\n5\te\n"), "blob={}", blob);
        assert!(!blob.contains("6\t"), "blob={}", blob);
        assert!(notes.is_empty(), "notes={:?}", notes);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_range_zero_start() {
        let dir = std::env::temp_dir().join(format!("ld-files-zstart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.txt"), "a\nb\nc\n").unwrap();
        // a=0 → a.max(1)=1 → lo=0.min(3)=0 → hi=min(5,3).max(0)=3 → lines[0..3]
        let (blob, _) = read_files(&["x.txt:0-5".into()], &dir, 10_000);
        assert!(blob.contains("1\ta\n"), "blob={}", blob);
        assert!(blob.contains("2\tb\n"), "blob={}", blob);
        assert!(blob.contains("3\tc\n"), "blob={}", blob);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_empty_file() {
        let dir = std::env::temp_dir().join(format!("ld-files-empty-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("x.txt"), "").unwrap();
        let (blob, notes) = read_files(&["x.txt".into()], &dir, 10_000);
        assert!(blob.contains("<file path=\"x.txt\">"), "blob={}", blob);
        assert!(blob.contains("</file>"), "blob={}", blob);
        assert!(notes.is_empty(), "notes={:?}", notes);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_missing_file() {
        let dir = std::env::temp_dir().join(format!("ld-files-miss-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (blob, notes) = read_files(&["nope.txt".into()], &dir, 10_000);
        assert!(blob.is_empty() || !blob.contains("<file"), "blob={}", blob);
        assert_eq!(notes.len(), 1);
        // Non-glob missing file: code tries fs::read and reports "unreadable:"
        assert!(notes[0].contains("unreadable"), "note={}", notes[0]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_glob_no_match() {
        let dir = std::env::temp_dir().join(format!("ld-files-glob-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello").unwrap();
        let (_, notes) = read_files(&["*.xyz".into()], &dir, 10_000);
        assert!(!notes.is_empty());
        assert!(notes[0].starts_with("no match:"), "note={}", notes[0]);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_glob_matches() {
        let dir = std::env::temp_dir().join(format!("ld-files-globm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "aaa").unwrap();
        std::fs::write(dir.join("b.txt"), "bbb").unwrap();
        let (blob, notes) = read_files(&["*.txt".into()], &dir, 10_000);
        assert!(blob.contains("a.txt"), "blob={}", blob);
        assert!(blob.contains("b.txt"), "blob={}", blob);
        assert!(notes.is_empty(), "notes={:?}", notes);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_directory_skipped() {
        let dir = std::env::temp_dir().join(format!("ld-files-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(dir.join("subdir")).unwrap();
        let (blob, notes) = read_files(&["subdir".into()], &dir, 10_000);
        assert!(blob.is_empty() || !blob.contains("<file"), "blob={}", blob);
        assert!(notes.is_empty(), "notes={:?}", notes);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_budget_truncation() {
        let dir = std::env::temp_dir().join(format!("ld-files-trunc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("big.txt"), "aaa\nbbb\nccc\n").unwrap();
        // Budget 3 chars: "1\taaa\n" is 7 chars > 3, so it gets truncated to 3
        let (blob, notes) = read_files(&["big.txt".into()], &dir, 3);
        assert!(notes[0].contains("truncated"), "note={}", notes[0]);
        assert!(blob.contains("<file"), "blob={}", blob);
        assert!(blob.contains("</file>"), "blob={}", blob);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_multi_file_budget() {
        let dir = std::env::temp_dir().join(format!("ld-files-multifile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello world").unwrap();
        std::fs::write(dir.join("b.txt"), "foo bar baz").unwrap();
        // Budget small enough to only fit first file
        let (blob, notes) = read_files(&["a.txt".into(), "b.txt".into()], &dir, 10);
        assert!(blob.contains("a.txt"), "blob={}", blob);
        // the cut is reported in the notes, not inside the blob
        assert!(notes.iter().any(|n| n.contains("truncated")), "notes={notes:?}");
        // b.txt should NOT be in the blob (early return after first file)
        assert!(!blob.contains("b.txt"), "blob={}", blob);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_binary_file() {
        let dir = std::env::temp_dir().join(format!("ld-files-bin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Write binary data with invalid UTF-8
        let binary_data: Vec<u8> = vec![0x00, 0xFF, 0x80, 0x01, 0xFE];
        std::fs::write(dir.join("bin.dat"), &binary_data).unwrap();
        let (blob, notes) = read_files(&["bin.dat".into()], &dir, 10_000);
        assert!(blob.contains("<file"), "blob={}", blob);
        assert!(blob.contains("</file>"), "blob={}", blob);
        assert!(notes.is_empty(), "notes={:?}", notes);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_multi_byte_at_budget_cut() {
        let dir = std::env::temp_dir().join(format!("ld-files-utf8-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Create a file with multi-byte characters near the budget boundary
        // "Hello " (6) + "世界" (6 bytes) + " World\n</file>" (10)
        let content = "Hello 世界 World\n";
        // 6 + 6 + 7 + 8 = 27 bytes total
        std::fs::write(dir.join("utf8.txt"), content).unwrap();
        // Set budget to 12 — should cut inside "世界" and adjust to char boundary
        let (blob, notes) = read_files(&["utf8.txt".into()], &dir, 12);
        assert!(notes[0].contains("truncated"), "note={}", notes[0]);
        // blob should be valid UTF-8 (not panic)
        let _decoded = String::from_utf8_lossy(blob.as_bytes());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_no_matches_no_files() {
        let dir = std::env::temp_dir().join(format!("ld-files-nofiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (blob, notes) = read_files(&["*.txt".into()], &dir, 10_000);
        assert!(blob.is_empty(), "blob={:?}", blob);
        assert_eq!(notes.len(), 1);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_files_empty_specs() {
        let (blob, notes) = read_files(&[], &PathBuf::new(), 10_000);
        assert!(blob.is_empty(), "blob={:?}", blob);
        assert!(notes.is_empty(), "notes={:?}", notes);
    }

    // ── expand_images_and_texts (image globs must reach the model as pictures) ──

    /// A fresh directory per call: tests run in parallel and each removes its own at the end.
    fn image_fixture() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ld-files-imgs-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), b"\x89PNG-a").unwrap();
        std::fs::write(dir.join("b.png"), b"\x89PNG-b").unwrap();
        std::fs::write(dir.join("c.txt"), "see").unwrap();
        dir
    }

    #[test]
    fn expand_image_glob_matches() {
        let dir = image_fixture();
        let (imgs, texts, notes) = expand_images_and_texts(&["*.png".into()], &dir);
        assert_eq!(imgs.len(), 2, "imgs={imgs:?}");
        assert!(texts.is_empty(), "texts={texts:?}");
        assert!(notes.is_empty(), "notes={notes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_star_glob_splits_images_and_text() {
        let dir = image_fixture();
        let (imgs, texts, notes) = expand_images_and_texts(&["*".into()], &dir);
        assert_eq!(imgs.len(), 2, "imgs={imgs:?}");
        assert_eq!(texts.len(), 1, "texts={texts:?}");
        assert!(texts[0].ends_with("c.txt"), "texts={texts:?}");
        assert!(notes.is_empty(), "notes={notes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_image_range_is_ignored() {
        // "photo.png:1-2" is an image spec with a line range: the range does not apply to a
        // picture, but the file must still reach the model as an image, not as text.
        let dir = image_fixture();
        let (imgs, texts, notes) = expand_images_and_texts(&["a.png:1-2".into()], &dir);
        assert_eq!(imgs.len(), 1, "imgs={imgs:?}");
        assert!(texts.is_empty(), "texts={texts:?}");
        assert!(notes.is_empty(), "notes={notes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_image_glob_no_match_notes() {
        let dir = image_fixture();
        let (imgs, texts, notes) = expand_images_and_texts(&["*.xyz".into(), "*.png".into()], &dir);
        assert_eq!(imgs.len(), 2, "imgs={imgs:?}");
        assert!(texts.is_empty(), "texts={texts:?}");
        assert_eq!(notes.len(), 1, "notes={notes:?}");
        assert!(notes[0].starts_with("no match:"), "note={}", notes[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_text_glob_range_survives() {
        // a text glob with a range keeps the range on every matched file
        let dir = image_fixture();
        let (imgs, texts, _) = expand_images_and_texts(&["*.txt:1-1".into()], &dir);
        assert!(imgs.is_empty(), "imgs={imgs:?}");
        assert_eq!(texts.len(), 1, "texts={texts:?}");
        assert!(texts[0].ends_with("c.txt:1-1"), "texts={texts:?}");
        let (blob, _) = read_files(&texts, &dir, 10_000);
        assert!(blob.contains("1\tsee\n"), "blob={blob}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ── is_image ───────────────────────────────────────────────────

    #[test]
    fn is_image_extensions() {
        assert!(is_image("photo.png"));
        assert!(is_image("photo.PNG"));
        assert!(is_image("photo.jpg"));
        assert!(is_image("photo.JPG"));
        assert!(is_image("photo.jpeg"));
        assert!(is_image("photo.GIF"));
        assert!(is_image("photo.webp"));
        assert!(is_image("photo.bmp"));
    }

    #[test]
    fn is_image_no_extension() {
        assert!(!is_image("README"));
        assert!(!is_image("README.md"));
    }

    #[test]
    fn is_image_non_image_ext() {
        assert!(!is_image("doc.txt"));
        assert!(!is_image("code.rs"));
        assert!(!is_image("archive.zip"));
    }

    #[test]
    fn is_image_case_insensitive() {
        assert!(is_image("photo.PNG"));
        assert!(is_image("photo.Jpg"));
        assert!(is_image("photo.JPEG"));
        assert!(is_image("photo.WEBP"));
    }

    // ── is_visual_non_image ────────────────────────────────────────

    #[test]
    fn is_visual_non_image_extensions() {
        assert!(is_visual_non_image("doc.svg"));
        assert!(is_visual_non_image("doc.pdf"));
        assert!(is_visual_non_image("doc.eps"));
        assert!(is_visual_non_image("doc.tiff"));
        assert!(is_visual_non_image("doc.tif"));
        assert!(is_visual_non_image("doc.heic"));
    }

    #[test]
    fn is_visual_non_image_case_insensitive() {
        assert!(is_visual_non_image("doc.SVG"));
        assert!(is_visual_non_image("doc.PDF"));
        assert!(is_visual_non_image("doc.TIFF"));
    }

    #[test]
    fn is_visual_non_image_no_extension() {
        assert!(!is_visual_non_image("README"));
        assert!(!is_visual_non_image("README.md"));
    }

    #[test]
    fn is_visual_non_image_non_visual() {
        assert!(!is_visual_non_image("photo.png"));
        assert!(!is_visual_non_image("doc.txt"));
        assert!(!is_visual_non_image("code.rs"));
    }

    #[test]
    fn is_visual_non_image_empty() {
        assert!(!is_visual_non_image(""));
    }

    #[test]
    fn is_image_vs_visual_non_image_mutual_exclusion() {
        // A file should not be both an image and a visual non-image
        assert!(!is_image("doc.svg"));
        assert!(!is_image("doc.pdf"));
        assert!(!is_visual_non_image("photo.png"));
        assert!(!is_visual_non_image("photo.jpg"));
    }
}

pub const IMAGE_EXTS: [&str; 6] = ["png", "jpg", "jpeg", "gif", "webp", "bmp"];

/// Visual formats a vision model cannot be shown directly: they reach it as text, if at all.
pub fn is_visual_non_image(f: &str) -> bool {
    Path::new(f).extension().and_then(|e| e.to_str())
        .is_some_and(|e| ["svg", "pdf", "eps", "tiff", "tif", "heic"].contains(&e.to_ascii_lowercase().as_str()))
}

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
