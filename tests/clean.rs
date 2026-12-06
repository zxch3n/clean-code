use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

struct Fixture(PathBuf);
static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

impl Fixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "clean-my-code cli {}-{stamp}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        let init = Command::new("git").arg("init").arg(&root).output().unwrap();
        assert!(
            init.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );
        fs::write(root.join(".gitignore"), "node_modules/\ndist/\n").unwrap();
        for name in ["node_modules", "dist", "target", "local-state"] {
            fs::create_dir_all(root.join(name)).unwrap();
            fs::write(root.join(name).join("data"), "test").unwrap();
        }
        Self(root)
    }

    fn clean(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_clean-my-code"))
            .arg("--root")
            .arg(&self.0)
            .arg("clean")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn assert_untouched(&self) {
        for name in ["node_modules", "dist", "target", "local-state"] {
            assert_eq!(
                fs::read_to_string(self.0.join(name).join("data")).unwrap(),
                "test"
            );
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn on_disk_file_bytes(path: &Path) -> u64 {
    let meta = fs::symlink_metadata(path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

#[test]
fn dry_run_previews_without_deleting_even_with_yes() {
    let fixture = Fixture::new();
    let output = fixture.clean(&["--older-than", "0", "--min-size", "0", "--dry-run", "--yes"]);
    let stdout = assert_success(&output);
    assert!(stdout.contains("Plan: delete 2 artifact dirs from 1 repos"));
    assert!(stdout.contains("[dry-run]"));
    assert!(stdout.contains("Nothing deleted"));
    fixture.assert_untouched();
}

#[test]
fn yes_deletes_only_ignored_artifacts() {
    let fixture = Fixture::new();
    let output = fixture.clean(&[
        "--older-than",
        "0",
        "--min-size",
        "0",
        "--yes",
        "--threads",
        "2",
    ]);
    assert!(assert_success(&output).contains("Deleted: 2 dirs"));
    assert!(!fixture.0.join("node_modules").exists());
    assert!(!fixture.0.join("dist").exists());
    assert!(fixture.0.join("target/data").is_file());
    assert!(fixture.0.join("local-state/data").is_file());
    assert!(fixture.0.join(".gitignore").is_file());
    assert!(fixture.0.join(".git").is_dir());
}

#[test]
fn noninteractive_cleanup_requires_explicit_yes() {
    let fixture = Fixture::new();
    let output = fixture.clean(&["--older-than", "0", "--min-size", "0"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("use --yes"));
    fixture.assert_untouched();
}

#[test]
fn age_and_repo_total_size_filters_limit_cleanup() {
    let fixture = Fixture::new();
    let combined_bytes = on_disk_file_bytes(&fixture.0.join("node_modules/data"))
        + on_disk_file_bytes(&fixture.0.join("dist/data"));
    let too_large = format!("{}B", combined_bytes + 1);
    let exact_fit = format!("{combined_bytes}B");

    for args in [
        vec!["--yes"],
        vec!["--min-size", "0", "--yes"],
        vec!["--older-than", "0", "--min-size", &too_large, "--yes"],
    ] {
        assert!(assert_success(&fixture.clean(&args)).contains("Nothing to clean"));
        fixture.assert_untouched();
    }
    assert!(
        assert_success(&fixture.clean(&["--older-than", "0", "--min-size", &exact_fit, "--yes"]))
            .contains("Deleted: 2 dirs")
    );
}

#[test]
fn custom_artifact_list_is_respected() {
    let fixture = Fixture::new();
    let output = fixture.clean(&[
        "--no-default-artifacts",
        "--artifact",
        "dist",
        "--older-than",
        "0",
        "--min-size",
        "0",
        "-y",
    ]);
    assert!(assert_success(&output).contains("Deleted: 1 dirs"));
    assert!(!fixture.0.join("dist").exists());
    assert!(fixture.0.join("node_modules/data").is_file());
}

#[test]
fn clean_refuses_ignored_dir_containing_force_tracked_file() {
    let fixture = Fixture::new();
    // Force-track a file inside gitignored `dist/`.
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&fixture.0)
            .args(["add", "-f", "dist/data"])
            .output()
            .unwrap()
            .status
            .success()
    );

    let output = fixture.clean(&["--older-than", "0", "--min-size", "0", "--yes"]);
    let stdout = assert_success(&output);
    assert!(stdout.contains("Deleted: 1 dirs"));
    assert!(!fixture.0.join("node_modules").exists());
    assert!(
        fixture.0.join("dist/data").is_file(),
        "force-tracked file inside ignored dir must never be deleted"
    );
}

#[test]
fn clean_json_dry_run_outputs_pure_valid_json() {
    let fixture = Fixture::new();
    let output = fixture.clean(&[
        "--older-than",
        "0",
        "--min-size",
        "0",
        "--dry-run",
        "--json",
    ]);
    let stdout = assert_success(&output);
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["dry_run"], true);
    assert_eq!(parsed["planned_dirs"], 2);
    assert_eq!(parsed["deleted_dirs"], 0);
    assert_eq!(parsed["scan"]["total_repos"], 1);
    fixture.assert_untouched();
}
