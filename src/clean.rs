//! Runtime automatic `cargo clean` and age-based target artifact pruning.

use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use walkdir::WalkDir;

use crate::config::{CleanCondition, CleanConfig, CleanScope, CleanWhen, WardenConfig};

const SECONDS_PER_DAY: u64 = 86_400;

/// Scrub `CARGO_PKG_*` and other Cargo environment variables before invoking child cargo tools.
pub fn scrub_cargo_metadata(command: &mut Command) {
    const EXTRA: &[&str] = &["CARGO_MANIFEST_DIR", "CARGO_CRATE_NAME", "OUT_DIR"];
    for (key, _) in std::env::vars() {
        if key.starts_with("CARGO_PKG_") || EXTRA.contains(&key.as_str()) {
            tracing::trace!(key = %key, "scrubbed cargo environment variable");
            command.env_remove(key);
        }
    }
}

/// Runtime CLI overrides applied on top of `[clean]` configuration.
#[derive(Debug, Clone, Default)]
pub struct CleanOverrides {
    pub enabled: Option<bool>,
    pub max_age_days: Option<u64>,
    pub dry_run: Option<bool>,
    pub doc: Option<bool>,
    pub release: Option<bool>,
    pub profile: Option<String>,
    pub packages: Vec<String>,
}

/// Execution mode used by a cleanup pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanMode {
    CargoClean,
    AgePrune { max_age_days: u64 },
}

/// Summary of a completed or skipped cleanup pass.
#[derive(Debug, Clone)]
pub struct CleanReport {
    pub mode: CleanMode,
    pub executed: bool,
    pub dry_run: bool,
    pub removed_entries: usize,
    pub freed_bytes: u64,
    pub skipped_reason: Option<String>,
}

/// Resolve effective `CleanConfig` by merging `[clean]` with CLI overrides.
pub fn resolve_effective_config(config: &WardenConfig, overrides: &CleanOverrides) -> CleanConfig {
    let mut cfg = config.clean.clone().unwrap_or_default();
    if let Some(enabled) = overrides.enabled {
        cfg.enabled = enabled;
    }
    if let Some(days) = overrides.max_age_days {
        cfg.max_age_days = Some(days);
    }
    if let Some(dry_run) = overrides.dry_run {
        cfg.dry_run = dry_run;
    }
    if let Some(doc) = overrides.doc {
        cfg.doc = doc;
    }
    if let Some(release) = overrides.release {
        cfg.release = release;
    }
    if let Some(profile) = &overrides.profile {
        cfg.profile = Some(profile.clone());
    }
    if !overrides.packages.is_empty() {
        cfg.packages = overrides.packages.clone();
    }
    cfg
}

/// Returns `true` when automatic cleanup is active for `scope` (considering overrides).
pub fn is_enabled_for_scope(
    cfg: &CleanConfig,
    scope: CleanScope,
    overrides: &CleanOverrides,
) -> bool {
    match overrides.enabled {
        Some(false) => false,
        Some(true) => true,
        None => cfg.enabled && cfg.scopes.contains(&scope),
    }
}

/// Returns `true` if a pre-run cleanup should execute.
pub fn should_run_before(cfg: &CleanConfig) -> bool {
    matches!(cfg.when, CleanWhen::Before | CleanWhen::Both)
}

/// Returns `true` if a post-run cleanup should execute given the command outcome.
pub fn should_run_after(cfg: &CleanConfig, succeeded: bool) -> bool {
    if !matches!(cfg.when, CleanWhen::After | CleanWhen::Both) {
        return false;
    }
    match cfg.condition {
        CleanCondition::Always => true,
        CleanCondition::OnSuccess => succeeded,
        CleanCondition::OnFailure => !succeeded,
    }
}

/// Resolve the Cargo target directory for `root`.
pub fn resolve_target_dir(root: &Path, cfg: &CleanConfig) -> PathBuf {
    if let Some(td) = &cfg.target_dir {
        return if td.is_absolute() {
            td.clone()
        } else {
            root.join(td)
        };
    }
    if let Some(env_td) = std::env::var_os("CARGO_TARGET_DIR")
        && !env_td.is_empty()
    {
        let p = PathBuf::from(env_td);
        return if p.is_absolute() { p } else { root.join(p) };
    }
    root.join("target")
}

