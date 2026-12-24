//! Search and evaluation must reflect the files on disk, not the last
//! `hief index build`.

use std::path::Path;
use std::process::Command;

use hief::config::Config;
use hief::db::Database;

const GOLDEN: &str = r#"
[metadata]
name = "bans"
description = "banned calls"

[[cases]]
id = "no-banned"
name = "No banned_fn"
priority = "critical"
[cases.checks]
must_not_contain = ["banned_fn("]
"#;

fn write_file(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent dirs");
    std::fs::write(path, content).expect("write file");
}

/// Log level is left at its default on purpose: logs must not reach stdout.
fn hief_json(cwd: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_hief"))
        .current_dir(cwd)
        .env_remove("RUST_LOG")
        .arg("--json")
        .args(args)
        .output()
        .expect("run hief");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("stdout is only JSON")
}

async fn count(db: &Database, sql: &str) -> i64 {
    let mut rows = db.conn().query(sql, ()).await.expect("query");
    let row = rows.next().await.expect("rows").expect("row");
    row.get(0).expect("count")
}

#[tokio::test]
async fn evaluation_sees_code_added_and_removed_after_indexing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    write_file(&root.join(".hief/golden/bans.toml"), GOLDEN);
    write_file(&root.join("src/a.rs"), "pub fn fine() {}\n");
    let config = Config::default();
    let db = Database::open(&Config::db_path(root)).await.expect("db");

    let score = async || {
        let results = hief::eval::run(&db, root, &config, None)
            .await
            .expect("eval");
        (results[0].overall_score, results[0].passed)
    };

    assert_eq!(score().await, (1.0, true));
    write_file(&root.join("src/b.rs"), "pub fn banned_fn() {}\n");
    assert_eq!(score().await, (0.0, false));
    write_file(&root.join("src/b.rs"), "pub fn ok() {}\n");
    assert_eq!(score().await, (1.0, true));
}

#[tokio::test]
async fn evaluation_fails_when_the_index_cannot_be_refreshed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    write_file(&root.join(".hief/golden/bans.toml"), GOLDEN);
    let mut config = Config::default();
    config.vectors.enabled = true;
    config.vectors.metric = "no-such-metric".to_string();
    let db = Database::open(&Config::db_path(root)).await.expect("db");

    assert!(hief::eval::run(&db, root, &config, None).await.is_err());
}

#[test]
fn cli_search_sees_new_code_and_prints_only_json() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    write_file(&root.join("hief.toml"), "[hief]\nversion = \"0.5.0\"\n");
    write_file(&root.join("src/a.rs"), "pub fn fine() {}\n");
    hief_json(root, &["index", "build"]);

    write_file(&root.join("src/b.rs"), "pub fn added_later() {}\n");
    let found = hief_json(root, &["index", "search", "added_later"]);
    assert_eq!(found[0]["file_path"], "src/b.rs");
}

/// A file that can no longer be read as text must not keep its old chunks.
#[tokio::test]
async fn unreadable_file_leaves_the_index() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    write_file(&root.join("src/a.rs"), "pub fn alpha() {}\n");
    let config = Config::default();
    let db = Database::open(&Config::db_path(root)).await.expect("db");
    let build = async || {
        hief::index::build(&db, root, &config.index, &config.vectors)
            .await
            .expect("build")
    };

    assert_eq!(build().await.files_new, 1);
    std::fs::write(root.join("src/a.rs"), [0xff, 0xfe, 0x00]).expect("write binary");
    assert_eq!(build().await.files_removed, 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM chunks").await, 0);
}

/// Several servers can share one project, and each refreshes on every search.
/// Separate `Database` values stand in for separate processes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_builds_neither_fail_nor_duplicate_chunks() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path().to_path_buf();
    let mut config = Config::default();
    config.vectors.enabled = true;
    for i in 0..10 {
        write_file(&root.join(format!("src/f{i}.rs")), "pub fn start() {}\n");
    }

    let mut tasks = Vec::new();
    for worker in 0..4 {
        let (root, config) = (root.clone(), config.clone());
        let db = Database::open(&Config::db_path(&root)).await.expect("db");
        tasks.push(tokio::spawn(async move {
            for round in 0..10 {
                write_file(
                    &root.join(format!("src/f{round}.rs")),
                    &format!("pub fn w{worker}_{round}() {{}}\n"),
                );
                hief::index::build(&db, &root, &config.index, &config.vectors)
                    .await
                    .expect("concurrent build");
            }
        }));
    }
    for task in tasks {
        task.await.expect("worker");
    }

    let db = Database::open(&Config::db_path(&root)).await.expect("db");
    hief::index::build(&db, &root, &config.index, &config.vectors)
        .await
        .expect("final build");
    for table in ["chunks", "file_meta", "code_vectors"] {
        assert_eq!(
            count(&db, &format!("SELECT COUNT(*) FROM {table}")).await,
            10,
            "{table}"
        );
    }
}
