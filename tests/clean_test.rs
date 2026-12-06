use cargo_warden::clean::{
    CleanMode, CleanOverrides, is_enabled_for_scope, run_clean, run_with_clean_hooks,
    should_run_after, should_run_before,
};
use cargo_warden::config::{CleanCondition, CleanConfig, CleanScope, CleanWhen, WardenConfig};
use std::fs::{self, File};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};
use tempfile::tempdir;

fn set_file_age_days(path: &Path, days_ago: u64) {
    let ts = SystemTime::now() - Duration::from_secs(days_ago * 86_400);
    let file = File::options().write(true).open(path).unwrap();
    file.set_modified(ts).unwrap();
}

fn create_fake_target_unit(
    profile_dir: &Path,
    crate_name: &str,
    hash: &str,
    days_ago: u64,
    payload_bytes: usize,
) {
    let fp_dir = profile_dir
        .join(".fingerprint")
        .join(format!("{crate_name}-{hash}"));
    let inc_dir = profile_dir
        .join("incremental")
        .join(format!("{crate_name}-{hash}"));
    let build_dir = profile_dir
        .join("build")
        .join(format!("{crate_name}-{hash}"));
    let deps_dir = profile_dir.join("deps");
    fs::create_dir_all(&fp_dir).unwrap();
    fs::create_dir_all(&inc_dir).unwrap();
    fs::create_dir_all(&build_dir).unwrap();
    fs::create_dir_all(&deps_dir).unwrap();

    let fp_file = fp_dir.join("lib-unit");
    let inc_file = inc_dir.join("query.bin");
    let build_file = build_dir.join("out");
    let dep_file = deps_dir.join(format!("lib{}-{hash}.rlib", crate_name.replace('-', "_")));

    let data = vec![b'x'; payload_bytes];
    for f in [&fp_file, &inc_file, &build_file, &dep_file] {
        fs::write(f, &data).unwrap();
        set_file_age_days(f, days_ago);
    }
}

#[test]
fn test_clean_config_toml_deserialization() {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("warden.toml"),
        r#"
[clean]
enabled = true
when = "both"
condition = "on_success"
scopes = ["gate", "check"]
max_age_days = 14
max_target_size_mb = 2048
packages = ["my-core"]
doc = false
release = true
dry_run = true
extra_args = ["--verbose"]
"#,
    )
    .unwrap();

    let cfg = WardenConfig::load(dir.path()).unwrap();
    let clean = cfg.clean.expect("clean config should load");
    assert!(clean.enabled);
    assert_eq!(clean.when, CleanWhen::Both);
    assert_eq!(clean.condition, CleanCondition::OnSuccess);
    assert_eq!(clean.scopes, vec![CleanScope::Gate, CleanScope::Check]);
    assert_eq!(clean.max_age_days, Some(14));
    assert_eq!(clean.max_target_size_mb, Some(2048));
    assert_eq!(clean.packages, vec!["my-core"]);
    assert!(clean.release);
    assert!(clean.dry_run);
    assert_eq!(clean.extra_args, vec!["--verbose"]);
}

#[test]
fn test_age_prune_removes_only_stale_units_and_preserves_fresh() {
    let dir = tempdir().unwrap();
    let debug_dir = dir.path().join("target/debug");
    create_fake_target_unit(&debug_dir, "old-crate", "1111111122222222", 10, 512);
    create_fake_target_unit(&debug_dir, "fresh-crate", "aaaabbbbccccdddd", 1, 512);
    fs::write(dir.path().join("target/CACHEDIR.TAG"), b"Signature").unwrap();

    let cfg = CleanConfig {
        enabled: true,
        max_age_days: Some(7),
        ..Default::default()
    };

    let report = run_clean(dir.path(), &cfg, false).unwrap();
    assert!(report.executed);
    assert_eq!(report.mode, CleanMode::AgePrune { max_age_days: 7 });
    assert_eq!(report.removed_entries, 4);
    assert_eq!(report.freed_bytes, 4 * 512);

    // Old unit removed across fingerprint, incremental, build, deps
    assert!(
        !debug_dir
            .join(".fingerprint/old-crate-1111111122222222")
            .exists()
    );
    assert!(
        !debug_dir
            .join("incremental/old-crate-1111111122222222")
            .exists()
    );
    assert!(!debug_dir.join("build/old-crate-1111111122222222").exists());
    assert!(
        !debug_dir
            .join("deps/libold_crate-1111111122222222.rlib")
            .exists()
    );

    // Fresh unit and root metadata preserved
    assert!(
        debug_dir
            .join(".fingerprint/fresh-crate-aaaabbbbccccdddd")
            .exists()
    );
    assert!(
        debug_dir
            .join("incremental/fresh-crate-aaaabbbbccccdddd")
            .exists()
    );
    assert!(
        debug_dir
            .join("deps/libfresh_crate-aaaabbbbccccdddd.rlib")
            .exists()
    );
    assert!(dir.path().join("target/CACHEDIR.TAG").exists());
}