/// Execute `f` wrapped with configured before/after automatic cleanup hooks for `scope`.
pub fn run_with_clean_hooks<F>(
    root: &Path,
    config: &WardenConfig,
    scope: CleanScope,
    overrides: &CleanOverrides,
    emit_text: bool,
    f: F,
) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    let cfg = resolve_effective_config(config, overrides);
    let active = is_enabled_for_scope(&cfg, scope, overrides);

    if active && should_run_before(&cfg) {
        run_clean(root, &cfg, emit_text)?;
    }

    let op_res = f();

    if active && should_run_after(&cfg, op_res.is_ok()) {
        match run_clean(root, &cfg, emit_text) {
            Ok(_) => {}
            Err(clean_err) if op_res.is_err() => {
                tracing::warn!(error = %clean_err, "post-run clean failed after operation error");
            }
            Err(clean_err) => return Err(clean_err),
        }
    }

    op_res
}

/// Execute cleanup according to `cfg` (either age-based pruning or `cargo clean`).
pub fn run_clean(root: &Path, cfg: &CleanConfig, emit_text: bool) -> Result<CleanReport> {
    let target_dir = resolve_target_dir(root, cfg);
    let mode = match cfg.max_age_days {
        Some(days) => CleanMode::AgePrune { max_age_days: days },
        None => CleanMode::CargoClean,
    };

    if !target_dir.exists() {
        tracing::debug!(target_dir = %target_dir.display(), "target directory does not exist; skipping clean");
        return Ok(CleanReport {
            mode,
            executed: false,
            dry_run: cfg.dry_run,
            removed_entries: 0,
            freed_bytes: 0,
            skipped_reason: Some("target directory does not exist".to_string()),
        });
    }

    if let Some(limit_mb) = cfg.max_target_size_mb {
        let current_bytes = dir_size_bytes(&target_dir);
        let threshold_bytes = limit_mb.saturating_mul(1024 * 1024);
        if current_bytes < threshold_bytes {
            let reason = format!(
                "target size {} is below threshold {} MiB",
                format_bytes(current_bytes),
                limit_mb
            );
            if emit_text {
                println!("🧹 [clean] skipped: {reason}");
            }
            return Ok(CleanReport {
                mode,
                executed: false,
                dry_run: cfg.dry_run,
                removed_entries: 0,
                freed_bytes: 0,
                skipped_reason: Some(reason),
            });
        }
    }

    let report = match cfg.max_age_days {
        Some(days) => {
            let cutoff = SystemTime::now()
                .checked_sub(Duration::from_secs(days.saturating_mul(SECONDS_PER_DAY)))
                .unwrap_or(SystemTime::UNIX_EPOCH);
            prune_target_older_than(&target_dir, cfg, cutoff)?
        }
        None => run_cargo_clean(root, cfg, emit_text)?,
    };

    if emit_text && report.executed {
        print_clean_summary(&report);
    }

    Ok(report)
}

fn print_clean_summary(report: &CleanReport) {
    let prefix = if report.dry_run {
        "🔍 [clean] dry-run:"
    } else {
        "🧹 [clean]"
    };
    match report.mode {
        CleanMode::CargoClean => {
            println!("{prefix} cargo clean completed");
        }
        CleanMode::AgePrune { max_age_days } => {
            println!(
                "{prefix} pruned {} stale entry(ies) older than {} day(s) ({} freed)",
                report.removed_entries,
                max_age_days,
                format_bytes(report.freed_bytes)
            );
        }
    }
}

