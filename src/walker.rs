//! Shared `.gitignore`-aware file discovery and glob/pattern filtering.

use crate::report::normalize_rel_path;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Options controlling directory traversal and file filtering.
#[derive(Debug, Clone)]
pub struct WalkOptions<'a> {
    pub extensions: &'a [String],
    pub ignore_patterns: &'a [String],
    pub respect_gitignore: bool,
    pub base_dir: Option<&'a Path>,
    pub changeset: Option<&'a BTreeSet<PathBuf>>,
}

fn to_forward_slashes(path: &Path) -> Cow<'_, str> {
    let s = path.to_string_lossy();
    if s.contains('\\') {
        Cow::Owned(s.replace('\\', "/"))
    } else {
        s
    }
}

struct IgnoreMatcher {
    raw_patterns: Vec<String>,
    glob_set: Option<GlobSet>,
}

impl IgnoreMatcher {
    fn new(patterns: &[String]) -> Self {
        let mut raw_patterns = Vec::new();
        let mut glob_builder = GlobSetBuilder::new();
        let mut has_globs = false;
        for pat in patterns {
            let trimmed = pat.trim();
            if trimmed.is_empty() {
                continue;
            }
            if looks_like_glob(trimmed)
                && let Ok(glob) = GlobBuilder::new(trimmed).literal_separator(false).build()
            {
                glob_builder.add(glob);
                has_globs = true;
            }
            raw_patterns.push(if trimmed.contains('\\') {
                trimmed.replace('\\', "/")
            } else {
                trimmed.to_string()
            });
        }
        let glob_set = if has_globs {
            glob_builder.build().ok()
        } else {
            None
        };
        Self {
            raw_patterns,
            glob_set,
        }
    }

    fn is_empty(&self) -> bool {
        self.raw_patterns.is_empty() && self.glob_set.is_none()
    }

    fn is_ignored(&self, full_path: &Path, rel_path: &Path) -> bool {
        if self.is_empty() {
            return false;
        }
        let full_str = to_forward_slashes(full_path);
        let rel_str = to_forward_slashes(rel_path);

        if let Some(gs) = &self.glob_set
            && (gs.is_match(rel_str.as_ref()) || gs.is_match(full_str.as_ref()))
        {
            return true;
        }

        self.raw_patterns
            .iter()
            .any(|pat| full_str.contains(pat) || rel_str.contains(pat))
    }
}

fn looks_like_glob(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?') || pattern.contains('[') || pattern.contains('{')
}

fn has_matching_extension(path: &Path, ext_set: &[String]) -> bool {
    if ext_set.is_empty() {
        return true;
    }
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    ext_set.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

fn should_keep_entry(
    path: &Path,
    root: &Path,
    ext_set: &[String],
    matcher: &IgnoreMatcher,
    need_rel_path: bool,
    opts: &WalkOptions<'_>,
) -> bool {
    if !path.is_file() || !has_matching_extension(path, ext_set) {
        return false;
    }
    if !need_rel_path {
        return true;
    }
    let rel_path = opts
        .base_dir
        .map(|b| normalize_rel_path(b, path))
        .unwrap_or_else(|| normalize_rel_path(root, path));

    if matcher.is_ignored(path, &rel_path) {
        tracing::trace!(file = %path.display(), "skipping ignored path");
        return false;
    }
    if let Some(changed) = opts.changeset
        && !changed.contains(&rel_path)
    {
        tracing::trace!(file = %path.display(), "skipping unchanged file");
        return false;
    }
    true
}

/// Collect files under `roots` honoring `.gitignore`, extensions, ignore patterns, and optional changeset.
pub fn collect_files(roots: &[PathBuf], opts: &WalkOptions<'_>) -> Vec<PathBuf> {
    let ext_set: Vec<String> = opts
        .extensions
        .iter()
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    let matcher = IgnoreMatcher::new(opts.ignore_patterns);
    let need_rel_path = !matcher.is_empty() || opts.changeset.is_some();

    let mut files = Vec::new();

    for root in roots {
        if !root.exists() {
            continue;
        }

        let mut builder = WalkBuilder::new(root);
        builder
            .hidden(false)
            .git_ignore(opts.respect_gitignore)
            .git_exclude(opts.respect_gitignore)
            .git_global(false)
            .ignore(false)
            .parents(opts.respect_gitignore)
            .require_git(false)
            .filter_entry(|entry| entry.file_name() != ".git");

        for entry in builder.build().flatten() {
            let path = entry.path();
            if should_keep_entry(path, root, &ext_set, &matcher, need_rel_path, opts) {
                files.push(path.to_path_buf());
            }
        }
    }

    files.sort();
    files.dedup();
    files
}

/// Compiled matcher for path prefixes or glob patterns (e.g. `crates/ui/**`, `src/legacy.rs`).
#[derive(Debug, Clone, Default)]
pub struct PathPatternMatcher {
    prefixes: Vec<String>,
    glob_set: Option<GlobSet>,
}

impl PathPatternMatcher {
    /// Build a matcher from raw path prefixes and/or glob patterns.
    pub fn new(patterns: &[String]) -> Self {
        let mut prefixes = Vec::new();
        let mut glob_builder = GlobSetBuilder::new();
        let mut has_globs = false;
        for pat in patterns {
            let trimmed = pat.trim();
            let normalized: Cow<'_, str> = if trimmed.contains('\\') {
                Cow::Owned(trimmed.replace('\\', "/"))
            } else {
                Cow::Borrowed(trimmed)
            };
            let cleaned = normalized.trim_start_matches("./").trim_end_matches('/');
            if cleaned.is_empty() {
                continue;
            }
            if looks_like_glob(cleaned)
                && let Ok(glob) = GlobBuilder::new(cleaned).literal_separator(false).build()
            {
                glob_builder.add(glob);
                has_globs = true;
            } else {
                prefixes.push(cleaned.to_string());
            }
        }
        let glob_set = if has_globs {
            glob_builder.build().ok()
        } else {
            None
        };
        Self { prefixes, glob_set }
    }

    /// Returns `true` if `rel_path` matches any configured glob or path prefix.
    pub fn matches(&self, rel_path: &Path) -> bool {
        if self.prefixes.is_empty() && self.glob_set.is_none() {
            return false;
        }
        let norm_cow = to_forward_slashes(rel_path);
        let norm = norm_cow.trim_start_matches("./");
        if let Some(gs) = &self.glob_set
            && gs.is_match(norm)
        {
            return true;
        }
        self.prefixes.iter().any(|p| {
            norm == p
                || (norm.starts_with(p.as_str()) && norm.as_bytes().get(p.len()) == Some(&b'/'))
        })
    }

    /// Returns `true` if `name` (e.g. a workspace crate name) matches any pattern.
    pub fn matches_name(&self, name: &str) -> bool {
        self.glob_set.as_ref().is_some_and(|gs| gs.is_match(name))
            || self.prefixes.iter().any(|p| p == name)
    }
}