#[test]
fn test_age_prune_dry_run_and_package_filter() {
    let dir = tempdir().unwrap();
    let debug_dir = dir.path().join("target/debug");
    create_fake_target_unit(&debug_dir, "alpha-pkg", "1111111122222222", 15, 256);
    create_fake_target_unit(&debug_dir, "beta-pkg", "3333333344444444", 15, 256);

    let cfg = CleanConfig {
        enabled: true,
        max_age_days: Some(7),
        packages: vec!["alpha-pkg".to_string()],
        dry_run: true,
        ..Default::default()
    };

    let report = run_clean(dir.path(), &cfg, false).unwrap();
    assert!(report.executed);
    assert!(report.dry_run);
    assert_eq!(report.removed_entries, 4);
    assert_eq!(report.freed_bytes, 4 * 256);

    // Dry-run does not delete anything
    assert!(
        debug_dir
            .join(".fingerprint/alpha-pkg-1111111122222222")
            .exists()
    );
    assert!(
        debug_dir
            .join(".fingerprint/beta-pkg-3333333344444444")
            .exists()
    );

    // Execute without dry_run: only alpha-pkg is removed
    let mut active_cfg = cfg;
    active_cfg.dry_run = false;
    let real_report = run_clean(dir.path(), &active_cfg, false).unwrap();
    assert_eq!(real_report.removed_entries, 4);
    assert!(
        !debug_dir
            .join(".fingerprint/alpha-pkg-1111111122222222")
            .exists()
    );
    assert!(
        debug_dir
            .join(".fingerprint/beta-pkg-3333333344444444")
            .exists()
    );
}

#[test]
fn test_size_threshold_skips_when_below_limit() {
    let dir = tempdir().unwrap();
    let debug_dir = dir.path().join("target/debug");
    create_fake_target_unit(&debug_dir, "old-crate", "1111111122222222", 30, 1024);

    let cfg = CleanConfig {
        enabled: true,
        max_age_days: Some(7),
        max_target_size_mb: Some(10),
        ..Default::default()
    };

    let report = run_clean(dir.path(), &cfg, false).unwrap();
    assert!(!report.executed);
    assert!(report.skipped_reason.is_some());
    assert!(
        debug_dir
            .join(".fingerprint/old-crate-1111111122222222")
            .exists()
    );
}

#[test]
fn test_clean_hooks_respect_when_condition_and_overrides() {
    let dir = tempdir().unwrap();
    let debug_dir = dir.path().join("target/debug");
    create_fake_target_unit(&debug_dir, "stale-pkg", "1111111122222222", 12, 128);

    let cfg = WardenConfig {
        clean: Some(CleanConfig {
            enabled: true,
            when: CleanWhen::After,
            condition: CleanCondition::OnFailure,
            scopes: vec![CleanScope::Gate],
            max_age_days: Some(5),
            ..Default::default()
        }),
        ..Default::default()
    };

    // OnSuccess should not trigger when condition is OnFailure
    run_with_clean_hooks(
        dir.path(),
        &cfg,
        CleanScope::Gate,
        &CleanOverrides::default(),
        false,
        || Ok(()),
    )
    .unwrap();
    assert!(
        debug_dir
            .join(".fingerprint/stale-pkg-1111111122222222")
            .exists()
    );

    // OnFailure should trigger even though closure returns Err
    let err = run_with_clean_hooks(
        dir.path(),
        &cfg,
        CleanScope::Gate,
        &CleanOverrides::default(),
        false,
        || anyhow::bail!("simulated gate failure"),
    )
    .unwrap_err();
    assert!(err.to_string().contains("simulated gate failure"));
    assert!(
        !debug_dir
            .join(".fingerprint/stale-pkg-1111111122222222")
            .exists()
    );

    // Scope and helper checks
    let clean_cfg = cfg.clean.as_ref().unwrap();
    assert!(is_enabled_for_scope(
        clean_cfg,
        CleanScope::Gate,
        &CleanOverrides::default()
    ));
    assert!(!is_enabled_for_scope(
        clean_cfg,
        CleanScope::Check,
        &CleanOverrides::default()
    ));
    assert!(is_enabled_for_scope(
        clean_cfg,
        CleanScope::Check,
        &CleanOverrides {
            enabled: Some(true),
            ..Default::default()
        }
    ));
    assert!(!should_run_before(clean_cfg));
    assert!(should_run_after(clean_cfg, false));
    assert!(!should_run_after(clean_cfg, true));
}

#[test]
fn test_cli_clean_subcommand_json_dry_run() {
    let dir = tempdir().unwrap();
    let debug_dir = dir.path().join("target/debug");
    create_fake_target_unit(&debug_dir, "cli-old", "1111111122222222", 10, 256);

    let out = Command::new(env!("CARGO_BIN_EXE_cargo-warden"))
        .args([
            "-C",
            dir.path().to_str().unwrap(),
            "--format",
            "json",
            "clean",
            "--days",
            "7",
            "--dry-run",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "cli clean failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(payload["mode"], "age_prune");
    assert_eq!(payload["executed"], true);
    assert_eq!(payload["dry_run"], true);
    assert_eq!(payload["removed_entries"], 4);
    assert_eq!(payload["freed_bytes"], 1024);
}
