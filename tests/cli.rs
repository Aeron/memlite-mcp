use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

use sha2::{Digest, Sha256};

fn run_stats(project: &Path, db_dir: &Path, log_file: Option<&Path>) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_memlite"));
    command
        .args(["tool", "stats", "--format", "json"])
        .arg("--project-path")
        .arg(project)
        .arg("--db-dir")
        .arg(db_dir)
        .env("RUST_LOG", "trace");
    if let Some(log_file) = log_file {
        command.arg("--log-file").arg(log_file);
    }
    command.output().unwrap()
}

#[test]
fn help_and_version_use_memlite_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_memlite"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("Usage: memlite "), "{help}");

    // Checking the version name independently of the Cargo package name
    let output = Command::new(env!("CARGO_BIN_EXE_memlite"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("memlite {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn tool_json_output_omits_logs() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let output = run_stats(project.path(), db_dir.path(), None);

    assert!(
        output.status.success(),
        "tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
}

#[test]
fn tool_stats_rejects_dangling_database_symlink_and_failed_lookup() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let digest = Sha256::digest(project.to_str().unwrap().as_bytes());
    let hash = u64::from_be_bytes(digest[..8].try_into().unwrap());
    let db_path = db_dir.path().join(format!("fixture-{hash:016x}.db"));
    let target = db_dir.path().join("missing.db");
    symlink(&target, &db_path).unwrap();

    let output = run_stats(&project, db_dir.path(), None);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("expected a regular file"), "{error}");
    assert_eq!(fs::read_link(&db_path).unwrap(), target);
    assert!(!target.exists());

    fs::File::create(&target).unwrap();
    let output = run_stats(&project, &target, None);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("checking database path"), "{error}");
}

#[test]
fn tool_delete_missing_memory_reports_false() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_memlite"))
        .args(["tool", "delete", "999", "--format", "json"])
        .arg("--project-path")
        .arg(project.path())
        .arg("--db-dir")
        .arg(db_dir.path())
        .output()
        .unwrap();

    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value, serde_json::json!({"deleted": false, "id": 999}));
}

#[test]
fn failed_first_store_leaves_no_database_or_model_lock() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_memlite"))
        .args([
            "tool",
            "store",
            "test content",
            "--memory-type",
            "project",
            "--summary",
            "test summary",
            "--embedding-model",
            "bge-m3",
        ])
        .arg("--project-path")
        .arg(project.path())
        .arg("--db-dir")
        .arg(db_dir.path())
        .arg("--embedding-cache-dir")
        .arg(project.path().join("cache"))
        .env_remove("HF_HOME")
        .env("HF_ENDPOINT", "invalid://memlite-test")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("embedding"));
    assert_eq!(std::fs::read_dir(db_dir.path()).unwrap().count(), 0);

    // Checking default-model access after another model failed before its first insert
    let output = run_stats(project.path(), db_dir.path(), None);
    assert!(
        output.status.success(),
        "tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn tool_honors_explicit_log_file() {
    let project = tempfile::tempdir().unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let log_file = project.path().join("memlite.log");
    let output = run_stats(project.path(), db_dir.path(), Some(&log_file));

    assert!(
        output.status.success(),
        "tool failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert!(log_file.is_file());
    serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap();
}
