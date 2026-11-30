use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tokio::sync::{Semaphore, oneshot};
use uuid::Uuid;
use zing_ipc::{
    AppSettings, CategoryKind, CategoryRule, ChecksumSpec, ConflictPolicy, CookieSpec,
    DownloadErrorInfo, DownloadState, DownloadSummary, FtpMode, GrabberAsset, GrabberProject,
    GrabberRunState, MediaSelection, ProxyConfig, QueueConfig, RedactedHeaders, SegmentSpan,
    SourceKind, SyncTrackedUrl, redact_url_userinfo,
};

use crate::categories::default_categories;
use crate::error::CoreError;
use crate::scheduler::default_queues;
use crate::storage::vault::{CredentialVault, dpapi_protect, dpapi_unprotect};

const WRITE_QUEUE_CAPACITY: usize = 256;
const READ_POOL_MAX_CONNS: usize = 2;
const SCHEMA_VERSION: i64 = 1;

const SQL_SELECT_DOWNLOAD_BY_ID: &str = "
    SELECT
        id, url, source_page_url, filename, save_dir, part_path,
        category, queue_id, state, total_bytes, downloaded_bytes,
        resumable, max_connections, speed_limit_bps, source_kind,
        etag, last_modified, expected_checksum_json, error_json,
        headers_json, cookies_json, link_refresh_armed,
        created_at_ms, completed_at_ms, proxy_blob, ftp_mode,
        conflict_policy, explicit_save_dir,
        headers_blob, cookies_blob, ephemeral_session, explicit_category, media_selection_json
    FROM downloads WHERE id = ?1
";

const SQL_SELECT_ALL_DOWNLOADS: &str = "
    SELECT
        id, url, source_page_url, filename, save_dir, part_path,
        category, queue_id, state, total_bytes, downloaded_bytes,
        resumable, max_connections, speed_limit_bps, source_kind,
        etag, last_modified, expected_checksum_json, error_json,
        headers_json, cookies_json, link_refresh_armed,
        created_at_ms, completed_at_ms, proxy_blob, ftp_mode,
        conflict_policy, explicit_save_dir,
        headers_blob, cookies_blob, ephemeral_session, explicit_category, media_selection_json
    FROM downloads ORDER BY created_at_ms DESC, id DESC
";

const SQL_SELECT_ALL_DOWNLOAD_SUMMARIES: &str = "
    SELECT
        id, url, source_page_url, filename, save_dir,
        category, queue_id, state, total_bytes, downloaded_bytes,
        resumable, max_connections, speed_limit_bps, source_kind,
        etag, last_modified, expected_checksum_json, error_json,
        link_refresh_armed, created_at_ms, completed_at_ms
    FROM downloads ORDER BY created_at_ms DESC, id DESC
";

const SQL_SELECT_QUEUED_IN_QUEUE: &str = "
    SELECT
        id, url, source_page_url, filename, save_dir, part_path,
        category, queue_id, state, total_bytes, downloaded_bytes,
        resumable, max_connections, speed_limit_bps, source_kind,
        etag, last_modified, expected_checksum_json, error_json,
        headers_json, cookies_json, link_refresh_armed,
        created_at_ms, completed_at_ms, proxy_blob, ftp_mode,
        conflict_policy, explicit_save_dir,
        headers_blob, cookies_blob, ephemeral_session, explicit_category, media_selection_json
    FROM downloads WHERE queue_id = ?1 AND state = 'queued' ORDER BY created_at_ms ASC, id ASC
";

const SQL_SELECT_QUEUED_IN_QUEUE_LIMITED: &str = "
    SELECT
        id, url, source_page_url, filename, save_dir, part_path,
        category, queue_id, state, total_bytes, downloaded_bytes,
        resumable, max_connections, speed_limit_bps, source_kind,
        etag, last_modified, expected_checksum_json, error_json,
        headers_json, cookies_json, link_refresh_armed,
        created_at_ms, completed_at_ms, proxy_blob, ftp_mode,
        conflict_policy, explicit_save_dir,
        headers_blob, cookies_blob, ephemeral_session, explicit_category, media_selection_json
    FROM downloads WHERE queue_id = ?1 AND state = 'queued' ORDER BY created_at_ms ASC, id ASC LIMIT ?2
";

const SQL_FIND_RESUMABLE_BY_PART_PATH: &str = "
    SELECT
        id, url, source_page_url, filename, save_dir, part_path,
        category, queue_id, state, total_bytes, downloaded_bytes,
        resumable, max_connections, speed_limit_bps, source_kind,
        etag, last_modified, expected_checksum_json, error_json,
        headers_json, cookies_json, link_refresh_armed,
        created_at_ms, completed_at_ms, proxy_blob, ftp_mode,
        conflict_policy, explicit_save_dir,
        headers_blob, cookies_blob, ephemeral_session, explicit_category, media_selection_json
    FROM downloads
    WHERE part_path = ?1 AND id != ?2 AND state IN ('paused', 'error', 'queued')
    ORDER BY created_at_ms DESC
    LIMIT 1
";

/// Full persisted record for a download including request headers/cookies/proxy.
/// Custom `Debug` redacts URL userinfo, sensitive headers, cookies, and proxy credentials.
#[derive(Clone)]
pub struct PersistedDownload {
    pub summary: DownloadSummary,
    pub headers: HashMap<String, String>,
    pub cookies: Vec<CookieSpec>,
    pub part_path: String,
    pub proxy: Option<ProxyConfig>,
    pub ftp_mode: FtpMode,
    pub conflict_policy: ConflictPolicy,
    pub explicit_save_dir: bool,
    pub explicit_category: bool,
    pub ephemeral_session: bool,
    pub media_selection: Option<MediaSelection>,
}

impl std::fmt::Debug for PersistedDownload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut safe_summary = self.summary.clone();
        safe_summary.url = redact_url_userinfo(&safe_summary.url);
        safe_summary.source_page_url = safe_summary
            .source_page_url
            .as_deref()
            .map(redact_url_userinfo);
        f.debug_struct("PersistedDownload")
            .field("summary", &safe_summary)
            .field("headers", &RedactedHeaders(&self.headers))
            .field("cookies", &self.cookies)
            .field("part_path", &self.part_path)
            .field("proxy", &self.proxy)
            .field("ftp_mode", &self.ftp_mode)
            .field("conflict_policy", &self.conflict_policy)
            .field("explicit_save_dir", &self.explicit_save_dir)
            .field("explicit_category", &self.explicit_category)
            .field("ephemeral_session", &self.ephemeral_session)
            .finish()
    }
}

type DbJob = Box<dyn FnOnce(&mut Connection) + Send + 'static>;

struct ReadConnPool {
    path: PathBuf,
    conns: Mutex<Vec<Connection>>,
    permits: Arc<Semaphore>,
}

impl std::fmt::Debug for ReadConnPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReadConnPool")
            .field("path", &self.path)
            .finish()
    }
}

impl ReadConnPool {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            conns: Mutex::new(Vec::with_capacity(READ_POOL_MAX_CONNS)),
            permits: Arc::new(Semaphore::new(READ_POOL_MAX_CONNS)),
        }
    }

    fn checkout(&self) -> Result<Connection, CoreError> {
        if let Ok(mut guard) = self.conns.lock()
            && let Some(conn) = guard.pop()
        {
            return Ok(conn);
        }
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch(
            "
            PRAGMA busy_timeout = 5000;
            PRAGMA query_only = ON;
            PRAGMA cache_size = -512;
            PRAGMA temp_store = MEMORY;
            PRAGMA mmap_size = 0;
            ",
        )?;
        Ok(conn)
    }

    fn checkin(&self, conn: Connection) {
        if let Ok(mut guard) = self.conns.lock()
            && guard.len() < READ_POOL_MAX_CONNS
        {
            guard.push(conn);
        }
    }

    fn clear_idle(&self) {
        if let Ok(mut guard) = self.conns.lock() {
            guard.clear();
        }
    }

    fn exec_sync<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, CoreError>,
    ) -> Result<T, CoreError> {
        let conn = self.checkout()?;
        let res = f(&conn);
        self.checkin(conn);
        res
    }
}

/// Dedicated blocking SQLite WAL actor:
/// - All writes serialize through a single dedicated OS thread owning the write `Connection`
///   with bounded semaphore backpressure.
/// - Async reads run on a small `SQLITE_OPEN_READ_ONLY` pool via `spawn_blocking` so Tokio
///   worker threads never block on SQLite locks or disk I/O.
pub(crate) struct DbActor {
    write_tx: Mutex<Option<std::sync::mpsc::Sender<DbJob>>>,
    write_permits: Arc<Semaphore>,
    read_pool: Option<Arc<ReadConnPool>>,
    writer_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for DbActor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbActor")
            .field("has_read_pool", &self.read_pool.is_some())
            .finish()
    }
}

impl DbActor {
    fn open(path: &Path) -> Result<Arc<Self>, CoreError> {
        let is_memory = path == Path::new(":memory:") || path.as_os_str().is_empty();
        let path_owned = path.to_path_buf();

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), CoreError>>(1);
        let (write_tx, write_rx) = std::sync::mpsc::channel::<DbJob>();