fn run_cargo_clean(root: &Path, cfg: &CleanConfig, emit_text: bool) -> Result<CleanReport> {
    let mut args = vec!["clean".to_string()];
    if cfg.doc {
        args.push("--doc".to_string());
    }
    if cfg.release {
        args.push("--release".to_string());
    } else if let Some(profile) = &cfg.profile {
        args.push("--profile".to_string());
        args.push(profile.clone());
    }
    if let Some(target) = &cfg.target {
        args.push("--target".to_string());
        args.push(target.clone());
    }
    if let Some(td) = &cfg.target_dir {
        args.push("--target-dir".to_string());
        args.push(td.display().to_string());
    }
    for pkg in &cfg.packages {
        args.push("-p".to_string());
        args.push(pkg.clone());
    }
    if cfg.dry_run {
        args.push("--dry-run".to_string());
    }
    args.extend(cfg.extra_args.iter().cloned());

    if emit_text {
        println!("\n==> clean\n    $ cargo {}", args.join(" "));
    }

    let mut command = Command::new("cargo");
    command.args(&args).current_dir(root);
    scrub_cargo_metadata(&mut command);

    if emit_text {
        let status = command
            .status()
            .with_context(|| format!("Failed to spawn `cargo {}`", args.join(" ")))?;
        if !status.success() {
            bail!("`cargo {}` exited with {}", args.join(" "), status);
        }
    } else {
        let out = command
            .output()
            .with_context(|| format!("Failed to spawn `cargo {}`", args.join(" ")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("`cargo {}` failed: {}", args.join(" "), stderr.trim());
        }
    }

    Ok(CleanReport {
        mode: CleanMode::CargoClean,
        executed: true,
        dry_run: cfg.dry_run,
        removed_entries: 0,
        freed_bytes: 0,
        skipped_reason: None,
    })
}

/// Prune Cargo build artifacts inside `target_dir` whose latest modification time is before `cutoff`.
pub fn prune_target_older_than(
    target_dir: &Path,
    cfg: &CleanConfig,
    cutoff: SystemTime,
) -> Result<CleanReport> {
    let days = cfg.max_age_days.unwrap_or(0);
    let mut stats = PruneStats::default();

    let search_roots = collect_target_roots(target_dir, cfg.target.as_deref());
    for base in search_roots {
        if cfg.doc {
            let doc_dir = base.join("doc");
            if doc_dir.is_dir() {
                prune_doc_dir(&doc_dir, cfg, cutoff, &mut stats)?;
            }
            continue;
        }

        for profile_dir in collect_profile_dirs(&base, cfg) {
            prune_profile_dir(&profile_dir, cfg, cutoff, &mut stats)?;
        }
    }

    Ok(CleanReport {
        mode: CleanMode::AgePrune { max_age_days: days },
        executed: true,
        dry_run: cfg.dry_run,
        removed_entries: stats.removed_entries,
        freed_bytes: stats.freed_bytes,
        skipped_reason: None,
    })
}

#[derive(Default)]
struct PruneStats {
    removed_entries: usize,
    freed_bytes: u64,
}

fn collect_target_roots(target_dir: &Path, target_triple: Option<&str>) -> Vec<PathBuf> {
    if let Some(triple) = target_triple {
        let p = target_dir.join(triple);
        return if p.is_dir() { vec![p] } else { Vec::new() };
    }

    let mut roots = vec![target_dir.to_path_buf()];
    if let Ok(entries) = fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.starts_with('.') || is_profile_dir(&path) || name_str == "doc" {
                continue;
            }
            // Cross-compile triple directory (contains debug/release/doc/etc.)
            if has_profile_or_doc_child(&path) {
                roots.push(path);
            }
        }
    }
    roots
}

fn has_profile_or_doc_child(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        p.is_dir() && (is_profile_dir(&p) || e.file_name() == "doc")
    })
}

fn is_profile_dir(dir: &Path) -> bool {
    dir.join(".fingerprint").is_dir()
        || dir.join("deps").is_dir()
        || dir.join("incremental").is_dir()
        || dir.join("build").is_dir()
}

fn collect_profile_dirs(base: &Path, cfg: &CleanConfig) -> Vec<PathBuf> {
    let filter_name = if cfg.release {
        Some("release")
    } else {
        cfg.profile.as_deref()
    };

    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };

    entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() || !is_profile_dir(&path) {
                return None;
            }
            if let Some(expected) = filter_name {
                let name = entry.file_name();
                if name.to_string_lossy() != expected {
                    return None;
                }
            }
            Some(path)
        })
        .collect()
}

fn prune_doc_dir(
    doc_dir: &Path,
    cfg: &CleanConfig,
    cutoff: SystemTime,
    stats: &mut PruneStats,
) -> Result<()> {
    let Ok(entries) = fs::read_dir(doc_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !cfg.packages.is_empty() && !matches_package_prefix(&name_str, &cfg.packages) {
            continue;
        }
        let mtime = latest_mtime(&path);
        if mtime < cutoff {
            remove_path(&path, cfg.dry_run, stats)?;
        }
    }
    Ok(())
}

fn prune_profile_dir(
    profile_dir: &Path,
    cfg: &CleanConfig,
    cutoff: SystemTime,
    stats: &mut PruneStats,
) -> Result<()> {
    let expired_hashes =
        prune_fingerprint_dir(&profile_dir.join(".fingerprint"), cfg, cutoff, stats)?;
    prune_incremental_dir(&profile_dir.join("incremental"), cfg, cutoff, stats)?;
    prune_build_dir(
        &profile_dir.join("build"),
        cfg,
        cutoff,
        &expired_hashes,
        stats,
    )?;
    prune_deps_dir(
        &profile_dir.join("deps"),
        cfg,
        cutoff,
        &expired_hashes,
        stats,
    )?;
    Ok(())
}

