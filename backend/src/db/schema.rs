use rusqlite::Connection;

pub fn init_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;
        PRAGMA busy_timeout = 30000;
        PRAGMA synchronous = NORMAL;
        PRAGMA temp_store = MEMORY;
        PRAGMA cache_size = -65536;
        PRAGMA mmap_size = 268435456;

        CREATE TABLE IF NOT EXISTS libraries (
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

        CREATE TABLE IF NOT EXISTS components (
            id TEXT PRIMARY KEY,
            library_id TEXT NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
            name TEXT NOT NULL,
            file_path TEXT NOT NULL,
            framework TEXT NOT NULL DEFAULT 'vue',
            description TEXT,
            props_json TEXT NOT NULL DEFAULT '[]',
            events_json TEXT NOT NULL DEFAULT '[]',
            slots_json TEXT NOT NULL DEFAULT '[]',
            tags_json TEXT NOT NULL DEFAULT '[]',
            source_content TEXT,
            UNIQUE(library_id, file_path)
        );

        CREATE TABLE IF NOT EXISTS component_docs (
            component_id TEXT PRIMARY KEY REFERENCES components(id) ON DELETE CASCADE,
            content TEXT NOT NULL DEFAULT ''
        );

        CREATE TABLE IF NOT EXISTS component_examples (
            id TEXT PRIMARY KEY,
            component_id TEXT NOT NULL REFERENCES components(id) ON DELETE CASCADE,
            title TEXT NOT NULL,
            code TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS api_keys (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            key_hash TEXT NOT NULL UNIQUE,
            key_prefix TEXT NOT NULL,
            key_secret TEXT,
            created_at TEXT NOT NULL,
            last_used_at TEXT
        );

        CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            username TEXT NOT NULL UNIQUE COLLATE NOCASE,
            password_hash TEXT NOT NULL,
            role TEXT NOT NULL DEFAULT 'user',
            display_name TEXT,
            created_at TEXT NOT NULL,
            last_login_at TEXT
        );

        CREATE TABLE IF NOT EXISTS sessions (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            token_hash TEXT NOT NULL UNIQUE,
            expires_at TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_sessions_user ON sessions(user_id);
        CREATE INDEX IF NOT EXISTS idx_sessions_expires ON sessions(expires_at);

        CREATE TABLE IF NOT EXISTS sync_tasks (
            id TEXT PRIMARY KEY,
            library_id TEXT,
            status TEXT NOT NULL DEFAULT 'pending',
            progress INTEGER NOT NULL DEFAULT 0,
            message TEXT NOT NULL DEFAULT '',
            started_at TEXT NOT NULL,
            finished_at TEXT,
            heartbeat_at TEXT
        );

        CREATE TABLE IF NOT EXISTS app_logs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            level TEXT NOT NULL,
            message TEXT NOT NULL,
            context TEXT,
            created_at TEXT NOT NULL
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS components_fts USING fts5(
            component_id UNINDEXED,
            library_id UNINDEXED,
            library_name,
            name,
            description,
            props_text,
            events_text,
            tags_text,
            source_snippet,
            tokenize = 'unicode61'
        );

        CREATE TABLE IF NOT EXISTS app_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL DEFAULT '',
            updated_at TEXT NOT NULL
        );
        ",
    )?;

    // Migrations for existing DBs
    let _ = conn.execute(
        "ALTER TABLE libraries ADD COLUMN source_type TEXT NOT NULL DEFAULT 'git'",
        [],
    );
    let _ = conn.execute("ALTER TABLE libraries ADD COLUMN last_error TEXT", []);
    let _ = conn.execute("ALTER TABLE libraries ADD COLUMN synced_commit TEXT", []);
    let _ = conn.execute("ALTER TABLE api_keys ADD COLUMN key_secret TEXT", []);
    let _ = conn.execute("ALTER TABLE sync_tasks ADD COLUMN processed INTEGER", []);
    let _ = conn.execute("ALTER TABLE sync_tasks ADD COLUMN total INTEGER", []);
    let _ = conn.execute(
        "ALTER TABLE sync_tasks ADD COLUMN component_count INTEGER",
        [],
    );
    let _ = conn.execute("ALTER TABLE sync_tasks ADD COLUMN mode TEXT", []);
    let _ = conn.execute("ALTER TABLE sync_tasks ADD COLUMN heartbeat_at TEXT", []);

    // Old databases created sync_tasks.library_id as a foreign key with
    // ON DELETE CASCADE. That erased task history when a library was removed.
    // SQLite cannot drop a constraint, so rebuild the table once when detected.
    if sync_tasks_has_library_fk(conn)? {
        conn.execute_batch(
            "
            PRAGMA foreign_keys = OFF;
            BEGIN;
            CREATE TABLE sync_tasks_rebuilt (
                id TEXT PRIMARY KEY,
                library_id TEXT,
                status TEXT NOT NULL DEFAULT 'pending',
                progress INTEGER NOT NULL DEFAULT 0,
                message TEXT NOT NULL DEFAULT '',
                started_at TEXT NOT NULL,
                finished_at TEXT,
                heartbeat_at TEXT,
                processed INTEGER,
                total INTEGER,
                component_count INTEGER,
                mode TEXT
            );
            INSERT INTO sync_tasks_rebuilt (
                id, library_id, status, progress, message, started_at,
                finished_at, heartbeat_at, processed, total, component_count, mode
            )
            SELECT
                id, library_id, status, progress, message, started_at,
                finished_at, heartbeat_at, processed, total, component_count, mode
            FROM sync_tasks;
            DROP TABLE sync_tasks;
            ALTER TABLE sync_tasks_rebuilt RENAME TO sync_tasks;
            COMMIT;
            PRAGMA foreign_keys = ON;
            ",
        )?;
    }
    let _ = conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_components_library ON components(library_id);
        CREATE INDEX IF NOT EXISTS idx_components_library_name ON components(library_id, name);
        CREATE INDEX IF NOT EXISTS idx_sync_tasks_library ON sync_tasks(library_id);
        CREATE INDEX IF NOT EXISTS idx_sync_tasks_status ON sync_tasks(status);
        CREATE INDEX IF NOT EXISTS idx_sync_tasks_heartbeat ON sync_tasks(status, heartbeat_at);
        CREATE INDEX IF NOT EXISTS idx_component_examples_cid ON component_examples(component_id);
        CREATE INDEX IF NOT EXISTS idx_app_logs_created ON app_logs(created_at);
        ",
    );

    Ok(())
}
fn sync_tasks_has_library_fk(conn: &Connection) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_list(sync_tasks)")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(2))?;
    for table in rows {
        if table?.eq_ignore_ascii_case("libraries") {
            return Ok(true);
        }
    }
    Ok(false)
}