        let thread_path = path_owned.clone();
        let writer_thread = std::thread::Builder::new()
            .name("zing-sqlite-writer".to_string())
            .spawn(move || {
                let conn_res = init_write_connection(&thread_path);
                let mut conn = match conn_res {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        c
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                while let Ok(job) = write_rx.recv() {
                    job(&mut conn);
                }

                // Cleanly truncate WAL and update planner stats on shutdown (skip for :memory:).
                if !is_memory {
                    let _ = conn.execute_batch(
                        "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;",
                    );
                }
            })
            .map_err(|e| CoreError::Internal(format!("failed to spawn SQLite writer thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = writer_thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = writer_thread.join();
                return Err(CoreError::Internal(
                    "SQLite writer thread terminated during initialization".to_string(),
                ));
            }
        }

        let read_pool = if is_memory {
            None
        } else {
            Some(Arc::new(ReadConnPool::new(path_owned)))
        };

        Ok(Arc::new(Self {
            write_tx: Mutex::new(Some(write_tx)),
            write_permits: Arc::new(Semaphore::new(WRITE_QUEUE_CAPACITY)),
            read_pool,
            writer_thread: Mutex::new(Some(writer_thread)),
        }))
    }

    pub(crate) fn write_sync<T, F>(&self, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, CoreError> + Send + 'static,
    {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        let job: DbJob = Box::new(move |conn| {
            let _ = reply_tx.send(f(conn));
        });
        {
            let guard = self
                .write_tx
                .lock()
                .map_err(|_| CoreError::Internal("database channel mutex poisoned".to_string()))?;
            let tx = guard
                .as_ref()
                .ok_or_else(|| CoreError::Internal("SQLite writer actor is shut down".to_string()))?;
            tx.send(job).map_err(|_| {
                CoreError::Internal("SQLite writer thread closed unexpectedly".to_string())
            })?;
        }
        reply_rx.recv().map_err(|_| {
            CoreError::Internal("SQLite writer thread dropped response channel".to_string())
        })?
    }

    pub(crate) async fn write_async<T, F>(&self, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, CoreError> + Send + 'static,
    {
        let _permit = self
            .write_permits
            .acquire()
            .await
            .map_err(|_| CoreError::Internal("SQLite write semaphore closed".to_string()))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        let job: DbJob = Box::new(move |conn| {
            let _ = reply_tx.send(f(conn));
        });
        {
            let guard = self
                .write_tx
                .lock()
                .map_err(|_| CoreError::Internal("database channel mutex poisoned".to_string()))?;
            let tx = guard
                .as_ref()
                .ok_or_else(|| CoreError::Internal("SQLite writer actor is shut down".to_string()))?;
            tx.send(job).map_err(|_| {
                CoreError::Internal("SQLite writer thread closed unexpectedly".to_string())
            })?;
        }
        reply_rx.await.map_err(|_| {
            CoreError::Internal("SQLite writer thread dropped async response".to_string())
        })?
    }

    pub(crate) fn read_sync<T, F>(&self, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, CoreError> + Send + 'static,
    {
        if let Some(ref pool) = self.read_pool {
            pool.exec_sync(f)
        } else {
            self.write_sync(move |conn| f(conn))
        }
    }

    pub(crate) async fn read_async<T, F>(&self, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, CoreError> + Send + 'static,
    {
        if let Some(ref pool) = self.read_pool {
            let pool_clone = pool.clone();
            let _permit = pool
                .permits
                .acquire()
                .await
                .map_err(|_| CoreError::Internal("SQLite read pool semaphore closed".to_string()))?;
            tokio::task::spawn_blocking(move || pool_clone.exec_sync(f))
                .await
                .map_err(|e| CoreError::Internal(format!("SQLite read task failed: {e}")))?
        } else {
            self.write_async(move |conn| f(conn)).await
        }
    }

    pub(crate) async fn trim_idle_memory_async(&self) {
        if let Some(ref pool) = self.read_pool {
            pool.clear_idle();
        }
        let _ = self
            .write_async(|conn| {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE); PRAGMA shrink_memory;");
                Ok(())
            })
            .await;
    }
}

impl Drop for DbActor {
    fn drop(&mut self) {
        // Close all pooled mmap'd read-only handles BEFORE stopping the writer thread so
        // `PRAGMA wal_checkpoint(TRUNCATE)` can cleanly truncate and remove `-wal`/`-shm`.
        if let Some(ref pool) = self.read_pool
            && let Ok(mut conns) = pool.conns.lock()
        {
            conns.clear();
        }
        if let Ok(mut guard) = self.write_tx.lock() {
            guard.take();
        }
        if let Ok(mut guard) = self.writer_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

fn init_write_connection(path: &Path) -> Result<Connection, CoreError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let conn = Connection::open(path)?;
    conn.execute_batch(
        "
        PRAGMA busy_timeout = 5000;
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA journal_size_limit = 8388608;
        PRAGMA wal_autocheckpoint = 1000;
        PRAGMA cache_size = -2000;
        PRAGMA temp_store = MEMORY;
        PRAGMA mmap_size = 8388608;

        CREATE TABLE IF NOT EXISTS downloads (
            id TEXT PRIMARY KEY,
            url TEXT NOT NULL,
            source_page_url TEXT,
            filename TEXT NOT NULL,
            save_dir TEXT NOT NULL,
            part_path TEXT NOT NULL,
            category TEXT NOT NULL,
            queue_id TEXT NOT NULL,
            state TEXT NOT NULL,
            total_bytes INTEGER,
            downloaded_bytes INTEGER NOT NULL DEFAULT 0,
            resumable INTEGER NOT NULL DEFAULT 0,
            max_connections INTEGER NOT NULL,
            speed_limit_bps INTEGER,
            source_kind TEXT NOT NULL,
            etag TEXT,
            last_modified TEXT,
            expected_checksum_json TEXT,
            error_json TEXT,
            headers_json TEXT NOT NULL DEFAULT '{}',
            cookies_json TEXT NOT NULL DEFAULT '[]',
            link_refresh_armed INTEGER NOT NULL DEFAULT 0,
            created_at_ms INTEGER NOT NULL,
            completed_at_ms INTEGER,
            proxy_blob BLOB,
            ftp_mode TEXT NOT NULL DEFAULT 'passive',
            conflict_policy TEXT NOT NULL DEFAULT 'auto_rename',
            explicit_save_dir INTEGER NOT NULL DEFAULT 0,
            headers_blob BLOB,
            cookies_blob BLOB,
            ephemeral_session INTEGER NOT NULL DEFAULT 0,
            explicit_category INTEGER NOT NULL DEFAULT 0,
            media_selection_json TEXT
        );

        CREATE TABLE IF NOT EXISTS segments (
            download_id TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
            seg_index INTEGER NOT NULL,
            start_byte INTEGER NOT NULL,
            current_byte INTEGER NOT NULL,
            end_byte INTEGER NOT NULL,
            PRIMARY KEY (download_id, seg_index)
        );

        CREATE TABLE IF NOT EXISTS categories (
            id TEXT PRIMARY KEY,
            rule_json TEXT NOT NULL,
            priority INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS queues (
            id TEXT PRIMARY KEY,
            config_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS credentials (
            scope TEXT NOT NULL,
            host TEXT NOT NULL,
            realm TEXT NOT NULL DEFAULT '',
            scheme TEXT,
            domain TEXT,
            username TEXT NOT NULL,
            secret_blob BLOB NOT NULL,
            updated_at_ms INTEGER NOT NULL,
            PRIMARY KEY (scope, host, realm)
        );

        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value_json TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS grabber_projects (
            id TEXT PRIMARY KEY,
            config_json TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS grabber_assets (
            project_id TEXT NOT NULL REFERENCES grabber_projects(id) ON DELETE CASCADE,
            url TEXT NOT NULL,
            asset_json TEXT NOT NULL,
            PRIMARY KEY (project_id, url)
        );

        CREATE TABLE IF NOT EXISTS sync_items (
            id TEXT PRIMARY KEY,
            item_json TEXT NOT NULL,
            updated_at_ms INTEGER NOT NULL DEFAULT 0
        );

        CREATE INDEX IF NOT EXISTS idx_downloads_state ON downloads(state);
        CREATE INDEX IF NOT EXISTS idx_downloads_queue_state ON downloads(queue_id, state);
        CREATE INDEX IF NOT EXISTS idx_downloads_queue_state_created ON downloads(queue_id, state, created_at_ms ASC, id ASC);
        CREATE INDEX IF NOT EXISTS idx_downloads_created_id ON downloads(created_at_ms DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_downloads_url_created ON downloads(url, created_at_ms DESC);
        CREATE INDEX IF NOT EXISTS idx_downloads_part_path ON downloads(part_path);
        CREATE INDEX IF NOT EXISTS idx_grabber_assets_project ON grabber_assets(project_id);
        ",
    )?;

    // Backfill columns on pre-existing Phase 1/2/3 databases cleanly (gated by `user_version`).
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if user_version < SCHEMA_VERSION {
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN proxy_blob BLOB", []);
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN ftp_mode TEXT NOT NULL DEFAULT 'passive'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN conflict_policy TEXT NOT NULL DEFAULT 'auto_rename'",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN explicit_save_dir INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN headers_blob BLOB", []);
        let _ = conn.execute("ALTER TABLE downloads ADD COLUMN cookies_blob BLOB", []);
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN ephemeral_session INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN explicit_category INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = conn.execute(
            "ALTER TABLE downloads ADD COLUMN media_selection_json TEXT",
            [],
        );
        let _ = conn.execute(&format!("PRAGMA user_version = {SCHEMA_VERSION}"), []);
    }

    Ok(conn)
}

/// Thread-safe SQLite WAL state store backed by a dedicated blocking writer actor thread
/// and a read-only connection pool.
#[derive(Debug, Clone)]
pub struct StateDb {
    actor: Arc<DbActor>,
}

impl StateDb {
    /// Opens (or creates) the SQLite WAL database at `path` and runs schema migrations.
    pub fn open(path: &Path) -> Result<Self, CoreError> {
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        Self::open_with_save_dir(path, base)
    }

    /// Opens the SQLite WAL database and seeds built-in categories under `default_save_dir`.
    pub fn open_with_save_dir(path: &Path, default_save_dir: &Path) -> Result<Self, CoreError> {
        let actor = DbActor::open(path)?;
        let db = Self { actor };
        db.seed_defaults(default_save_dir)?;
        Ok(db)
    }

    /// Seeds default IDM categories and queues using `INSERT OR IGNORE` so user edits persist.
    pub fn seed_defaults(&self, base_save_dir: &Path) -> Result<(), CoreError> {
        let categories = default_categories(base_save_dir);
        let queues = default_queues();
        self.actor.write_sync(move |conn| {
            let tx = conn.transaction()?;
            for rule in categories {
                let json =
                    serde_json::to_string(&rule).map_err(|e| CoreError::Internal(e.to_string()))?;
                tx.execute(
                    "INSERT OR IGNORE INTO categories (id, rule_json, priority) VALUES (?1, ?2, ?3)",
                    params![rule.id, json, rule.priority],
                )?;
            }
            for q in queues {
                let json =
                    serde_json::to_string(&q).map_err(|e| CoreError::Internal(e.to_string()))?;
                tx.execute(
                    "INSERT OR IGNORE INTO queues (id, config_json) VALUES (?1, ?2)",
                    params![q.id, json],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    /// Resets built-in default category save dirs to point under `base_save_dir` when initializing.
    pub fn ensure_default_categories_base(&self, base_save_dir: &Path) -> Result<(), CoreError> {
        let count: i64 = self.actor.read_sync(|conn| {
            let c: i64 = conn.query_row("SELECT COUNT(*) FROM categories", [], |r| r.get(0))?;
            Ok(c)
        })?;
        if count == 0 {
            return self.seed_defaults(base_save_dir);
        }
        Ok(())
    }

    /// Returns a `CredentialVault` sharing this SQLite WAL actor.
    pub fn vault(&self) -> Result<CredentialVault, CoreError> {
        Ok(CredentialVault::from_actor(self.actor.clone()))
    }

    /// Best-effort idle memory trim: drops pooled read connections, runs a passive WAL checkpoint,
    /// and invokes `PRAGMA shrink_memory` on the writer connection without blocking readers.
    pub async fn trim_idle_memory_async(&self) {
        self.actor.trim_idle_memory_async().await;
    }

    /// Inserts or updates the full download record.
    ///
    /// Headers and cookies are DPAPI-encrypted into `headers_blob` / `cookies_blob` (never stored
    /// in plaintext in `headers_json` / `cookies_json`). When `rec.ephemeral_session == true`,
    /// headers, cookies, and `source_page_url` are omitted from SQLite altogether (RAM-only).
    /// Any URL userinfo (`user:pass@`) is always stripped before persistence.
    pub fn upsert_download(&self, rec: &PersistedDownload) -> Result<(), CoreError> {
        let rec = rec.clone();
        self.actor
            .write_sync(move |conn| upsert_download_on_conn(conn, &rec))
    }

    pub async fn upsert_download_async(&self, rec: PersistedDownload) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| upsert_download_on_conn(conn, &rec))
            .await
    }

    /// Atomically inserts or updates a batch of downloads inside a single SQLite transaction.
    pub fn upsert_downloads_batch(&self, recs: &[PersistedDownload]) -> Result<(), CoreError> {
        let recs = recs.to_vec();
        self.actor
            .write_sync(move |conn| upsert_downloads_batch_on_conn(conn, &recs))
    }

    /// Async counterpart of `upsert_downloads_batch` executing inside one SQLite transaction.
    pub async fn upsert_downloads_batch_async(
        &self,
        recs: Vec<PersistedDownload>,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| upsert_downloads_batch_on_conn(conn, &recs))
            .await
    }

    /// Updates state and optional error/completed timestamp in a single statement.
    pub fn update_download_state(
        &self,
        id: Uuid,
        state: DownloadState,
        error: Option<&DownloadErrorInfo>,
        completed_at_ms: Option<i64>,
    ) -> Result<(), CoreError> {
        let error = error.cloned();
        self.actor.write_sync(move |conn| {
            update_download_state_on_conn(conn, id, state, error.as_ref(), completed_at_ms)
        })
    }

    pub async fn update_download_state_async(
        &self,
        id: Uuid,
        state: DownloadState,
        error: Option<DownloadErrorInfo>,
        completed_at_ms: Option<i64>,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                update_download_state_on_conn(conn, id, state, error.as_ref(), completed_at_ms)
            })
            .await
    }

    /// Targeted terminal update on download completion — avoids re-encrypting DPAPI blobs
    /// via a full 33-column upsert when only state, size, and completion timestamp change.
    pub async fn mark_download_completed_async(
        &self,
        id: Uuid,
        total_bytes: Option<u64>,
        downloaded_bytes: u64,
        completed_at_ms: i64,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "UPDATE downloads
                     SET state = 'completed',
                         total_bytes = COALESCE(?2, total_bytes),
                         downloaded_bytes = ?3,
                         error_json = NULL,
                         completed_at_ms = ?4
                     WHERE id = ?1",
                )?;
                stmt.execute(params![
                    id.to_string(),
                    total_bytes.map(|v| v as i64),
                    downloaded_bytes as i64,
                    completed_at_ms,
                ])?;
                Ok(())
            })
            .await
    }

    /// Updates `speed_limit_bps` for a persisted download.
    pub fn update_speed_limit(&self, id: Uuid, limit_bps: Option<u64>) -> Result<(), CoreError> {
        self.actor.write_sync(move |conn| {
            conn.execute(
                "UPDATE downloads SET speed_limit_bps = ?2 WHERE id = ?1",
                params![id.to_string(), limit_bps.map(|v| v as i64)],
            )?;
            Ok(())
        })
    }

    pub async fn update_speed_limit_async(
        &self,
        id: Uuid,
        limit_bps: Option<u64>,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                conn.execute(
                    "UPDATE downloads SET speed_limit_bps = ?2 WHERE id = ?1",
                    params![id.to_string(), limit_bps.map(|v| v as i64)],
                )?;
                Ok(())
            })
            .await
    }

    /// Updates `max_connections` for a persisted download.
    pub fn update_max_connections(&self, id: Uuid, max_connections: u32) -> Result<(), CoreError> {
        let clamped = max_connections.clamp(1, 32);
        self.actor.write_sync(move |conn| {
            let changed = conn.execute(
                "UPDATE downloads SET max_connections = ?2 WHERE id = ?1",
                params![id.to_string(), i64::from(clamped)],
            )?;
            if changed == 0 {
                return Err(CoreError::NotFound(id));
            }
            Ok(())
        })
    }

    pub async fn update_max_connections_async(
        &self,
        id: Uuid,
        max_connections: u32,
    ) -> Result<(), CoreError> {
        let clamped = max_connections.clamp(1, 32);
        self.actor
            .write_async(move |conn| {
                let changed = conn.execute(
                    "UPDATE downloads SET max_connections = ?2 WHERE id = ?1",
                    params![id.to_string(), i64::from(clamped)],
                )?;
                if changed == 0 {
                    return Err(CoreError::NotFound(id));
                }
                Ok(())
            })
            .await
    }

    /// Checkpoints `downloaded_bytes` for non-segmented transfers (e.g., FTP/FTPS).
    pub fn update_downloaded_bytes(
        &self,
        id: Uuid,
        downloaded_bytes: u64,
    ) -> Result<(), CoreError> {
        self.actor.write_sync(move |conn| {
            conn.execute(
                "UPDATE downloads SET downloaded_bytes = ?2 WHERE id = ?1",
                params![id.to_string(), downloaded_bytes as i64],
            )?;
            Ok(())
        })
    }

    /// Reassigns a download to a different named queue.
    pub async fn update_download_queue_async(
        &self,
        id: Uuid,
        queue_id: String,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                let changed = conn.execute(
                    "UPDATE downloads SET queue_id = ?2 WHERE id = ?1",
                    params![id.to_string(), queue_id],
                )?;
                if changed == 0 {
                    return Err(CoreError::NotFound(id));
                }
                Ok(())
            })
            .await
    }

    /// Updates a download's URL (with userinfo redacted) and `link_refresh_armed` flag.
    pub async fn update_download_url_async(
        &self,
        id: Uuid,
        new_url: Option<String>,
        link_refresh_armed: bool,
    ) -> Result<(), CoreError> {
        let safe_url = new_url.map(|u| redact_url_userinfo(&u));
        self.actor
            .write_async(move |conn| {
                let changed = if let Some(url) = safe_url {
                    conn.execute(
                        "UPDATE downloads SET url = CASE WHEN ephemeral_session != 0 THEN 'ephemeral://redacted' ELSE ?2 END, link_refresh_armed = ?3, error_json = NULL WHERE id = ?1",
                        params![id.to_string(), url, i32::from(link_refresh_armed)],
                    )?
                } else {
                    conn.execute(
                        "UPDATE downloads SET link_refresh_armed = ?2 WHERE id = ?1",
                        params![id.to_string(), i32::from(link_refresh_armed)],
                    )?
                };
                if changed == 0 {
                    return Err(CoreError::NotFound(id));
                }
                Ok(())
            })
            .await
    }

    pub async fn update_downloaded_bytes_async(
        &self,
        id: Uuid,
        downloaded_bytes: u64,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                conn.execute(
                    "UPDATE downloads SET downloaded_bytes = ?2 WHERE id = ?1",
                    params![id.to_string(), downloaded_bytes as i64],
                )?;
                Ok(())
            })
            .await
    }

    /// Atomically checkpoints `downloaded_bytes` and exact segment spans inside one SQLite transaction.
    pub fn checkpoint_segments(
        &self,
        id: Uuid,
        downloaded_bytes: u64,
        spans: &[SegmentSpan],
    ) -> Result<(), CoreError> {
        let spans = spans.to_vec();
        self.actor
            .write_sync(move |conn| checkpoint_segments_on_conn(conn, id, downloaded_bytes, &spans))
    }

    pub async fn checkpoint_segments_async(
        &self,
        id: Uuid,
        downloaded_bytes: u64,
        spans: Vec<SegmentSpan>,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                checkpoint_segments_on_conn(conn, id, downloaded_bytes, &spans)
            })
            .await
    }

    /// Moves any downloads left in active states from an unclean crash to `paused`,
    /// preserving all persisted segment offsets for exact byte-level resume, and resets
    /// any interrupted `grabber_projects` back to `cancelled` so the UI unlocks cleanly.
    pub fn recover_interrupted_on_startup(&self) -> Result<usize, CoreError> {
        self.actor.write_sync(|conn| {
            let tx = conn.transaction()?;
            let changed = tx.execute(
                "UPDATE downloads SET state = 'paused' WHERE state IN ('probing', 'downloading', 'merging', 'scanning')",
                [],
            )?;
            let projects = list_grabber_projects_on_conn(&tx)?;
            let mut recovered_grabbers = 0usize;
            for mut proj in projects {
                if matches!(
                    proj.state,
                    GrabberRunState::Crawling
                        | GrabberRunState::Downloading
                        | GrabberRunState::Rewriting
                ) {
                    proj.state = GrabberRunState::Cancelled;
                    if proj.last_error.is_none() {
                        proj.last_error = Some("Interrupted by unexpected shutdown".to_string());
                    }
                    upsert_grabber_project_on_conn(&tx, &proj)?;
                    recovered_grabbers += 1;
                }
            }
            tx.commit()?;
            Ok(changed + recovered_grabbers)
        })
    }

    /// Counts downloads currently in `queued` state across all queues.
    pub fn count_queued_downloads(&self) -> Result<u32, CoreError> {
        self.actor.read_sync(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM downloads WHERE state = 'queued'",
                [],
                |r| r.get(0),
            )?;
            Ok(count.max(0) as u32)
        })
    }

    /// Loads a single persisted download record by ID.
    pub fn load_download(&self, id: Uuid) -> Result<Option<PersistedDownload>, CoreError> {
        self.actor
            .read_sync(move |conn| load_download_on_conn(conn, id))
    }

    pub async fn load_download_async(
        &self,
        id: Uuid,
    ) -> Result<Option<PersistedDownload>, CoreError> {
        self.actor
            .read_async(move |conn| load_download_on_conn(conn, id))
            .await
    }

    /// Finds the most recent existing download matching `url` (for `download.probe` duplicate detection).
    pub async fn find_duplicate_by_url_async(&self, url: String) -> Result<Option<Uuid>, CoreError> {
        let safe_url = redact_url_userinfo(&url);
        self.actor
            .read_async(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT id FROM downloads WHERE url = ?1 ORDER BY created_at_ms DESC LIMIT 1",
                )?;
                let id_str: Option<String> = stmt
                    .query_row(params![safe_url], |r| r.get(0))
                    .optional()?;
                Ok(id_str.and_then(|s| Uuid::parse_str(&s).ok()))
            })
            .await
    }

    /// Loads lightweight `DownloadSummary` records ordered by creation time descending
    /// without decrypting DPAPI headers/cookies/proxy blobs.
    pub fn load_all_download_summaries(&self) -> Result<Vec<DownloadSummary>, CoreError> {
        self.actor.read_sync(load_all_download_summaries_on_conn)
    }

    /// Async counterpart of `load_all_download_summaries` (zero DPAPI IPC).
    pub async fn load_all_download_summaries_async(
        &self,
    ) -> Result<Vec<DownloadSummary>, CoreError> {
        self.actor
            .read_async(load_all_download_summaries_on_conn)
            .await
    }

    /// Loads IDs of downloads eligible for `resume_all_async` without decrypting blobs.
    pub async fn load_resumable_download_ids_async(&self) -> Result<Vec<Uuid>, CoreError> {
        self.actor
            .read_async(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT id FROM downloads
                     WHERE state IN ('paused', 'error', 'queued')
                     ORDER BY created_at_ms DESC, id DESC",
                )?;
                let ids = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .filter_map(|r| r.ok().and_then(|s| Uuid::parse_str(&s).ok()))
                    .collect();
                Ok(ids)
            })
            .await
    }

    /// Loads all persisted download records ordered by creation time descending.
    pub fn load_all_downloads(&self) -> Result<Vec<PersistedDownload>, CoreError> {
        self.actor.read_sync(load_all_downloads_on_conn)
    }

    pub async fn load_all_downloads_async(&self) -> Result<Vec<PersistedDownload>, CoreError> {
        self.actor.read_async(load_all_downloads_on_conn).await
    }

    /// Counts downloads in `queued` state belonging to `queue_id` (index-only scan, zero DPAPI).
    pub async fn count_queued_in_queue_async(&self, queue_id: &str) -> Result<usize, CoreError> {
        let qid = queue_id.to_string();
        self.actor
            .read_async(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT COUNT(*) FROM downloads WHERE queue_id = ?1 AND state = 'queued'",
                )?;
                let count: i64 = stmt.query_row(params![qid], |r| r.get(0))?;
                Ok(count.max(0) as usize)
            })
            .await
    }

    /// Loads up to `limit` downloads in `queued` state belonging to `queue_id` (oldest first).
    pub async fn load_queued_in_queue_limited_async(
        &self,
        queue_id: &str,
        limit: usize,
    ) -> Result<Vec<PersistedDownload>, CoreError> {
        let qid = queue_id.to_string();
        let lim = limit.max(1) as i64;
        self.actor
            .read_async(move |conn| {
                let mut stmt = conn.prepare_cached(SQL_SELECT_QUEUED_IN_QUEUE_LIMITED)?;
                let rows = stmt
                    .query_map(params![qid, lim], row_to_persisted_download)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
    }

    /// Loads all downloads in `queued` state belonging to `queue_id` (oldest first).
    pub fn load_queued_in_queue(&self, queue_id: &str) -> Result<Vec<PersistedDownload>, CoreError> {
        let qid = queue_id.to_string();
        self.actor
            .read_sync(move |conn| load_queued_in_queue_on_conn(conn, &qid))
    }

    pub async fn load_queued_in_queue_async(
        &self,
        queue_id: &str,
    ) -> Result<Vec<PersistedDownload>, CoreError> {
        let qid = queue_id.to_string();
        self.actor
            .read_async(move |conn| load_queued_in_queue_on_conn(conn, &qid))
            .await
    }

    /// Finds the most recent non-completed persisted download (and its segments) sharing `part_path`,
    /// excluding `exclude_id`, to support `ConflictPolicy::ResumeExisting`.
    pub fn find_resumable_by_part_path(
        &self,
        part_path: &str,
        exclude_id: Uuid,
    ) -> Result<Option<(PersistedDownload, Vec<SegmentSpan>)>, CoreError> {
        let pp = part_path.to_string();
        self.actor
            .read_sync(move |conn| find_resumable_by_part_path_on_conn(conn, &pp, exclude_id))
    }

    pub async fn find_resumable_by_part_path_async(
        &self,
        part_path: String,
        exclude_id: Uuid,
    ) -> Result<Option<(PersistedDownload, Vec<SegmentSpan>)>, CoreError> {
        self.actor
            .read_async(move |conn| find_resumable_by_part_path_on_conn(conn, &part_path, exclude_id))
            .await
    }

    /// Loads persisted byte-range segments for a download ordered by `seg_index`.
    pub fn load_segments(&self, id: Uuid) -> Result<Vec<SegmentSpan>, CoreError> {
        self.actor
            .read_sync(move |conn| load_segments_on_conn(conn, id))
    }

    pub async fn load_segments_async(&self, id: Uuid) -> Result<Vec<SegmentSpan>, CoreError> {
        self.actor
            .read_async(move |conn| load_segments_on_conn(conn, id))
            .await
    }

    /// Deletes a download and cascades to its segments.
    pub fn delete_download(&self, id: Uuid) -> Result<(), CoreError> {
        self.actor.write_sync(move |conn| {
            conn.execute("DELETE FROM downloads WHERE id = ?1", params![id.to_string()])?;
            Ok(())
        })
    }

    pub async fn delete_download_async(&self, id: Uuid) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                conn.execute("DELETE FROM downloads WHERE id = ?1", params![id.to_string()])?;
                Ok(())
            })
            .await
    }

    // --- Category Rules CRUD ---

    pub fn list_categories(&self) -> Result<Vec<CategoryRule>, CoreError> {
        self.actor.read_sync(list_categories_on_conn)
    }

    pub async fn list_categories_async(&self) -> Result<Vec<CategoryRule>, CoreError> {
        self.actor.read_async(list_categories_on_conn).await
    }

    pub fn upsert_category(&self, rule: &CategoryRule) -> Result<(), CoreError> {
        let rule = rule.clone();
        self.actor
            .write_sync(move |conn| upsert_category_on_conn(conn, &rule))
    }

    pub async fn upsert_category_async(&self, rule: CategoryRule) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| upsert_category_on_conn(conn, &rule))
            .await
    }

    pub fn delete_category(&self, id: &str) -> Result<(), CoreError> {
        let id = id.to_string();
        self.actor.write_sync(move |conn| {
            conn.execute("DELETE FROM categories WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    pub async fn delete_category_async(&self, id: String) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                conn.execute("DELETE FROM categories WHERE id = ?1", params![id])?;
                Ok(())
            })
            .await
    }

    // --- Queues & Scheduler CRUD ---

    pub fn list_queues(&self) -> Result<Vec<QueueConfig>, CoreError> {
        self.actor.read_sync(list_queues_on_conn)
    }

    pub async fn list_queues_async(&self) -> Result<Vec<QueueConfig>, CoreError> {
        self.actor.read_async(list_queues_on_conn).await
    }

    pub fn get_queue(&self, id: &str) -> Result<Option<QueueConfig>, CoreError> {
        let id = id.to_string();
        self.actor
            .read_sync(move |conn| get_queue_on_conn(conn, &id))
    }

    pub async fn get_queue_async(&self, id: &str) -> Result<Option<QueueConfig>, CoreError> {
        let id = id.to_string();
        self.actor
            .read_async(move |conn| get_queue_on_conn(conn, &id))
            .await
    }

    pub fn upsert_queue(&self, cfg: &QueueConfig) -> Result<(), CoreError> {
        let cfg = cfg.clone();
        self.actor
            .write_sync(move |conn| upsert_queue_on_conn(conn, &cfg))
    }

    pub async fn upsert_queue_async(&self, cfg: QueueConfig) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| upsert_queue_on_conn(conn, &cfg))
            .await
    }

    pub fn delete_queue(&self, id: &str) -> Result<(), CoreError> {
        let id = id.to_string();
        self.actor.write_sync(move |conn| {
            conn.execute("DELETE FROM queues WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    pub async fn delete_queue_async(&self, id: String) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                conn.execute("DELETE FROM queues WHERE id = ?1", params![id])?;
                Ok(())
            })
            .await
    }

    // --- App Settings CRUD ---

    pub fn load_settings(&self) -> Result<Option<AppSettings>, CoreError> {
        self.actor.read_sync(load_settings_on_conn)
    }

    pub async fn load_settings_async(&self) -> Result<Option<AppSettings>, CoreError> {
        self.actor.read_async(load_settings_on_conn).await
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<(), CoreError> {
        let settings = settings.clone();
        self.actor
            .write_sync(move |conn| save_settings_on_conn(conn, &settings))
    }

    pub async fn save_settings_async(&self, settings: AppSettings) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| save_settings_on_conn(conn, &settings))
            .await
    }

    // --- Site Grabber Projects & Asset Cache CRUD ---

    pub fn list_grabber_projects(&self) -> Result<Vec<GrabberProject>, CoreError> {
        self.actor.read_sync(list_grabber_projects_on_conn)
    }

    pub async fn list_grabber_projects_async(&self) -> Result<Vec<GrabberProject>, CoreError> {
        self.actor.read_async(list_grabber_projects_on_conn).await
    }

    pub async fn get_grabber_project_async(
        &self,
        id: String,
    ) -> Result<Option<GrabberProject>, CoreError> {
        self.actor
            .read_async(move |conn| get_grabber_project_on_conn(conn, &id))
            .await
    }

    pub async fn upsert_grabber_project_async(
        &self,
        project: GrabberProject,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| upsert_grabber_project_on_conn(conn, &project))
            .await
    }

    pub async fn delete_grabber_project_async(&self, id: String) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                conn.execute("DELETE FROM grabber_projects WHERE id = ?1", params![id])?;
                Ok(())
            })
            .await
    }

    pub async fn list_grabber_assets_async(
        &self,
        project_id: String,
    ) -> Result<Vec<GrabberAsset>, CoreError> {
        self.actor
            .read_async(move |conn| list_grabber_assets_on_conn(conn, &project_id))
            .await
    }

    pub async fn upsert_grabber_assets_async(
        &self,
        project_id: String,
        assets: Vec<GrabberAsset>,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| upsert_grabber_assets_on_conn(conn, &project_id, &assets))
            .await
    }

    // --- Periodic Sync Tracked URLs CRUD ---

    pub fn list_sync_items(&self) -> Result<Vec<SyncTrackedUrl>, CoreError> {
        self.actor.read_sync(list_sync_items_on_conn)
    }

    pub async fn list_sync_items_async(&self) -> Result<Vec<SyncTrackedUrl>, CoreError> {
        self.actor.read_async(list_sync_items_on_conn).await
    }

    pub async fn get_sync_item_async(
        &self,
        id: String,
    ) -> Result<Option<SyncTrackedUrl>, CoreError> {
        self.actor
            .read_async(move |conn| get_sync_item_on_conn(conn, &id))
            .await
    }

    pub async fn upsert_sync_item_async(&self, item: SyncTrackedUrl) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| upsert_sync_item_on_conn(conn, &item))
            .await
    }

    pub async fn delete_sync_item_async(&self, id: String) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                conn.execute("DELETE FROM sync_items WHERE id = ?1", params![id])?;
                Ok(())
            })
            .await
    }
}

