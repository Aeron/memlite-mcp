use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};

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

fn fixture_db_path(project: &Path, db_dir: &Path) -> PathBuf {
    let digest = Sha256::digest(project.to_str().unwrap().as_bytes());
    let hash = u64::from_be_bytes(digest[..8].try_into().unwrap());
    db_dir.join(format!("fixture-{hash:016x}.db"))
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
    assert!(help.contains("512 tokens for every model"), "{help}");
    assert!(
        help.contains("multilingual") && !help.contains("8192"),
        "{help}"
    );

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
    let db_path = fixture_db_path(&project, db_dir.path());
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

#[tokio::test]
async fn tool_list_preserves_text_and_json_output() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().canonicalize().unwrap().join("fixture");
    fs::create_dir(&project).unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let db_path = fixture_db_path(&project, db_dir.path());
    fs::File::create(&db_path).unwrap();
    let output = run_stats(&project, db_dir.path(), None);
    assert!(output.status.success(), "{output:?}");

    let content = "full content \u{1b}[31m\ncafé";
    let db = libsql::Builder::new_local(&db_path).build().await.unwrap();
    db.connect()
        .unwrap()
        .execute(
            "insert into memories (content, summary, context, created_at, updated_at, type)
             values (?, 'fixture summary', 'fixture context', 1, 1, 'project')",
            libsql::params![content],
        )
        .await
        .unwrap();

    let list = |format, include_content| {
        let output = Command::new(env!("CARGO_BIN_EXE_memlite"))
            .args(["tool", "list", "--format", format])
            .args(["--include-content", include_content])
            .arg("--project-path")
            .arg(&project)
            .arg("--db-dir")
            .arg(db_dir.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let full = list("text", "true");
    assert!(
        full.contains("context: fixture context\ncontent:\n  full content \\u{1b}[31m\n  café\n"),
        "{full}"
    );
    assert!(
        !full.contains('\u{1b}') && !full.contains("summary:"),
        "{full}"
    );
    let compact = list("text", "false");
    assert!(compact.contains("summary: fixture summary\n"), "{compact}");
    assert!(
        !compact.contains("fixture context") && !compact.contains("full content"),
        "{compact}"
    );

    let full: serde_json::Value = serde_json::from_str(&list("json", "true")).unwrap();
    let compact: serde_json::Value = serde_json::from_str(&list("json", "false")).unwrap();
    assert_eq!(full[0]["id"], compact[0]["id"]);
    assert_eq!(full[0]["content"], content);
    assert_eq!(full[0]["context"], "fixture context");
    assert!(full[0].get("summary").is_none());
    assert_eq!(compact[0]["summary"], "fixture summary");
    assert!(compact[0].get("content").is_none() && compact[0].get("context").is_none());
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
