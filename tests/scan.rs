use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static NEXT_SCAN_FIXTURE: AtomicU64 = AtomicU64::new(0);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "{prefix}-{}-{stamp}-{}",
        std::process::id(),
        NEXT_SCAN_FIXTURE.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn scan_silently_skips_broken_worktrees() {
    let root = make_temp_dir("clean-my-code-broken-worktree");
    let broken = root.join("broken");
    let healthy = root.join("healthy");
    fs::create_dir_all(broken.join("node_modules")).unwrap();
    fs::write(broken.join(".git"), "gitdir: ../missing/worktrees/broken\n").unwrap();
    fs::create_dir_all(healthy.join("node_modules")).unwrap();
    let init = Command::new("git")
        .arg("init")
        .arg(&healthy)
        .output()
        .unwrap();
    assert!(init.status.success());
    fs::write(healthy.join(".gitignore"), "node_modules/\n").unwrap();
    fs::write(healthy.join("node_modules/artifact"), "test").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_clean-my-code"))
        .arg("--root")
        .arg(&root)
        .arg("scan")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Repos with gitignored artifacts: 1"));
    assert!(stdout.contains("healthy"));
    assert!(broken.join("node_modules").is_dir());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn scan_json_finds_multiple_roots_target_prefix_and_nested_artifacts_inside_tracked_build() {
    let root_a = make_temp_dir("clean-my-code-multi-a");
    let root_b = make_temp_dir("clean-my-code-multi-b");

    // Repo A has a tracked `build/` folder containing an ignored `build/tools/node_modules`,
    // plus an ignored `target-e2e/` matching the `target-*` prefix pattern.
    let repo_a = root_a.join("repo-a");
    fs::create_dir_all(repo_a.join("build/tools/node_modules")).unwrap();
    fs::create_dir_all(repo_a.join("target-e2e")).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg(&repo_a)
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(repo_a.join(".gitignore"), "node_modules/\ntarget-*/\n").unwrap();
    fs::write(repo_a.join("build/README.md"), "tracked build scripts").unwrap();
    fs::write(repo_a.join("build/tools/node_modules/pkg.js"), "ignored").unwrap();
    fs::write(repo_a.join("target-e2e/bin"), "ignored").unwrap();

    // Repo B has `.zig-cache/` ignored.
    let repo_b = root_b.join("repo-b");
    fs::create_dir_all(repo_b.join(".zig-cache")).unwrap();
    assert!(
        Command::new("git")
            .arg("init")
            .arg(&repo_b)
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(repo_b.join(".gitignore"), ".zig-cache/\n").unwrap();
    fs::write(repo_b.join(".zig-cache/obj"), "zig").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_clean-my-code"))
        .arg("--root")
        .arg(&root_a)
        .arg("--root")
        .arg(&root_b)
        .args(["scan", "--json"])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["total_repos"], 2);
    assert_eq!(parsed["total_artifacts"], 3);

    let all_rel_paths: Vec<String> = parsed["repos"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|repo| repo["artifacts"].as_array().unwrap())
        .map(|a| a["relative_path"].as_str().unwrap().to_string())
        .collect();
    assert!(all_rel_paths.contains(&"build/tools/node_modules".to_string()));
    assert!(all_rel_paths.contains(&"target-e2e".to_string()));
    assert!(all_rel_paths.contains(&".zig-cache".to_string()));

    let _ = fs::remove_dir_all(root_a);
    let _ = fs::remove_dir_all(root_b);
}

#[test]
fn roots_subcommand_outputs_valid_json() {
    let root = make_temp_dir("clean-my-code-roots-cmd");
    let output = Command::new(env!("CARGO_BIN_EXE_clean-my-code"))
        .arg("--root")
        .arg(&root)
        .args(["roots", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("roots --json must be valid JSON");
    assert_eq!(parsed["roots"].as_array().unwrap().len(), 1);
    let _ = fs::remove_dir_all(root);
}
