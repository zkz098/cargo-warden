//! Maximum file length and effective line count (SLOC) checker.
//!
//! Enforces maintainability by preventing source files from growing into
//! monolithic "god files" that resist review and comprehension.

use super::parallel;
use crate::config::{FileLengthOverride, LineCountMode};
use crate::report::{Diagnostic, Severity, normalize_rel_path};
use crate::suppression::{FileSuppressions, collect_unused_suppression_diagnostics};
use crate::walker::{PathPatternMatcher, WalkOptions, collect_files};
use anyhow::{Result, bail};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct FileLengthReport {
    pub path: PathBuf,
    /// Measured line count according to the active `LineCountMode`.
    pub lines: usize,
    pub physical_lines: usize,
    pub effective_lines: usize,
}

/// Options for running the file length check with `.gitignore`, SLOC, and changeset support.
#[derive(Debug, Clone)]
pub struct FileLengthOptions<'a> {
    pub base_dir: &'a Path,
    pub max_lines: usize,
    pub extensions: &'a [String],
    pub ignore_patterns: &'a [String],
    pub mode: LineCountMode,
    pub respect_gitignore: bool,
    pub changeset: Option<&'a BTreeSet<PathBuf>>,
    pub emit_text: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawStringStyle {
    None,
    Rust,
    Kotlin,
    Cpp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommentStyle {
    Slash {
        nested_block: bool,
        raw_strings: RawStringStyle,
    },
    Hash,
    BlankOnly,
}

fn comment_style_for_ext(ext: &str) -> CommentStyle {
    match ext.to_ascii_lowercase().as_str() {
        "rs" => CommentStyle::Slash {
            nested_block: true,
            raw_strings: RawStringStyle::Rust,
        },
        "kt" | "kts" => CommentStyle::Slash {
            nested_block: true,
            raw_strings: RawStringStyle::Kotlin,
        },
        "cu" | "cuh" | "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" => CommentStyle::Slash {
            nested_block: false,
            raw_strings: RawStringStyle::Cpp,
        },
        "slint" | "js" | "jsx" | "ts" | "tsx" | "java" | "go" | "swift" | "css" | "scss" => {
            CommentStyle::Slash {
                nested_block: false,
                raw_strings: RawStringStyle::None,
            }
        }
        "py" | "toml" | "yml" | "yaml" | "sh" | "bash" | "zsh" | "rb" | "pl" | "r" => {
            CommentStyle::Hash
        }
        _ => CommentStyle::BlankOnly,
    }
}

fn count_physical_lines(content: &str) -> usize {
    let bytes = content.as_bytes();
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// Count effective code lines (SLOC), excluding blank lines and comments.
pub fn count_effective_lines(content: &str, ext: &str) -> usize {
    let style = comment_style_for_ext(ext);
    match style {
        CommentStyle::Slash {
            nested_block,
            raw_strings,
        } => count_slash_sloc(content, nested_block, raw_strings),
        CommentStyle::Hash => count_hash_sloc(content),
        CommentStyle::BlankOnly => content.lines().filter(|l| !l.trim().is_empty()).count(),
    }
}

fn count_hash_sloc(content: &str) -> usize {
    let mut sloc = 0usize;
    for line in content.lines() {
        let mut has_code = false;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for ch in line.chars() {
            if let Some(q) = quote {
                has_code = true;
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            if ch.is_whitespace() {
                continue;
            }
            if ch == '#' {
                break;
            }
            has_code = true;
            if ch == '"' || ch == '\'' {
                quote = Some(ch);
            }
        }
        if has_code {
            sloc += 1;
        }
    }
    sloc
}

fn parse_raw_string_start(bytes: &[u8], pos: usize) -> Option<(usize, usize)> {
    // Matches r"...", r#"..."#, br#"..."#, cr#"..."#
    let mut idx = pos;
    if bytes.get(idx) == Some(&b'b') || bytes.get(idx) == Some(&b'c') {
        idx += 1;
    }
    if bytes.get(idx) != Some(&b'r') {
        return None;
    }
    idx += 1;
    let mut hashes = 0usize;
    while bytes.get(idx) == Some(&b'#') {
        hashes += 1;
        idx += 1;
    }
    if bytes.get(idx) == Some(&b'"') {
        Some((idx + 1, hashes))
    } else {
        None
    }
}

fn parse_cpp_raw_string_start(bytes: &[u8], pos: usize) -> Option<(usize, Vec<u8>)> {
    // Matches R"delim(...)delim" with optional u8, u, U, or L prefix.
    let mut idx = pos;
    if bytes[idx..].starts_with(b"u8") {
        idx += 2;
    } else if matches!(bytes.get(idx), Some(b'u' | b'U' | b'L')) {
        idx += 1;
    }
    if !bytes[idx..].starts_with(b"R\"") {
        return None;
    }
    idx += 2;
    let delim_start = idx;
    while idx < bytes.len() {
        let b = bytes[idx];
        if b == b'(' {
            let delim = &bytes[delim_start..idx];
            if delim.len() > 16 {
                return None;
            }
            let mut closing = Vec::with_capacity(delim.len() + 2);
            closing.push(b')');
            closing.extend_from_slice(delim);
            closing.push(b'"');
            return Some((idx + 1, closing));
        }
        if !b.is_ascii() || b == b')' || b == b'\\' || b.is_ascii_whitespace() {
            return None;
        }
        idx += 1;
    }
    None
}

enum ActiveRawString {
    Rust { hashes: usize },
    KotlinTripleQuote,
    Cpp { closing: Vec<u8> },
}

struct SlashSlocScanner {
    nested_block: bool,
    raw_strings: RawStringStyle,
    block_depth: usize,
    in_string: bool,
    active_raw: Option<ActiveRawString>,
}

impl SlashSlocScanner {
    fn new(nested_block: bool, raw_strings: RawStringStyle) -> Self {
        Self {
            nested_block,
            raw_strings,
            block_depth: 0,
            in_string: false,
            active_raw: None,
        }
    }

    fn scan_line(&mut self, line: &str) -> bool {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut has_code = false;
        let mut escaped = false;

        while i < len {
            if self.active_raw.is_some() {
                has_code = true;
                i += self.step_raw_string(bytes, i);
                continue;
            }
            if self.in_string {
                has_code = true;
                self.step_string(bytes[i], &mut escaped);
                i += 1;
                continue;
            }
            if self.block_depth > 0 {
                i += self.step_block_comment(bytes, i);
                continue;
            }
            if bytes[i].is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if is_pair(bytes, i, b'/', b'/') {
                break;
            }
            if is_pair(bytes, i, b'/', b'*') {
                self.block_depth = 1;
                i += 2;
                continue;
            }
            if let Some(next_i) = self.try_enter_raw_string(bytes, i) {
                has_code = true;
                i = next_i;
                continue;
            }
            has_code = true;
            if bytes[i] == b'"' {
                self.in_string = true;
            }
            i += 1;
        }

        has_code
    }

    fn step_raw_string(&mut self, bytes: &[u8], i: usize) -> usize {
        let close_len = match self.active_raw.as_ref() {
            Some(ActiveRawString::Rust { hashes }) => {
                let end = i + *hashes;
                (bytes[i] == b'"'
                    && end < bytes.len()
                    && bytes[i + 1..=end].iter().all(|&b| b == b'#'))
                .then_some(*hashes + 1)
            }
            Some(ActiveRawString::KotlinTripleQuote) => {
                (bytes[i..].starts_with(b"\"\"\"") && bytes.get(i + 3) != Some(&b'"')).then_some(3)
            }
            Some(ActiveRawString::Cpp { closing }) => {
                bytes[i..].starts_with(closing).then_some(closing.len())
            }
            None => None,
        };
        if let Some(len) = close_len {
            self.active_raw = None;
            len
        } else {
            1
        }
    }

    fn step_string(&mut self, byte: u8, escaped: &mut bool) {
        if *escaped {
            *escaped = false;
        } else if byte == b'\\' {
            *escaped = true;
        } else if byte == b'"' {
            self.in_string = false;
        }
    }

    fn step_block_comment(&mut self, bytes: &[u8], i: usize) -> usize {
        if self.nested_block && is_pair(bytes, i, b'/', b'*') {
            self.block_depth += 1;
            return 2;
        }
        if is_pair(bytes, i, b'*', b'/') {
            self.block_depth -= 1;
            return 2;
        }
        1
    }

    fn try_enter_raw_string(&mut self, bytes: &[u8], i: usize) -> Option<usize> {
        let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        match self.raw_strings {
            RawStringStyle::None => None,
            RawStringStyle::Rust => {
                if prev_is_ident {
                    return None;
                }
                let (after_quote, hashes) = parse_raw_string_start(bytes, i)?;
                self.active_raw = Some(ActiveRawString::Rust { hashes });
                Some(after_quote)
            }
            RawStringStyle::Kotlin => {
                if bytes[i..].starts_with(b"\"\"\"") {
                    self.active_raw = Some(ActiveRawString::KotlinTripleQuote);
                    Some(i + 3)
                } else {
                    None
                }
            }
            RawStringStyle::Cpp => {
                if prev_is_ident {
                    return None;
                }
                let (after_open_paren, closing) = parse_cpp_raw_string_start(bytes, i)?;
                self.active_raw = Some(ActiveRawString::Cpp { closing });
                Some(after_open_paren)
            }
        }
    }
}

fn is_pair(bytes: &[u8], i: usize, first: u8, second: u8) -> bool {
    i + 1 < bytes.len() && bytes[i] == first && bytes[i + 1] == second
}

fn count_slash_sloc(content: &str, nested_block: bool, raw_strings: RawStringStyle) -> usize {
    let mut scanner = SlashSlocScanner::new(nested_block, raw_strings);
    content.lines().filter(|l| scanner.scan_line(l)).count()
}

fn resolve_file_length_limits(
    rel_path: &Path,
    opts: &FileLengthOptions<'_>,
    compiled_overrides: &[(PathPatternMatcher, &FileLengthOverride)],
) -> (usize, LineCountMode) {
    let mut max_lines = opts.max_lines;
    let mut mode = opts.mode;
    for (matcher, ov) in compiled_overrides {
        if matcher.matches(rel_path) {
            if let Some(ml) = ov.max_lines {
                max_lines = ml;
            }
            if let Some(m) = ov.mode {
                mode = m;
            }
        }
    }
    (max_lines, mode)
}

/// Collect structured diagnostics and reports for file lengths.
pub fn collect_file_length(
    paths: &[PathBuf],
    opts: &FileLengthOptions<'_>,
) -> Result<(Vec<FileLengthReport>, Vec<Diagnostic>)> {
    collect_file_length_with_overrides(paths, opts, &[], true)
}

/// Collect structured diagnostics and reports for file lengths with path-scoped overrides.
pub fn collect_file_length_with_overrides(
    paths: &[PathBuf],
    opts: &FileLengthOptions<'_>,
    overrides: &[FileLengthOverride],
    parallel: bool,
) -> Result<(Vec<FileLengthReport>, Vec<Diagnostic>)> {
    let mode_label = match opts.mode {
        LineCountMode::Physical => "physical",
        LineCountMode::Effective => "effective",
    };

    if opts.emit_text {
        println!(
            "[file-length] scanning files (max allowed {mode_label} lines: {})...",
            opts.max_lines
        );
    }

    tracing::debug!(
        roots = ?paths,
        max_lines = opts.max_lines,
        mode = mode_label,
        overrides = overrides.len(),
        respect_gitignore = opts.respect_gitignore,
        extensions = ?opts.extensions,
        ignore_patterns = ?opts.ignore_patterns,
        "starting file length scan"
    );

    let files = collect_files(
        paths,
        &WalkOptions {
            extensions: opts.extensions,
            ignore_patterns: opts.ignore_patterns,
            respect_gitignore: opts.respect_gitignore,
            base_dir: Some(opts.base_dir),
            changeset: opts.changeset,
        },
    );

    let compiled_overrides: Vec<(PathPatternMatcher, &FileLengthOverride)> = overrides
        .iter()
        .map(|ov| (PathPatternMatcher::new(&ov.paths), ov))
        .collect();

    let per_file = parallel::map_items(&files, parallel, |path| {
        let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
        match fs::read_to_string(path) {
            Ok(content) => {
                let rel = normalize_rel_path(opts.base_dir, path);
                let (eff_max_lines, eff_mode) =
                    resolve_file_length_limits(&rel, opts, &compiled_overrides);
                let eff_mode_label = match eff_mode {
                    LineCountMode::Physical => "physical",
                    LineCountMode::Effective => "effective",
                };

                let physical_lines = count_physical_lines(&content);
                let (effective_lines, measured) = match eff_mode {
                    LineCountMode::Physical => (0, physical_lines),
                    LineCountMode::Effective => {
                        let sloc = count_effective_lines(&content, ext);
                        (sloc, sloc)
                    }
                };
                tracing::trace!(
                    file = %path.display(),
                    physical_lines,
                    effective_lines,
                    mode = eff_mode_label,
                    "counted file lines"
                );
                let report = FileLengthReport {
                    path: path.clone(),
                    lines: measured,
                    physical_lines,
                    effective_lines,
                };

                let has_allow = content.contains("warden:allow");
                let suppressions = (measured > eff_max_lines || has_allow)
                    .then(|| FileSuppressions::parse(&content));

                let mut file_diags = Vec::new();
                if measured > eff_max_lines {
                    let suppressed = suppressions
                        .as_ref()
                        .is_some_and(|s| s.is_suppressed("file-length", None));
                    file_diags.push(Diagnostic {
                        rule_id: "warden/file-length".to_string(),
                        check: "file-length".to_string(),
                        severity: Severity::Error,
                        message: format!(
                            "{} has {measured} {eff_mode_label} lines (> {})",
                            rel.display(),
                            eff_max_lines
                        ),
                        file: Some(rel.clone()),
                        line: None,
                        column: None,
                        fingerprint: format!(
                            "file-length:{}",
                            rel.to_string_lossy().replace('\\', "/")
                        ),
                        metric_value: Some(measured),
                        suppressed,
                        suppression_reason: suppressed.then(|| "inline".to_string()),
                    });
                }
                if let Some(sup) = &suppressions {
                    file_diags.extend(collect_unused_suppression_diagnostics(
                        &rel,
                        sup,
                        &["file-length"],
                        &file_diags,
                    ));
                }
                Some((report, file_diags))
            }
            Err(err) => {
                tracing::warn!(file = %path.display(), error = %err, "failed to read file; skipping");
                None
            }
        }
    });

    let mut reports = Vec::new();
    let mut diagnostics = Vec::new();
    for (report, diags) in per_file.into_iter().flatten() {
        reports.push(report);
        diagnostics.extend(diags);
    }

    reports.sort_by_key(|a| std::cmp::Reverse(a.lines));
    Ok((reports, diagnostics))
}

pub fn check_file_length(
    paths: &[PathBuf],
    max_lines: usize,
    extensions: &[String],
    ignore_patterns: &[String],
) -> Result<Vec<FileLengthReport>> {
    check_file_length_with_options(
        paths,
        &FileLengthOptions {
            base_dir: Path::new("."),
            max_lines,
            extensions,
            ignore_patterns,
            mode: LineCountMode::Physical,
            respect_gitignore: true,
            changeset: None,
            emit_text: true,
        },
    )
}

pub fn check_file_length_with_options(
    paths: &[PathBuf],
    opts: &FileLengthOptions<'_>,
) -> Result<Vec<FileLengthReport>> {
    let (reports, diagnostics) = collect_file_length(paths, opts)?;
    let active_errors: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|d| !d.suppressed && d.severity == Severity::Error)
        .collect();

    if active_errors.is_empty() {
        if opts.emit_text {
            let mode_label = match opts.mode {
                LineCountMode::Physical => "lines",
                LineCountMode::Effective => "effective lines",
            };
            println!(
                "[file-length] OK: scanned {} file(s), all within {} {}",
                reports.len(),
                opts.max_lines,
                mode_label
            );
        }
        Ok(reports)
    } else {
        if opts.emit_text {
            println!(
                "[file-length] ❌ {} file(s) exceed maximum length (threshold: {} lines):",
                active_errors.len(),
                opts.max_lines
            );
            for d in &active_errors {
                println!("  ❌ {}", d.message);
            }
        }
        bail!("Maximum file line count exceeded");
    }
}