fn list_grabber_projects_on_conn(conn: &Connection) -> Result<Vec<GrabberProject>, CoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT config_json FROM grabber_projects ORDER BY updated_at_ms DESC, id ASC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let s: String = r.get(0)?;
            serde_json::from_str::<GrabberProject>(&s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn get_grabber_project_on_conn(
    conn: &Connection,
    id: &str,
) -> Result<Option<GrabberProject>, CoreError> {
    let row = conn
        .query_row(
            "SELECT config_json FROM grabber_projects WHERE id = ?1",
            params![id],
            |r| {
                let s: String = r.get(0)?;
                serde_json::from_str::<GrabberProject>(&s).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn upsert_grabber_project_on_conn(
    conn: &Connection,
    project: &GrabberProject,
) -> Result<(), CoreError> {
    let json = serde_json::to_string(project).map_err(|e| CoreError::Internal(e.to_string()))?;
    let updated_at = chrono::Utc::now().timestamp_millis();
    conn.execute(
        "INSERT INTO grabber_projects (id, config_json, updated_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET config_json = excluded.config_json, updated_at_ms = excluded.updated_at_ms",
        params![project.id, json, updated_at],
    )?;
    Ok(())
}

fn list_grabber_assets_on_conn(
    conn: &Connection,
    project_id: &str,
) -> Result<Vec<GrabberAsset>, CoreError> {
    let mut stmt = conn.prepare(
        "SELECT asset_json FROM grabber_assets WHERE project_id = ?1 ORDER BY url ASC",
    )?;
    let rows = stmt
        .query_map(params![project_id], |r| {
            let s: String = r.get(0)?;
            serde_json::from_str::<GrabberAsset>(&s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn upsert_grabber_assets_on_conn(
    conn: &mut Connection,
    project_id: &str,
    assets: &[GrabberAsset],
) -> Result<(), CoreError> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO grabber_assets (project_id, url, asset_json) VALUES (?1, ?2, ?3)
             ON CONFLICT(project_id, url) DO UPDATE SET asset_json = excluded.asset_json",
        )?;
        for asset in assets {
            let json =
                serde_json::to_string(asset).map_err(|e| CoreError::Internal(e.to_string()))?;
            stmt.execute(params![project_id, asset.url, json])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn list_sync_items_on_conn(conn: &Connection) -> Result<Vec<SyncTrackedUrl>, CoreError> {
    let mut stmt = conn
        .prepare_cached("SELECT item_json FROM sync_items ORDER BY updated_at_ms DESC, id ASC")?;
    let rows = stmt
        .query_map([], |r| {
            let s: String = r.get(0)?;
            serde_json::from_str::<SyncTrackedUrl>(&s).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn get_sync_item_on_conn(
    conn: &Connection,
    id: &str,
) -> Result<Option<SyncTrackedUrl>, CoreError> {
    let row = conn
        .query_row(
            "SELECT item_json FROM sync_items WHERE id = ?1",
            params![id],
            |r| {
                let s: String = r.get(0)?;
                serde_json::from_str::<SyncTrackedUrl>(&s).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn upsert_sync_item_on_conn(
    conn: &Connection,
    item: &SyncTrackedUrl,
) -> Result<(), CoreError> {
    let json = serde_json::to_string(item).map_err(|e| CoreError::Internal(e.to_string()))?;
    let updated_at = chrono::Utc::now().timestamp_millis();
    conn.execute(
        "INSERT INTO sync_items (id, item_json, updated_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET item_json = excluded.item_json, updated_at_ms = excluded.updated_at_ms",
        params![item.id, json, updated_at],
    )?;
    Ok(())
}

fn upsert_download_on_conn(conn: &Connection, rec: &PersistedDownload) -> Result<(), CoreError> {
    let s = &rec.summary;
    // For Incognito (`ephemeral_session == true`), never persist real URLs, source pages,
    // headers, cookies, or media_selection metadata into SQLite.
    let safe_url = if rec.ephemeral_session {
        "ephemeral://redacted".to_string()
    } else {
        redact_url_userinfo(&s.url)
    };
    let safe_source_page_url = if rec.ephemeral_session {
        None
    } else {
        s.source_page_url.as_deref().map(redact_url_userinfo)
    };
    let safe_media_selection_json = if rec.ephemeral_session {
        None
    } else {
        rec.media_selection
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| CoreError::Internal(e.to_string()))?
    };
    let state_str = download_state_to_str(s.state);
    let cat_str = category_kind_to_str(s.category);
    let kind_str = source_kind_to_str(s.source_kind);
    let checksum_json = s
        .expected_checksum
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    let error_json = s
        .error
        .as_ref()
        .map(|err| {
            if rec.ephemeral_session {
                serde_json::to_string(&redact_error_for_ephemeral(err))
            } else {
                serde_json::to_string(err)
            }
        })
        .transpose()
        .map_err(|e| CoreError::Internal(e.to_string()))?;

    // Never persist plaintext headers or cookies in SQLite.
    let headers_json = "{}";
    let cookies_json = "[]";
    let (headers_blob, cookies_blob) = if rec.ephemeral_session {
        (None, None)
    } else {
        let hb = if rec.headers.is_empty() {
            None
        } else {
            let mut raw = serde_json::to_vec(&rec.headers)
                .map_err(|e| CoreError::Internal(e.to_string()))?;
            let enc = dpapi_protect(&raw);
            zeroize::Zeroize::zeroize(&mut raw);
            Some(enc?)
        };
        let cb = if rec.cookies.is_empty() {
            None
        } else {
            let mut raw = serde_json::to_vec(&rec.cookies)
                .map_err(|e| CoreError::Internal(e.to_string()))?;
            let enc = dpapi_protect(&raw);
            zeroize::Zeroize::zeroize(&mut raw);
            Some(enc?)
        };
        (hb, cb)
    };
    let proxy_blob = if rec.ephemeral_session {
        None
    } else {
        match &rec.proxy {
            Some(p) => {
                let mut raw =
                    serde_json::to_vec(p).map_err(|e| CoreError::Internal(e.to_string()))?;
                let enc = dpapi_protect(&raw);
                zeroize::Zeroize::zeroize(&mut raw);
                Some(enc?)
            }
            None => None,
        }
    };
    let ftp_mode_str = ftp_mode_to_str(rec.ftp_mode);
    let conflict_policy_str = conflict_policy_to_str(rec.conflict_policy);

    let mut stmt = conn.prepare_cached(
        "
        INSERT INTO downloads (
            id, url, source_page_url, filename, save_dir, part_path,
            category, queue_id, state, total_bytes, downloaded_bytes,
            resumable, max_connections, speed_limit_bps, source_kind,
            etag, last_modified, expected_checksum_json, error_json,
            headers_json, cookies_json, link_refresh_armed,
            created_at_ms, completed_at_ms, proxy_blob, ftp_mode,
            conflict_policy, explicit_save_dir,
            headers_blob, cookies_blob, ephemeral_session, explicit_category, media_selection_json
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6,
            ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14, ?15,
            ?16, ?17, ?18, ?19,
            ?20, ?21, ?22,
            ?23, ?24, ?25, ?26,
            ?27, ?28,
            ?29, ?30, ?31, ?32, ?33
        )
        ON CONFLICT(id) DO UPDATE SET
            url = excluded.url,
            source_page_url = excluded.source_page_url,
            filename = excluded.filename,
            save_dir = excluded.save_dir,
            part_path = excluded.part_path,
            category = excluded.category,
            queue_id = excluded.queue_id,
            state = excluded.state,
            total_bytes = excluded.total_bytes,
            downloaded_bytes = excluded.downloaded_bytes,
            resumable = excluded.resumable,
            max_connections = excluded.max_connections,
            speed_limit_bps = excluded.speed_limit_bps,
            source_kind = excluded.source_kind,
            etag = excluded.etag,
            last_modified = excluded.last_modified,
            expected_checksum_json = excluded.expected_checksum_json,
            error_json = excluded.error_json,
            headers_json = excluded.headers_json,
            cookies_json = excluded.cookies_json,
            link_refresh_armed = excluded.link_refresh_armed,
            completed_at_ms = excluded.completed_at_ms,
            proxy_blob = excluded.proxy_blob,
            ftp_mode = excluded.ftp_mode,
            conflict_policy = excluded.conflict_policy,
            explicit_save_dir = excluded.explicit_save_dir,
            headers_blob = excluded.headers_blob,
            cookies_blob = excluded.cookies_blob,
            ephemeral_session = excluded.ephemeral_session,
            explicit_category = excluded.explicit_category,
            media_selection_json = excluded.media_selection_json
        ",
    )?;
    stmt.execute(params![
        s.id.to_string(),
        safe_url,
        safe_source_page_url,
        s.filename,
        s.save_dir,
        rec.part_path,
        cat_str,
        s.queue_id,
        state_str,
        s.total_bytes.map(|v| v as i64),
        s.downloaded_bytes as i64,
        i32::from(s.resumable),
        i64::from(s.max_connections),
        s.speed_limit_bps.map(|v| v as i64),
        kind_str,
        s.etag,
        s.last_modified,
        checksum_json,
        error_json,
        headers_json,
        cookies_json,
        i32::from(s.link_refresh_armed),
        s.created_at_ms,
        s.completed_at_ms,
        proxy_blob,
        ftp_mode_str,
        conflict_policy_str,
        i32::from(rec.explicit_save_dir),
        headers_blob,
        cookies_blob,
        i32::from(rec.ephemeral_session),
        i32::from(rec.explicit_category),
        safe_media_selection_json,
    ])?;
    Ok(())
}

fn upsert_downloads_batch_on_conn(
    conn: &mut Connection,
    recs: &[PersistedDownload],
) -> Result<(), CoreError> {
    if recs.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction()?;
    for rec in recs {
        upsert_download_on_conn(&tx, rec)?;
    }
    tx.commit()?;
    Ok(())
}

/// Scrubs any embedded `http://`/`https://`/`ftp://`/`ftps://` URLs (including query tokens)
/// from error diagnostics before persisting an Incognito (`ephemeral_session`) row to SQLite.
fn scrub_urls_for_ephemeral(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(pos) = rest.find("://") {
        // Walk backwards over ASCII scheme chars before `://`.
        let before = &rest[..pos];
        let scheme_start = before
            .rfind(|c: char| !c.is_ascii_alphanumeric() && c != '+' && c != '-' && c != '.')
            .map(|idx| idx + 1)
            .unwrap_or(0);
        let scheme = &before[scheme_start..];
        let after = &rest[pos + 3..];
        let token_end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | ']' | '}' | '"' | '\'' | '<' | '>' | ',')
            })
            .unwrap_or(after.len());

        if matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ftp" | "ftps"
        ) {
            out.push_str(&before[..scheme_start]);
            out.push_str("ephemeral://redacted");
        } else {
            out.push_str(&rest[..pos + 3 + token_end]);
        }
        rest = &after[token_end..];
    }
    out.push_str(rest);
    out
}

fn redact_error_for_ephemeral(err: &DownloadErrorInfo) -> DownloadErrorInfo {
    let mut scrubbed = err.clone();
    scrubbed.message = scrub_urls_for_ephemeral(&err.message);
    scrubbed
}

fn update_download_state_on_conn(
    conn: &Connection,
    id: Uuid,
    state: DownloadState,
    error: Option<&DownloadErrorInfo>,
    completed_at_ms: Option<i64>,
) -> Result<(), CoreError> {
    let id_str = id.to_string();
    let is_ephemeral: bool = conn
        .query_row(
            "SELECT ephemeral_session FROM downloads WHERE id = ?1",
            params![&id_str],
            |row| row.get::<_, i32>(0),
        )
        .optional()?
        .unwrap_or(0)
        != 0;
    let state_str = download_state_to_str(state);
    let error_json = error
        .map(|err| {
            if is_ephemeral {
                serde_json::to_string(&redact_error_for_ephemeral(err))
            } else {
                serde_json::to_string(err)
            }
        })
        .transpose()
        .map_err(|e| CoreError::Internal(e.to_string()))?;

    let mut stmt = conn.prepare_cached(
        "UPDATE downloads SET state = ?2, error_json = ?3, completed_at_ms = COALESCE(?4, completed_at_ms) WHERE id = ?1",
    )?;
    stmt.execute(params![id_str, state_str, error_json, completed_at_ms])?;
    Ok(())
}

fn checkpoint_segments_on_conn(
    conn: &mut Connection,
    id: Uuid,
    downloaded_bytes: u64,
    spans: &[SegmentSpan],
) -> Result<(), CoreError> {
    let tx = conn.transaction()?;
    let id_str = id.to_string();

    {
        let mut upd = tx.prepare_cached(
            "UPDATE downloads SET downloaded_bytes = ?2 WHERE id = ?1",
        )?;
        upd.execute(params![id_str, downloaded_bytes as i64])?;
    }

    if spans.is_empty() {
        let mut del = tx.prepare_cached("DELETE FROM segments WHERE download_id = ?1")?;
        del.execute(params![id_str])?;
    } else {
        let existing_count: i64 = {
            let mut cnt = tx.prepare_cached(
                "SELECT COUNT(*) FROM segments WHERE download_id = ?1",
            )?;
            cnt.query_row(params![id_str], |r| r.get(0))?
        };
        if existing_count as usize > spans.len() {
            let mut del = tx.prepare_cached("DELETE FROM segments WHERE download_id = ?1")?;
            del.execute(params![id_str])?;
        }
        let mut stmt = tx.prepare_cached(
            "INSERT INTO segments (download_id, seg_index, start_byte, current_byte, end_byte)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(download_id, seg_index) DO UPDATE SET
                 start_byte = excluded.start_byte,
                 current_byte = excluded.current_byte,
                 end_byte = excluded.end_byte
             WHERE start_byte != excluded.start_byte
                OR current_byte != excluded.current_byte
                OR end_byte != excluded.end_byte",
        )?;
        for span in spans {
            let current_byte = span.start_byte.saturating_add(span.downloaded_bytes);
            stmt.execute(params![
                id_str,
                i64::from(span.index),
                span.start_byte as i64,
                current_byte as i64,
                span.end_byte as i64,
            ])?;
        }
    }

    tx.commit()?;
    Ok(())
}

fn load_download_on_conn(
    conn: &Connection,
    id: Uuid,
) -> Result<Option<PersistedDownload>, CoreError> {
    let mut stmt = conn.prepare_cached(SQL_SELECT_DOWNLOAD_BY_ID)?;
    let row = stmt
        .query_row(params![id.to_string()], row_to_persisted_download)
        .optional()?;
    Ok(row)
}

fn load_all_downloads_on_conn(conn: &Connection) -> Result<Vec<PersistedDownload>, CoreError> {
    let mut stmt = conn.prepare_cached(SQL_SELECT_ALL_DOWNLOADS)?;
    let rows = stmt
        .query_map([], row_to_persisted_download)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn load_all_download_summaries_on_conn(
    conn: &Connection,
) -> Result<Vec<DownloadSummary>, CoreError> {
    let mut stmt = conn.prepare_cached(SQL_SELECT_ALL_DOWNLOAD_SUMMARIES)?;
    let rows = stmt
        .query_map([], row_to_download_summary)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn load_queued_in_queue_on_conn(
    conn: &Connection,
    queue_id: &str,
) -> Result<Vec<PersistedDownload>, CoreError> {
    let mut stmt = conn.prepare_cached(SQL_SELECT_QUEUED_IN_QUEUE)?;
    let rows = stmt
        .query_map(params![queue_id], row_to_persisted_download)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn find_resumable_by_part_path_on_conn(
    conn: &Connection,
    part_path: &str,
    exclude_id: Uuid,
) -> Result<Option<(PersistedDownload, Vec<SegmentSpan>)>, CoreError> {
    let mut stmt = conn.prepare_cached(SQL_FIND_RESUMABLE_BY_PART_PATH)?;
    let prior = stmt
        .query_row(
            params![part_path, exclude_id.to_string()],
            row_to_persisted_download,
        )
        .optional()?;
    let Some(rec) = prior else {
        return Ok(None);
    };
    let spans = load_segments_on_conn(conn, rec.summary.id)?;
    Ok(Some((rec, spans)))
}

fn load_segments_on_conn(conn: &Connection, id: Uuid) -> Result<Vec<SegmentSpan>, CoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT seg_index, start_byte, current_byte, end_byte FROM segments WHERE download_id = ?1 ORDER BY seg_index ASC",
    )?;
    let rows = stmt
        .query_map(params![id.to_string()], |row| {
            let index: i64 = row.get(0)?;
            let start_byte: i64 = row.get(1)?;
            let current_byte: i64 = row.get(2)?;
            let end_byte: i64 = row.get(3)?;
            let start = start_byte.max(0) as u64;
            let current = current_byte.max(start_byte) as u64;
            let end = end_byte.max(current_byte) as u64;
            Ok(SegmentSpan {
                index: index.max(0) as u32,
                start_byte: start,
                end_byte: end,
                downloaded_bytes: current.saturating_sub(start),
                active: false,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn list_categories_on_conn(conn: &Connection) -> Result<Vec<CategoryRule>, CoreError> {
    let mut stmt = conn.prepare("SELECT rule_json FROM categories ORDER BY priority DESC, id ASC")?;
    let rows = stmt
        .query_map([], |row| {
            let raw: String = row.get(0)?;
            serde_json::from_str::<CategoryRule>(&raw).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn upsert_category_on_conn(conn: &Connection, rule: &CategoryRule) -> Result<(), CoreError> {
    let json = serde_json::to_string(rule).map_err(|e| CoreError::Internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO categories (id, rule_json, priority) VALUES (?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET rule_json = excluded.rule_json, priority = excluded.priority",
        params![rule.id, json, rule.priority],
    )?;
    Ok(())
}

fn list_queues_on_conn(conn: &Connection) -> Result<Vec<QueueConfig>, CoreError> {
    let mut stmt = conn.prepare_cached("SELECT config_json FROM queues ORDER BY id ASC")?;
    let rows = stmt
        .query_map([], |row| {
            let raw: String = row.get(0)?;
            serde_json::from_str::<QueueConfig>(&raw).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn get_queue_on_conn(conn: &Connection, id: &str) -> Result<Option<QueueConfig>, CoreError> {
    let mut stmt = conn.prepare_cached("SELECT config_json FROM queues WHERE id = ?1")?;
    let row = stmt
        .query_row(params![id], |row| {
            let raw: String = row.get(0)?;
            serde_json::from_str::<QueueConfig>(&raw).map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })
        })
        .optional()?;
    Ok(row)
}

fn upsert_queue_on_conn(conn: &Connection, cfg: &QueueConfig) -> Result<(), CoreError> {
    let json = serde_json::to_string(cfg).map_err(|e| CoreError::Internal(e.to_string()))?;
    conn.execute(
        "INSERT INTO queues (id, config_json) VALUES (?1, ?2)
         ON CONFLICT(id) DO UPDATE SET config_json = excluded.config_json",
        params![cfg.id, json],
    )?;
    Ok(())
}

const SETTINGS_PROXY_CREDS_DPAPI_KEY: &str = "app_settings_default_proxy_dpapi";

fn collect_and_strip_proxy_creds(
    proxy: &mut ProxyConfig,
    out: &mut Vec<(Option<String>, Option<String>)>,
) {
    out.push((proxy.username.take(), proxy.password.take()));
    for fb in &mut proxy.fallback_proxies {
        collect_and_strip_proxy_creds(fb, out);
    }
}

fn restore_proxy_creds<'a, I>(proxy: &mut ProxyConfig, iter: &mut I)
where
    I: Iterator<Item = &'a (Option<String>, Option<String>)>,
{
    if let Some((username, password)) = iter.next() {
        proxy.username = username.clone();
        proxy.password = password.clone();
    }
    for fb in &mut proxy.fallback_proxies {
        restore_proxy_creds(fb, iter);
    }
}

fn load_settings_on_conn(conn: &Connection) -> Result<Option<AppSettings>, CoreError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'app_settings'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match raw {
        Some(json) => {
            let mut parsed = serde_json::from_str::<AppSettings>(&json)
                .map_err(|e| CoreError::Internal(format!("invalid persisted settings: {e}")))?;

            if let Some(ref mut proxy) = parsed.default_proxy {
                let enc_hex: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM settings WHERE key = ?1",
                        params![SETTINGS_PROXY_CREDS_DPAPI_KEY],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(hex_str) = enc_hex
                    && let Ok(blob) = hex::decode(hex_str.trim())
                    && let Ok(mut plain) = dpapi_unprotect(&blob)
                {
                    // Support both the v1.0.1 recursive Vec format (primary + fallbacks) and
                    // legacy v1.0.0 single-tuple format for seamless upgrades.
                    if let Ok(all_creds) =
                        serde_json::from_slice::<Vec<(Option<String>, Option<String>)>>(&plain)
                    {
                        let mut iter = all_creds.iter();
                        restore_proxy_creds(proxy, &mut iter);
                    } else if let Ok((username, password)) =
                        serde_json::from_slice::<(Option<String>, Option<String>)>(&plain)
                    {
                        proxy.username = username;
                        proxy.password = password;
                    }
                    zeroize::Zeroize::zeroize(&mut plain);
                }
            }

            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

fn save_settings_on_conn(conn: &mut Connection, settings: &AppSettings) -> Result<(), CoreError> {
    let mut sanitized = settings.clone();
    let mut creds_list: Vec<(Option<String>, Option<String>)> = Vec::new();
    if let Some(ref mut proxy) = sanitized.default_proxy {
        collect_and_strip_proxy_creds(proxy, &mut creds_list);
    }
    let has_any_cred = creds_list
        .iter()
        .any(|(u, p)| u.is_some() || p.is_some());

    let json =
        serde_json::to_string(&sanitized).map_err(|e| CoreError::Internal(e.to_string()))?;
    let encrypted_hex = if has_any_cred {
        let mut plain =
            serde_json::to_vec(&creds_list).map_err(|e| CoreError::Internal(e.to_string()))?;
        let enc_res = dpapi_protect(&plain);
        zeroize::Zeroize::zeroize(&mut plain);
        Some(hex::encode(enc_res?))
    } else {
        None
    };

    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO settings (key, value_json) VALUES ('app_settings', ?1)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![json],
    )?;

    if let Some(hex_blob) = encrypted_hex {
        tx.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
            params![SETTINGS_PROXY_CREDS_DPAPI_KEY, hex_blob],
        )?;
    } else {
        tx.execute(
            "DELETE FROM settings WHERE key = ?1",
            params![SETTINGS_PROXY_CREDS_DPAPI_KEY],
        )?;
    }
    tx.commit()?;

    Ok(())
}

fn row_to_download_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadSummary> {
    let id_str: String = row.get(0)?;
    let id = Uuid::parse_str(&id_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;

    let category_str: String = row.get(5)?;
    let state_str: String = row.get(7)?;
    let source_kind_str: String = row.get(13)?;
    let checksum_json: Option<String> = row.get(16)?;
    let error_json: Option<String> = row.get(17)?;

    let category = str_to_category_kind(&category_str)?;
    let state = str_to_download_state(&state_str)?;
    let source_kind = str_to_source_kind(&source_kind_str)?;

    let expected_checksum: Option<ChecksumSpec> = checksum_json
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(16, rusqlite::types::Type::Text, Box::new(e))
        })?;
    let error: Option<DownloadErrorInfo> = error_json
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(e))
        })?;

    let total_bytes: Option<i64> = row.get(8)?;
    let downloaded_bytes: i64 = row.get(9)?;
    let resumable: i32 = row.get(10)?;
    let max_connections: i64 = row.get(11)?;
    let speed_limit_bps: Option<i64> = row.get(12)?;
    let link_refresh_armed: i32 = row.get(18)?;

    Ok(DownloadSummary {
        id,
        url: row.get(1)?,
        source_page_url: row.get(2)?,
        filename: row.get(3)?,
        save_dir: row.get(4)?,
        category,
        queue_id: row.get(6)?,
        state,
        total_bytes: total_bytes.map(|v| v.max(0) as u64),
        downloaded_bytes: downloaded_bytes.max(0) as u64,
        resumable: resumable != 0,
        max_connections: max_connections.clamp(1, 32) as u32,
        active_connections: 0,
        speed_bps: 0,
        eta_seconds: None,
        speed_limit_bps: speed_limit_bps.map(|v| v.max(0) as u64),
        source_kind,
        etag: row.get(14)?,
        last_modified: row.get(15)?,
        expected_checksum,
        error,
        link_refresh_armed: link_refresh_armed != 0,
        created_at_ms: row.get(19)?,
        completed_at_ms: row.get(20)?,
    })
}

fn row_to_persisted_download(row: &rusqlite::Row<'_>) -> rusqlite::Result<PersistedDownload> {
    let id_str: String = row.get(0)?;
    let id = Uuid::parse_str(&id_str).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;

    let category_str: String = row.get(6)?;
    let state_str: String = row.get(8)?;
    let source_kind_str: String = row.get(14)?;
    let checksum_json: Option<String> = row.get(17)?;
    let error_json: Option<String> = row.get(18)?;
    let headers_json: String = row.get(19)?;
    let cookies_json: String = row.get(20)?;

    let category = str_to_category_kind(&category_str)?;
    let state = str_to_download_state(&state_str)?;
    let source_kind = str_to_source_kind(&source_kind_str)?;

    let expected_checksum: Option<ChecksumSpec> = checksum_json
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(17, rusqlite::types::Type::Text, Box::new(e))
        })?;
    let error: Option<DownloadErrorInfo> = error_json
        .map(|s| serde_json::from_str(&s))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(18, rusqlite::types::Type::Text, Box::new(e))
        })?;
    let headers_blob: Option<Vec<u8>> = row.get(28)?;
    let cookies_blob: Option<Vec<u8>> = row.get(29)?;
    let ephemeral_session: i32 = row.get::<_, Option<i32>>(30)?.unwrap_or(0);
    let explicit_category: i32 = row.get::<_, Option<i32>>(31)?.unwrap_or(0);

    let headers: HashMap<String, String> = if let Some(blob) = headers_blob {
        match dpapi_unprotect(&blob) {
            Ok(mut plain) => {
                let parsed = serde_json::from_slice(&plain).unwrap_or_default();
                zeroize::Zeroize::zeroize(&mut plain);
                parsed
            }
            Err(e) => {
                tracing::warn!(download_id = %id, "DPAPI headers_blob unreadable (e.g. portable profile move); falling back to empty headers: {e}");
                HashMap::new()
            }
        }
    } else {
        serde_json::from_str(&headers_json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(19, rusqlite::types::Type::Text, Box::new(e))
        })?
    };

    let cookies: Vec<CookieSpec> = if let Some(blob) = cookies_blob {
        match dpapi_unprotect(&blob) {
            Ok(mut plain) => {
                let parsed = serde_json::from_slice(&plain).unwrap_or_default();
                zeroize::Zeroize::zeroize(&mut plain);
                parsed
            }
            Err(e) => {
                tracing::warn!(download_id = %id, "DPAPI cookies_blob unreadable (e.g. portable profile move); falling back to empty cookies: {e}");
                Vec::new()
            }
        }
    } else {
        serde_json::from_str(&cookies_json).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(20, rusqlite::types::Type::Text, Box::new(e))
        })?
    };

    let total_bytes: Option<i64> = row.get(9)?;
    let downloaded_bytes: i64 = row.get(10)?;
    let resumable: i32 = row.get(11)?;
    let max_connections: i64 = row.get(12)?;
    let speed_limit_bps: Option<i64> = row.get(13)?;
    let link_refresh_armed: i32 = row.get(21)?;
    let proxy_blob: Option<Vec<u8>> = row.get(24)?;
    let ftp_mode_str: String = row
        .get::<_, Option<String>>(25)?
        .unwrap_or_else(|| "passive".to_string());
    let ftp_mode = str_to_ftp_mode(&ftp_mode_str).unwrap_or(FtpMode::Passive);
    let conflict_str: String = row
        .get::<_, Option<String>>(26)?
        .unwrap_or_else(|| "auto_rename".to_string());
    let conflict_policy = str_to_conflict_policy(&conflict_str).unwrap_or(ConflictPolicy::AutoRename);
    let explicit_save_dir: i32 = row.get::<_, Option<i32>>(27)?.unwrap_or(0);

    let proxy = match proxy_blob {
        Some(blob) => match dpapi_unprotect(&blob) {
            Ok(mut plain) => {
                let parsed = serde_json::from_slice::<ProxyConfig>(&plain).ok();
                zeroize::Zeroize::zeroize(&mut plain);
                parsed
            }
            Err(e) => {
                tracing::warn!(download_id = %id, "DPAPI proxy_blob unreadable (e.g. portable profile move); falling back to default proxy: {e}");
                None
            }
        },
        None => None,
    };

    Ok(PersistedDownload {
        summary: DownloadSummary {
            id,
            url: row.get(1)?,
            source_page_url: row.get(2)?,
            filename: row.get(3)?,
            save_dir: row.get(4)?,
            category,
            queue_id: row.get(7)?,
            state,
            total_bytes: total_bytes.map(|v| v.max(0) as u64),
            downloaded_bytes: downloaded_bytes.max(0) as u64,
            resumable: resumable != 0,
            max_connections: max_connections.clamp(1, 32) as u32,
            active_connections: 0,
            speed_bps: 0,
            eta_seconds: None,
            speed_limit_bps: speed_limit_bps.map(|v| v.max(0) as u64),
            source_kind,
            etag: row.get(15)?,
            last_modified: row.get(16)?,
            expected_checksum,
            error,
            link_refresh_armed: link_refresh_armed != 0,
            created_at_ms: row.get(22)?,
            completed_at_ms: row.get(23)?,
        },
        headers,
        cookies,
        part_path: row.get(5)?,
        proxy,
        ftp_mode,
        conflict_policy,
        explicit_save_dir: explicit_save_dir != 0,
        explicit_category: explicit_category != 0,
        ephemeral_session: ephemeral_session != 0,
        media_selection: row
            .get::<_, Option<String>>(32)?
            .and_then(|s| serde_json::from_str::<MediaSelection>(&s).ok()),
    })
}

fn download_state_to_str(v: DownloadState) -> &'static str {
    match v {
        DownloadState::Queued => "queued",
        DownloadState::Probing => "probing",
        DownloadState::Downloading => "downloading",
        DownloadState::Paused => "paused",
        DownloadState::Error => "error",
        DownloadState::Merging => "merging",
        DownloadState::Scanning => "scanning",
        DownloadState::Completed => "completed",
    }
}

fn str_to_download_state(s: &str) -> rusqlite::Result<DownloadState> {
    match s {
        "queued" => Ok(DownloadState::Queued),
        "probing" => Ok(DownloadState::Probing),
        "downloading" => Ok(DownloadState::Downloading),
        "paused" => Ok(DownloadState::Paused),
        "error" => Ok(DownloadState::Error),
        "merging" => Ok(DownloadState::Merging),
        "scanning" => Ok(DownloadState::Scanning),
        "completed" => Ok(DownloadState::Completed),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown download state '{other}'"),
            )),
        )),
    }
}

fn category_kind_to_str(v: CategoryKind) -> &'static str {
    match v {
        CategoryKind::Compressed => "compressed",
        CategoryKind::Documents => "documents",
        CategoryKind::Music => "music",
        CategoryKind::Programs => "programs",
        CategoryKind::Video => "video",
        CategoryKind::General => "general",
    }
}

fn str_to_category_kind(s: &str) -> rusqlite::Result<CategoryKind> {
    match s {
        "compressed" => Ok(CategoryKind::Compressed),
        "documents" => Ok(CategoryKind::Documents),
        "music" => Ok(CategoryKind::Music),
        "programs" => Ok(CategoryKind::Programs),
        "video" => Ok(CategoryKind::Video),
        "general" => Ok(CategoryKind::General),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown category kind '{other}'"),
            )),
        )),
    }
}