fn prune_fingerprint_dir(
    fp_dir: &Path,
    cfg: &CleanConfig,
    cutoff: SystemTime,
    stats: &mut PruneStats,
) -> Result<HashSet<String>> {
    let mut expired_hashes = HashSet::new();
    let Ok(entries) = fs::read_dir(fp_dir) else {
        return Ok(expired_hashes);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !should_prune_unit(&name_str, cfg) {
            continue;
        }
        if latest_mtime(&path) < cutoff {
            if let Some(hash) = extract_unit_hash(&name_str) {
                expired_hashes.insert(hash.to_string());
            }
            remove_path(&path, cfg.dry_run, stats)?;
        }
    }
    Ok(expired_hashes)
}

fn prune_incremental_dir(
    inc_dir: &Path,
    cfg: &CleanConfig,
    cutoff: SystemTime,
    stats: &mut PruneStats,
) -> Result<()> {
    let Ok(entries) = fs::read_dir(inc_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if !should_prune_unit(&name.to_string_lossy(), cfg) {
            continue;
        }
        if latest_mtime(&path) < cutoff {
            remove_path(&path, cfg.dry_run, stats)?;
        }
    }
    Ok(())
}

fn prune_build_dir(
    build_dir: &Path,
    cfg: &CleanConfig,
    cutoff: SystemTime,
    expired_hashes: &HashSet<String>,
    stats: &mut PruneStats,
) -> Result<()> {
    let Ok(entries) = fs::read_dir(build_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !should_prune_unit(&name_str, cfg) {
            continue;
        }
        let hash_expired = extract_unit_hash(&name_str).is_some_and(|h| expired_hashes.contains(h));
        if hash_expired || latest_mtime(&path) < cutoff {
            remove_path(&path, cfg.dry_run, stats)?;
        }
    }
    Ok(())
}

fn prune_deps_dir(
    deps_dir: &Path,
    cfg: &CleanConfig,
    cutoff: SystemTime,
    expired_hashes: &HashSet<String>,
    stats: &mut PruneStats,
) -> Result<()> {
    let Ok(entries) = fs::read_dir(deps_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !should_prune_unit(&name_str, cfg) {
            continue;
        }
        let hash_expired = extract_dep_hash(&name_str).is_some_and(|h| expired_hashes.contains(h));
        if hash_expired || latest_mtime(&path) < cutoff {
            remove_path(&path, cfg.dry_run, stats)?;
        }
    }
    Ok(())
}

fn should_prune_unit(unit_name: &str, cfg: &CleanConfig) -> bool {
    cfg.packages.is_empty() || matches_unit_package(unit_name, &cfg.packages)
}

fn extract_unit_hash(name: &str) -> Option<&str> {
    let (_, hash) = name.rsplit_once('-')?;
    if hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hash)
    } else {
        None
    }
}

fn extract_dep_hash(file_name: &str) -> Option<&str> {
    let stem = file_name.split('.').next()?;
    extract_unit_hash(stem)
}

fn matches_package_prefix(entry_name: &str, packages: &[String]) -> bool {
    packages.iter().any(|pkg| {
        let normalized = pkg.replace('-', "_");
        entry_name == pkg || entry_name == normalized
    })
}

fn matches_unit_package(unit_name: &str, packages: &[String]) -> bool {
    let stripped = unit_name.strip_prefix("lib").unwrap_or(unit_name);
    packages.iter().any(|pkg| {
        let normalized = pkg.replace('-', "_");
        stripped.starts_with(&format!("{pkg}-")) || stripped.starts_with(&format!("{normalized}-"))
    })
}

fn latest_mtime(path: &Path) -> SystemTime {
    if path.is_file() {
        return fs::metadata(path)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
    }

    let mut newest_file: Option<SystemTime> = None;
    for entry in WalkDir::new(path).into_iter().flatten() {
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
            && let Ok(mtime) = meta.modified()
        {
            newest_file = Some(newest_file.map_or(mtime, |cur| cur.max(mtime)));
        }
    }

    newest_file.unwrap_or_else(|| {
        fs::metadata(path)
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    })
}

fn dir_size_bytes(path: &Path) -> u64 {
    WalkDir::new(path)
        .into_iter()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn path_size_bytes(path: &Path) -> u64 {
    if path.is_file() {
        return fs::metadata(path).map_or(0, |m| m.len());
    }
    dir_size_bytes(path)
}

fn remove_path(path: &Path, dry_run: bool, stats: &mut PruneStats) -> Result<()> {
    let bytes = path_size_bytes(path);
    if !dry_run {
        if path.is_dir() {
            fs::remove_dir_all(path)
                .with_context(|| format!("Failed to remove directory {}", path.display()))?;
        } else if path.exists() {
            fs::remove_file(path)
                .with_context(|| format!("Failed to remove file {}", path.display()))?;
        }
    }
    stats.removed_entries += 1;
    stats.freed_bytes += bytes;
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
