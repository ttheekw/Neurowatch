use anyhow::Context as _;

/// The recording index: `<local data dir>/neurowatch/neurowatch.db`.
pub fn open_db() -> anyhow::Result<rusqlite::Connection> {
    let dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("neurowatch");
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Cannot create DB directory: {}", dir.display()))?;
    private_dir(&dir);
    let path = dir.join("neurowatch.db");
    tracing::info!(path = %path.display(), "Opening SQLite database");
    make_private_db(&path).with_context(|| format!("Cannot create DB: {}", path.display()))?;
    let conn = rusqlite::Connection::open(&path)
        .with_context(|| format!("Cannot open DB: {}", path.display()))?;
    conn.execute_batch("PRAGMA journal_mode=WAL;")
        .context("Failed to enable WAL mode")?;
    // A write-ahead log that grew (a long indexing pass) shrinks again after
    // the next checkpoint instead of keeping its largest size for ever.
    conn.execute_batch(&format!("PRAGMA journal_size_limit={WAL_SIZE_LIMIT};"))
        .context("Failed to limit the write-ahead log")?;
    crate::db::schema::apply_migrations(&conn)?;
    if let Some((before, after)) = compact(&conn, COMPACT_ABOVE_BYTES) {
        tracing::info!(
            before_mb = before / (1024 * 1024),
            after_mb = after / (1024 * 1024),
            "Recording index compacted"
        );
    }
    Ok(conn)
}

/// Free space inside the database from which it is compacted at start: a
/// quarter of the file, and at least this much. Deleted rows (events and
/// recordings cleaned up) leave pages SQLite keeps for ever otherwise.
const COMPACT_ABOVE_BYTES: u64 = 16 * 1024 * 1024;

/// Rewrite the database without its free pages when they are a quarter of
/// it and at least `least_bytes`; its size before and after, if it did.
fn compact(conn: &rusqlite::Connection, least_bytes: u64) -> Option<(u64, u64)> {
    let number = |pragma: &str| -> Option<u64> {
        conn.query_row(&format!("PRAGMA {pragma}"), [], |row| row.get::<_, i64>(0))
            .ok()
            .and_then(|n| u64::try_from(n).ok())
    };
    let page = number("page_size")?;
    let pages = number("page_count")?;
    let free = number("freelist_count")?;
    if free.saturating_mul(4) < pages || free.saturating_mul(page) < least_bytes {
        return None;
    }
    if let Err(error) = conn.execute_batch("VACUUM;") {
        // Not enough room to rewrite it, or it is in use: it works as it is.
        tracing::warn!(%error, "Could not compact the recording index");
        return None;
    }
    Some((
        pages.saturating_mul(page),
        number("page_count")?.saturating_mul(page),
    ))
}

/// Largest write-ahead log kept after a checkpoint.
const WAL_SIZE_LIMIT: u64 = 32 * 1024 * 1024;

/// An empty in-memory database with the schema, private to its connection.
/// For tests: they must never open the user's real database, and tests that
/// run in parallel must not share one file (enabling WAL on a shared file
/// fails with "database is locked").
pub fn open_in_memory() -> anyhow::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_in_memory().context("Cannot open in-memory DB")?;
    crate::db::schema::apply_migrations(&conn)?;
    Ok(conn)
}

/// Make `dir` owner-only (Unix), tightening one an earlier version left loose.
/// It holds the recording index and the desktop's own logs; a failure only
/// leaves it as it was.
pub(crate) fn private_dir(dir: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
            tracing::warn!(dir = %dir.display(), error = %e, "Could not make the folder private");
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Create the SQLite file at `path` owner-only (Unix) before SQLite opens it,
/// and tighten one (and its `-wal`, `-shm` and `-journal` files) an earlier
/// version left loose. SQLite gives the files it adds later the database
/// file's own permissions. The database lists cameras, events and recordings.
pub(crate) fn make_private_db(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        let name = path.as_os_str().to_owned();
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut file = name.clone();
            file.push(suffix);
            match std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod compact_tests {
    /// The database was never compacted: what cleanup deleted stayed as
    /// free pages inside the file.
    #[test]
    fn a_database_that_is_mostly_free_pages_is_compacted_at_start() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (x BLOB);").unwrap();
        for _ in 0..200 {
            conn.execute("INSERT INTO t VALUES (zeroblob(4000))", [])
                .unwrap();
        }
        assert_eq!(super::compact(&conn, 1), None, "nothing free: left alone");
        conn.execute("DELETE FROM t WHERE rowid > 20", []).unwrap();
        assert_eq!(
            super::compact(&conn, 64 * 1024 * 1024),
            None,
            "too little to be worth a rewrite"
        );
        let (before, after) = super::compact(&conn, 1).expect("compacted");
        assert!(after * 2 < before, "{before} -> {after}");
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 20);
    }
}

#[cfg(all(test, unix))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::unreachable
)] // test code
mod private_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &std::path::Path) -> u32 {
        std::fs::metadata(path)
            .expect("exists")
            .permissions()
            .mode()
            & 0o777
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-private-db-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_new_database_and_the_files_sqlite_adds_are_owner_only() {
        let dir = scratch("new");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o775)).expect("loose");
        private_dir(&dir);
        assert_eq!(mode(&dir), 0o700);
        let path = dir.join("index.db");
        make_private_db(&path).expect("created");
        let conn = rusqlite::Connection::open(&path).expect("opens");
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE t (x); INSERT INTO t VALUES (1);",
        )
        .expect("writes");
        for file in ["index.db", "index.db-wal", "index.db-shm"] {
            assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
        }
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_database_an_earlier_version_left_readable_is_tightened_and_kept() {
        let dir = scratch("old");
        let path = dir.join("index.db");
        {
            let conn = rusqlite::Connection::open(&path).expect("opens");
            conn.execute_batch(
                "PRAGMA journal_mode=WAL; CREATE TABLE t (x); INSERT INTO t VALUES (7);",
            )
            .expect("writes");
            // Leave -wal and -shm behind, as a running or crashed recorder does.
            std::mem::forget(conn);
        }
        for file in ["index.db", "index.db-wal", "index.db-shm"] {
            std::fs::set_permissions(dir.join(file), std::fs::Permissions::from_mode(0o644))
                .expect("loose");
        }
        make_private_db(&path).expect("tightened");
        for file in ["index.db", "index.db-wal", "index.db-shm"] {
            assert_eq!(mode(&dir.join(file)), 0o600, "{file}");
        }
        let conn = rusqlite::Connection::open(&path).expect("opens");
        let kept: i64 = conn
            .query_row("SELECT x FROM t", [], |row| row.get(0))
            .expect("kept");
        assert_eq!(kept, 7);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