fn source_kind_to_str(v: SourceKind) -> &'static str {
    match v {
        SourceKind::Http => "http",
        SourceKind::Ftp => "ftp",
        SourceKind::Hls => "hls",
        SourceKind::Dash => "dash",
        SourceKind::Batch => "batch",
        SourceKind::YtDlp => "yt_dlp",
    }
}

fn str_to_source_kind(s: &str) -> rusqlite::Result<SourceKind> {
    match s {
        "http" => Ok(SourceKind::Http),
        "ftp" => Ok(SourceKind::Ftp),
        "hls" => Ok(SourceKind::Hls),
        "dash" => Ok(SourceKind::Dash),
        "batch" => Ok(SourceKind::Batch),
        "yt_dlp" => Ok(SourceKind::YtDlp),
        other => Err(rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown source kind '{other}'"),
            )),
        )),
    }
}

fn ftp_mode_to_str(v: FtpMode) -> &'static str {
    match v {
        FtpMode::Passive => "passive",
        FtpMode::Active => "active",
    }
}

fn str_to_ftp_mode(s: &str) -> Option<FtpMode> {
    match s {
        "passive" => Some(FtpMode::Passive),
        "active" => Some(FtpMode::Active),
        _ => None,
    }
}

fn conflict_policy_to_str(v: ConflictPolicy) -> &'static str {
    match v {
        ConflictPolicy::AutoRename => "auto_rename",
        ConflictPolicy::Overwrite => "overwrite",
        ConflictPolicy::Prompt => "prompt",
        ConflictPolicy::ResumeExisting => "resume_existing",
    }
}

fn str_to_conflict_policy(s: &str) -> Option<ConflictPolicy> {
    match s {
        "auto_rename" => Some(ConflictPolicy::AutoRename),
        "overwrite" => Some(ConflictPolicy::Overwrite),
        "prompt" => Some(ConflictPolicy::Prompt),
        "resume_existing" => Some(ConflictPolicy::ResumeExisting),
        _ => None,
    }
}
