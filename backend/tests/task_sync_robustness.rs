use chrono::{Duration, Utc};
use compira_mcp::{Database, SyncTask};

fn setup_db() -> (Database, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = Database::open(&dir.path().join("test.db").to_string_lossy()).expect("open db");
    (db, dir)
}

fn make_library(db: &Database, id: &str) {
    db.create_library_with_id(
        id,
        id,
        "https://example.com/repo.git",
        "main",
        &format!("./repos/{id}"),
        None,
        "git",
    )
    .expect("create library");
}

fn stale_task(db: &Database, status: &str, age_secs: i64) -> SyncTask {
    let task = db.create_sync_task("lib").expect("create task");
    let conn = compira_mcp::test_only_connection(&db);
    conn.execute(
        "UPDATE sync_tasks SET status = ?1, started_at = ?2 WHERE id = ?3",
        rusqlite::params![
            status,
            (Utc::now() - Duration::seconds(age_secs)).to_rfc3339(),
            task.id
        ],
    )
    .expect("age task");
    drop(conn);
    db.get_sync_task(&task.id).expect("get task").unwrap()
}

#[test]
fn heartbeat_and_reap_recover_orphaned_tasks() {
    let (db, _dir) = setup_db();
    make_library(&db, "lib");

    let stale = stale_task(&db, "running", 120);
    db.heartbeat_sync_task(&stale.id).expect("heartbeat");
    let fresh = db.get_sync_task(&stale.id).unwrap().unwrap();
    assert!(fresh.heartbeat_at.is_some());

    let reaped = db.reap_stale_sync_tasks(60, 300).expect("reap stale tasks");
    assert!(reaped.is_empty(), "fresh heartbeat must protect task");

    let conn = compira_mcp::test_only_connection(&db);
    conn.execute(
        "UPDATE sync_tasks SET heartbeat_at = ?1 WHERE id = ?2",
        rusqlite::params![(Utc::now() - Duration::seconds(120)).to_rfc3339(), stale.id],
    )
    .unwrap();
    drop(conn);

    let reaped = db.reap_stale_sync_tasks(60, 300).unwrap();
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].status, "failed");
    assert!(reaped[0].message.contains("timed out"));
}

#[test]
fn stale_pending_task_is_reaped_without_heartbeat() {
    let (db, _dir) = setup_db();
    make_library(&db, "lib");
    let _stale = stale_task(&db, "pending", 120);
    let reaped = db.reap_stale_sync_tasks(60, 60).unwrap();
    assert_eq!(reaped.len(), 1);
}

#[test]
fn cancel_and_filter_tasks_by_status() {
    let (db, _dir) = setup_db();
    make_library(&db, "lib");
    let task = db.create_sync_task("lib").unwrap();

    assert!(db.cancel_sync_task(&task.id).unwrap());
    let cancelled = db.get_sync_task(&task.id).unwrap().unwrap();
    assert_eq!(cancelled.status, "cancelled");

    assert_eq!(
        db.list_sync_tasks(None, Some("cancelled"), 100)
            .unwrap()
            .len(),
        1
    );
    assert!(db
        .list_sync_tasks(None, Some("running"), 100)
        .unwrap()
        .is_empty());
    assert_eq!(db.list_sync_tasks(Some("lib"), None, 1).unwrap().len(), 1);
}

#[test]
fn delete_library_keeps_task_history() {
    let (db, _dir) = setup_db();
    make_library(&db, "lib");
    let task = db.create_sync_task("lib").unwrap();

    db.delete_library("lib").unwrap();

    let historical = db.get_sync_task(&task.id).unwrap();
    assert!(
        historical.is_some(),
        "task history must survive library deletion"
    );
}
