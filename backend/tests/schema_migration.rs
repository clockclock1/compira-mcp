//! Regression tests for `sync_tasks` schema migrations on existing databases.

use compira_mcp::db::init_schema;
use rusqlite::Connection;

/// Build a database that predates the task-history fix: `sync_tasks.library_id`
/// still carries the `ON DELETE CASCADE` foreign key.
fn legacy_database() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "
        PRAGMA foreign_keys = ON;
        CREATE TABLE libraries (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            repo_url TEXT NOT NULL,
            branch TEXT NOT NULL DEFAULT 'main',
            local_path TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            component_count INTEGER NOT NULL DEFAULT 0,
            rules TEXT,
            last_synced_at TEXT,
            created_at TEXT NOT NULL
        );
        CREATE TABLE sync_tasks (
            id TEXT PRIMARY KEY,
            library_id TEXT REFERENCES libraries(id) ON DELETE CASCADE,
            status TEXT NOT NULL DEFAULT 'pending',
            progress INTEGER NOT NULL DEFAULT 0,
            message TEXT NOT NULL DEFAULT '',
            started_at TEXT NOT NULL,
            finished_at TEXT
        );
        INSERT INTO libraries (id, name, repo_url, local_path, created_at)
            VALUES ('lib-1', 'Legacy', 'https://example.com/repo.git', '/tmp/lib-1', '2024-01-01T00:00:00Z');
        INSERT INTO sync_tasks (id, library_id, status, message, started_at)
            VALUES ('task-1', 'lib-1', 'completed', 'done', '2024-01-01T00:00:01Z');
        ",
    )
    .unwrap();
    conn
}

#[test]
fn migrating_legacy_sync_tasks_drops_cascade_and_keeps_history() {
    let conn = legacy_database();
    init_schema(&conn).unwrap();

    let fk_tables: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA foreign_key_list(sync_tasks)").unwrap();
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(2))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        rows
    };
    assert!(
        fk_tables.is_empty(),
        "sync_tasks should no longer reference libraries, found {fk_tables:?}"
    );

    let kept: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sync_tasks WHERE id = 'task-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1, "existing task history must survive the rebuild");

    // New columns added by the migration must exist and accept writes.
    conn.execute(
        "UPDATE sync_tasks SET heartbeat_at = '2024-01-01T00:00:05Z', processed = 3, total = 3, component_count = 3, mode = 'full' WHERE id = 'task-1'",
        [],
    )
    .unwrap();

    // Deleting the library must keep the task row now that the cascade is gone.
    conn.execute("DELETE FROM libraries WHERE id = 'lib-1'", [])
        .unwrap();
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM sync_tasks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(remaining, 1, "task history must outlive its library");
}

#[test]
fn migrating_is_idempotent() {
    let conn = legacy_database();
    init_schema(&conn).unwrap();
    init_schema(&conn).unwrap();

    let mut stmt = conn.prepare("PRAGMA foreign_key_list(sync_tasks)").unwrap();
    let rows: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(2))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(rows.is_empty());
}
