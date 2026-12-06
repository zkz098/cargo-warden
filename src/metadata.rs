//! Shared per-run `cargo metadata` cache to avoid redundant subprocess invocations.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Default)]
struct CachedSlot {
    value: OnceLock<Arc<serde_json::Value>>,
    init_lock: Mutex<()>,
}

impl CachedSlot {
    fn get_or_init(&self, base_dir: &Path, full_graph: bool) -> Result<Arc<serde_json::Value>> {
        if let Some(cached) = self.value.get() {
            return Ok(Arc::clone(cached));
        }
        let _guard = self
            .init_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = self.value.get() {
            return Ok(Arc::clone(cached));
        }
        let fetched = Arc::new(fetch_cargo_metadata_uncached(base_dir, full_graph)?);
        let _ = self.value.set(Arc::clone(&fetched));
        Ok(fetched)
    }
}

/// Thread-safe, lazy cache for `cargo metadata --format-version 1` JSON output.
#[derive(Debug, Default)]
pub struct MetadataCache {
    no_deps: CachedSlot,
    full: CachedSlot,
}

impl MetadataCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return cached `cargo metadata` JSON, invoking `cargo metadata` at most once per mode.
    pub fn get(&self, base_dir: &Path, full_graph: bool) -> Result<Arc<serde_json::Value>> {
        let slot = if full_graph {
            &self.full
        } else {
            &self.no_deps
        };
        slot.get_or_init(base_dir, full_graph)
    }
}

/// Execute `cargo metadata --format-version 1` directly without caching.
pub fn fetch_cargo_metadata_uncached(
    base_dir: &Path,
    full_graph: bool,
) -> Result<serde_json::Value> {
    let mut cmd = Command::new("cargo");
    cmd.arg("metadata");
    if !full_graph {
        cmd.arg("--no-deps");
    }
    cmd.args(["--format-version", "1"]).current_dir(base_dir);
    let output = cmd.output().context("Failed to execute `cargo metadata`")?;
    if !output.status.success() {
        bail!(
            "`cargo metadata` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    serde_json::from_slice(&output.stdout).context("Failed to parse `cargo metadata` JSON")
}
