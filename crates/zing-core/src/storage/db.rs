use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tokio::sync::{Semaphore, oneshot};
use uuid::Uuid;
use zing_ipc::{
    AppSettings, CategoryKind, CategoryRule, ChecksumSpec, ConflictPolicy, CookieSpec,
    DownloadErrorInfo, DownloadState, DownloadSummary, FtpMode, GrabberAsset, GrabberProject,
    GrabberRunState, MediaSelection, ProxyConfig, QueueConfig, RedactedHeaders, ScheduledDownload,
    ScheduledDownloadStatus, SeedingPolicy, SegmentSpan, SourceKind, SyncTrackedUrl,
    TorrentSummaryMeta, redact_url_userinfo,
};

use crate::categories::default_categories;
use crate::error::CoreError;
use crate::scheduler::default_queues;
use crate::storage::vault::{CredentialVault, dpapi_protect, dpapi_unprotect};

const WRITE_QUEUE_CAPACITY: usize = 256;
const READ_POOL_MAX_CONNS: usize = 2;
const SCHEMA_VERSION: i64 = 4;

const SQL_CREATE_SCHEDULED_DOWNLOADS_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS scheduled_downloads (
        id TEXT PRIMARY KEY,
        queue_id TEXT NOT NULL,
        url TEXT NOT NULL,
        scheduled_at_ms INTEGER NOT NULL,
        speed_limit_bps INTEGER,
        status TEXT NOT NULL DEFAULT 'pending',
        download_id TEXT,
        error_message TEXT,
        created_at_ms INTEGER NOT NULL,
        triggered_at_ms INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_scheduled_downloads_status_at
        ON scheduled_downloads(status, scheduled_at_ms ASC);
";

const SQL_CREATE_TORRENT_TABLES: &str = "
    CREATE TABLE IF NOT EXISTS torrents (
        download_id TEXT PRIMARY KEY REFERENCES downloads(id) ON DELETE CASCADE,
        info_hash TEXT NOT NULL,
        magnet_uri TEXT,
        torrent_file_path TEXT,
        seeding_policy_json TEXT NOT NULL,
        seeding_active INTEGER NOT NULL DEFAULT 0,
        uploaded_bytes INTEGER NOT NULL DEFAULT 0,
        seeding_elapsed_ms INTEGER NOT NULL DEFAULT 0,
        selected_files_only INTEGER NOT NULL DEFAULT 1,
        sequential INTEGER NOT NULL DEFAULT 0,
        piece_count INTEGER NOT NULL DEFAULT 0,
        piece_length INTEGER NOT NULL DEFAULT 0,
        private_torrent INTEGER NOT NULL DEFAULT 0
    );

    CREATE TABLE IF NOT EXISTS torrent_files (
        download_id TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
        file_index INTEGER NOT NULL,
        rel_path TEXT NOT NULL,
        length_bytes INTEGER NOT NULL,
        downloaded_bytes INTEGER NOT NULL DEFAULT 0,
        selected INTEGER NOT NULL DEFAULT 1,
        priority INTEGER NOT NULL DEFAULT 1,
        PRIMARY KEY (download_id, file_index)
    );

    CREATE INDEX IF NOT EXISTS idx_torrents_info_hash ON torrents(info_hash);
";

const SQL_SELECT_DOWNLOAD_BY_ID: &str = "
    SELECT
        d.id, d.url, d.source_page_url, d.filename, d.save_dir, d.part_path,
        d.category, d.queue_id, d.state, d.total_bytes, d.downloaded_bytes,
        d.resumable, d.max_connections, d.speed_limit_bps, d.source_kind,
        d.etag, d.last_modified, d.expected_checksum_json, d.error_json,
        d.headers_json, d.cookies_json, d.link_refresh_armed,
        d.created_at_ms, d.completed_at_ms, d.proxy_blob, d.ftp_mode,
        d.conflict_policy, d.explicit_save_dir,
        d.headers_blob, d.cookies_blob, d.ephemeral_session, d.explicit_category, d.media_selection_json,
        t.info_hash, t.seeding_policy_json, t.seeding_active,
        t.uploaded_bytes, t.piece_count, t.private_torrent
    FROM downloads d
    LEFT JOIN torrents t ON t.download_id = d.id
    WHERE d.id = ?1
";

const SQL_SELECT_ALL_DOWNLOADS: &str = "
    SELECT
        d.id, d.url, d.source_page_url, d.filename, d.save_dir, d.part_path,
        d.category, d.queue_id, d.state, d.total_bytes, d.downloaded_bytes,
        d.resumable, d.max_connections, d.speed_limit_bps, d.source_kind,
        d.etag, d.last_modified, d.expected_checksum_json, d.error_json,
        d.headers_json, d.cookies_json, d.link_refresh_armed,
        d.created_at_ms, d.completed_at_ms, d.proxy_blob, d.ftp_mode,
        d.conflict_policy, d.explicit_save_dir,
        d.headers_blob, d.cookies_blob, d.ephemeral_session, d.explicit_category, d.media_selection_json,
        t.info_hash, t.seeding_policy_json, t.seeding_active,
        t.uploaded_bytes, t.piece_count, t.private_torrent
    FROM downloads d
    LEFT JOIN torrents t ON t.download_id = d.id
    ORDER BY d.created_at_ms DESC, d.id DESC
";

const SQL_SELECT_ALL_DOWNLOAD_SUMMARIES: &str = "
    SELECT
        d.id, d.url, d.source_page_url, d.filename, d.save_dir,
        d.category, d.queue_id, d.state, d.total_bytes, d.downloaded_bytes,
        d.resumable, d.max_connections, d.speed_limit_bps, d.source_kind,
        d.etag, d.last_modified, d.expected_checksum_json, d.error_json,
        d.link_refresh_armed, d.created_at_ms, d.completed_at_ms,
        t.info_hash, t.seeding_policy_json, t.seeding_active,
        t.uploaded_bytes, t.piece_count, t.private_torrent
    FROM downloads d
    LEFT JOIN torrents t ON t.download_id = d.id
    ORDER BY d.created_at_ms DESC, d.id DESC
";

const SQL_SELECT_QUEUED_IN_QUEUE: &str = "
    SELECT
        d.id, d.url, d.source_page_url, d.filename, d.save_dir, d.part_path,
        d.category, d.queue_id, d.state, d.total_bytes, d.downloaded_bytes,
        d.resumable, d.max_connections, d.speed_limit_bps, d.source_kind,
        d.etag, d.last_modified, d.expected_checksum_json, d.error_json,
        d.headers_json, d.cookies_json, d.link_refresh_armed,
        d.created_at_ms, d.completed_at_ms, d.proxy_blob, d.ftp_mode,
        d.conflict_policy, d.explicit_save_dir,
        d.headers_blob, d.cookies_blob, d.ephemeral_session, d.explicit_category, d.media_selection_json,
        t.info_hash, t.seeding_policy_json, t.seeding_active,
        t.uploaded_bytes, t.piece_count, t.private_torrent
    FROM downloads d
    LEFT JOIN torrents t ON t.download_id = d.id
    WHERE d.queue_id = ?1 AND d.state = 'queued' ORDER BY d.created_at_ms ASC, d.id ASC
";

const SQL_SELECT_QUEUED_IN_QUEUE_LIMITED: &str = "
    SELECT
        d.id, d.url, d.source_page_url, d.filename, d.save_dir, d.part_path,
        d.category, d.queue_id, d.state, d.total_bytes, d.downloaded_bytes,
        d.resumable, d.max_connections, d.speed_limit_bps, d.source_kind,
        d.etag, d.last_modified, d.expected_checksum_json, d.error_json,
        d.headers_json, d.cookies_json, d.link_refresh_armed,
        d.created_at_ms, d.completed_at_ms, d.proxy_blob, d.ftp_mode,
        d.conflict_policy, d.explicit_save_dir,
        d.headers_blob, d.cookies_blob, d.ephemeral_session, d.explicit_category, d.media_selection_json,
        t.info_hash, t.seeding_policy_json, t.seeding_active,
        t.uploaded_bytes, t.piece_count, t.private_torrent
    FROM downloads d
    LEFT JOIN torrents t ON t.download_id = d.id
    WHERE d.queue_id = ?1 AND d.state = 'queued' ORDER BY d.created_at_ms ASC, d.id ASC LIMIT ?2
";

const SQL_FIND_RESUMABLE_BY_PART_PATH: &str = "
    SELECT
        d.id, d.url, d.source_page_url, d.filename, d.save_dir, d.part_path,
        d.category, d.queue_id, d.state, d.total_bytes, d.downloaded_bytes,
        d.resumable, d.max_connections, d.speed_limit_bps, d.source_kind,
        d.etag, d.last_modified, d.expected_checksum_json, d.error_json,
        d.headers_json, d.cookies_json, d.link_refresh_armed,
        d.created_at_ms, d.completed_at_ms, d.proxy_blob, d.ftp_mode,
        d.conflict_policy, d.explicit_save_dir,
        d.headers_blob, d.cookies_blob, d.ephemeral_session, d.explicit_category, d.media_selection_json,
        t.info_hash, t.seeding_policy_json, t.seeding_active,
        t.uploaded_bytes, t.piece_count, t.private_torrent
    FROM downloads d
    LEFT JOIN torrents t ON t.download_id = d.id
    WHERE d.part_path = ?1 AND d.id != ?2 AND d.state IN ('paused', 'error', 'queued')
    ORDER BY d.created_at_ms DESC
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

impl Drop for PersistedDownload {
    fn drop(&mut self) {
        for v in self.headers.values_mut() {
            zeroize::Zeroize::zeroize(v);
        }
        for c in &mut self.cookies {
            zeroize::Zeroize::zeroize(&mut c.value);
        }
        if let Some(ref mut p) = self.proxy {
            if let Some(ref mut pass) = p.password {
                zeroize::Zeroize::zeroize(pass);
            }
            for fb in &mut p.fallback_proxies {
                if let Some(ref mut pass) = fb.password {
                    zeroize::Zeroize::zeroize(pass);
                }
            }
        }
    }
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

/// Persisted file entry belonging to a BitTorrent download (`torrent_files` table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedTorrentFile {
    pub file_index: u32,
    pub rel_path: String,
    pub length_bytes: u64,
    pub downloaded_bytes: u64,
    pub selected: bool,
    pub priority: u8,
}

/// Persisted BitTorrent metadata and seeding state (`torrents` + `torrent_files` tables).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedTorrent {
    pub download_id: Uuid,
    pub info_hash: String,
    pub magnet_uri: Option<String>,
    pub torrent_file_path: Option<String>,
    pub seeding_policy: SeedingPolicy,
    pub seeding_active: bool,
    pub uploaded_bytes: u64,
    pub seeding_elapsed_ms: i64,
    pub selected_files_only: bool,
    pub sequential: bool,
    pub piece_count: u32,
    pub piece_length: u64,
    pub private_torrent: bool,
    pub files: Vec<PersistedTorrentFile>,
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

                // Cleanly truncate WAL, reclaim excess freelist pages, and update planner stats on shutdown (skip for :memory:).
                if !is_memory {
                    maybe_incremental_vacuum(&conn);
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
                let _ = conn.execute_batch(
                    "PRAGMA mmap_size = 0; PRAGMA wal_checkpoint(PASSIVE); PRAGMA shrink_memory;",
                );
                maybe_incremental_vacuum(conn);
                Ok(())
            })
            .await;
    }
}

fn maybe_incremental_vacuum(conn: &Connection) {
    let freelist: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap_or(0);
    if freelist > 512 {
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(256);");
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
        std::fs::create_dir_all(crate::storage::file::to_windows_extended_path(parent))?;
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
        PRAGMA mmap_size = 0;
        PRAGMA auto_vacuum = INCREMENTAL;
        ",
    )?;

    // Strictly outside any active transaction and BEFORE ReadConnPool::new runs:
    // if an existing DB wasn't created with `auto_vacuum = INCREMENTAL` (2), convert it now via VACUUM.
    let auto_vac: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .unwrap_or(0);
    if auto_vac != 2 {
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
    }

    conn.execute_batch(
        "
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
        if user_version < 1 {
            for alter_sql in [
                "ALTER TABLE downloads ADD COLUMN proxy_blob BLOB",
                "ALTER TABLE downloads ADD COLUMN ftp_mode TEXT NOT NULL DEFAULT 'passive'",
                "ALTER TABLE downloads ADD COLUMN conflict_policy TEXT NOT NULL DEFAULT 'auto_rename'",
                "ALTER TABLE downloads ADD COLUMN explicit_save_dir INTEGER NOT NULL DEFAULT 0",
                "ALTER TABLE downloads ADD COLUMN headers_blob BLOB",
                "ALTER TABLE downloads ADD COLUMN cookies_blob BLOB",
                "ALTER TABLE downloads ADD COLUMN ephemeral_session INTEGER NOT NULL DEFAULT 0",
                "ALTER TABLE downloads ADD COLUMN explicit_category INTEGER NOT NULL DEFAULT 0",
                "ALTER TABLE downloads ADD COLUMN media_selection_json TEXT",
            ] {
                if let Err(err) = conn.execute(alter_sql, []) {
                    let is_duplicate_col = err
                        .to_string()
                        .to_ascii_lowercase()
                        .contains("duplicate column name");
                    if !is_duplicate_col {
                        return Err(err.into());
                    }
                }
            }
        }
        conn.execute_batch(SQL_CREATE_TORRENT_TABLES)?;
        conn.execute_batch(SQL_CREATE_SCHEDULED_DOWNLOADS_TABLE)?;
        conn.execute(&format!("PRAGMA user_version = {SCHEMA_VERSION}"), [])?;
    }

    Ok(conn)
}

/// In-memory RAM-only state for `ephemeral_session == true` (Incognito) downloads.
/// Never written to SQLite (`downloads`, `segments`, `torrents`, or `torrent_files`).
#[derive(Debug, Default)]
struct EphemeralDbStore {
    downloads: HashMap<Uuid, PersistedDownload>,
    segments: HashMap<Uuid, Vec<SegmentSpan>>,
    torrents: HashMap<Uuid, PersistedTorrent>,
}

fn sanitize_ephemeral_record(rec: &PersistedDownload) -> PersistedDownload {
    let mut safe = rec.clone();
    safe.summary.url = "ephemeral://redacted".to_string();
    safe.summary.source_page_url = None;
    safe.summary.ephemeral_session = true;
    safe.summary.error = safe.summary.error.as_ref().map(redact_error_for_ephemeral);
    if let Some(ref mut tm) = safe.summary.torrent {
        tm.info_hash = "ephemeral".to_string();
    }
    safe.headers.clear();
    safe.cookies.clear();
    safe.proxy = None;
    safe.media_selection = None;
    safe
}

fn sanitize_ephemeral_torrent(info: &PersistedTorrent) -> PersistedTorrent {
    let mut safe = info.clone();
    safe.info_hash = "ephemeral".to_string();
    safe.magnet_uri = None;
    safe.torrent_file_path = None;
    safe
}

/// Thread-safe SQLite WAL state store backed by a dedicated blocking writer actor thread
/// and a read-only connection pool.
#[derive(Debug, Clone)]
pub struct StateDb {
    actor: Arc<DbActor>,
    ephemeral: Arc<Mutex<EphemeralDbStore>>,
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
        let db = Self {
            actor,
            ephemeral: Arc::new(Mutex::new(EphemeralDbStore::default())),
        };
        db.seed_defaults(default_save_dir)?;
        Ok(db)
    }

    /// Purges all RAM-only Incognito (`ephemeral_session == true`) download, segment, and torrent records.
    /// Returns `(id, part_path, save_dir)` for incomplete ephemeral downloads so shutdown can purge
    /// partial `.zingpart` and `.zing_<id>` files from disk before clearing RAM state.
    pub fn incomplete_ephemeral_cleanup_targets(&self) -> Vec<(Uuid, String, String)> {
        let Ok(g) = self.ephemeral.lock() else {
            return Vec::new();
        };
        g.downloads
            .values()
            .filter(|rec| rec.summary.state != DownloadState::Completed)
            .map(|rec| {
                (
                    rec.summary.id,
                    rec.part_path.clone(),
                    rec.summary.save_dir.clone(),
                )
            })
            .collect()
    }

    pub fn clear_ephemeral(&self) {
        if let Ok(mut g) = self.ephemeral.lock() {
            g.downloads.clear();
            g.segments.clear();
            g.torrents.clear();
        }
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
        if rec.ephemeral_session {
            if let Ok(mut g) = self.ephemeral.lock() {
                g.downloads
                    .insert(rec.summary.id, sanitize_ephemeral_record(rec));
            }
            return Ok(());
        }
        let rec = rec.clone();
        self.actor
            .write_sync(move |conn| upsert_download_on_conn(conn, &rec))
    }

    pub async fn upsert_download_async(&self, rec: PersistedDownload) -> Result<(), CoreError> {
        if rec.ephemeral_session {
            if let Ok(mut g) = self.ephemeral.lock() {
                g.downloads
                    .insert(rec.summary.id, sanitize_ephemeral_record(&rec));
            }
            return Ok(());
        }
        self.actor
            .write_async(move |conn| upsert_download_on_conn(conn, &rec))
            .await
    }

    /// Updates an existing download row without re-inserting it if concurrently deleted.
    /// Returns `Ok(true)` if the row existed and was updated, or `Ok(false)` if it was absent.
    pub async fn update_download_if_exists_async(
        &self,
        rec: PersistedDownload,
    ) -> Result<bool, CoreError> {
        if rec.ephemeral_session {
            if let Ok(mut g) = self.ephemeral.lock() {
                if g.downloads.contains_key(&rec.summary.id) {
                    g.downloads
                        .insert(rec.summary.id, sanitize_ephemeral_record(&rec));
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        self.actor
            .write_async(move |conn| write_download_on_conn(conn, &rec, true))
            .await
    }

    /// Atomically inserts or updates a batch of downloads inside a single SQLite transaction.
    pub fn upsert_downloads_batch(&self, recs: &[PersistedDownload]) -> Result<(), CoreError> {
        let mut persistent = Vec::with_capacity(recs.len());
        {
            if let Ok(mut g) = self.ephemeral.lock() {
                for rec in recs {
                    if rec.ephemeral_session {
                        g.downloads
                            .insert(rec.summary.id, sanitize_ephemeral_record(rec));
                    } else {
                        persistent.push(rec.clone());
                    }
                }
            } else {
                persistent.extend(recs.iter().filter(|r| !r.ephemeral_session).cloned());
            }
        }
        if persistent.is_empty() {
            return Ok(());
        }
        self.actor
            .write_sync(move |conn| upsert_downloads_batch_on_conn(conn, &persistent))
    }

    /// Async counterpart of `upsert_downloads_batch` executing inside one SQLite transaction.
    pub async fn upsert_downloads_batch_async(
        &self,
        recs: Vec<PersistedDownload>,
    ) -> Result<(), CoreError> {
        let mut persistent = Vec::with_capacity(recs.len());
        {
            if let Ok(mut g) = self.ephemeral.lock() {
                for rec in &recs {
                    if rec.ephemeral_session {
                        g.downloads
                            .insert(rec.summary.id, sanitize_ephemeral_record(rec));
                    } else {
                        persistent.push(rec.clone());
                    }
                }
            } else {
                persistent.extend(recs.into_iter().filter(|r| !r.ephemeral_session));
            }
        }
        if persistent.is_empty() {
            return Ok(());
        }
        self.actor
            .write_async(move |conn| upsert_downloads_batch_on_conn(conn, &persistent))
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.state = state;
            rec.summary.error = error.map(redact_error_for_ephemeral);
            if let Some(ts) = completed_at_ms {
                rec.summary.completed_at_ms = Some(ts);
            }
            return Ok(());
        }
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
        let _ = self
            .update_download_state_if_exists_async(id, state, error, completed_at_ms)
            .await?;
        Ok(())
    }

    pub async fn update_download_state_if_exists_async(
        &self,
        id: Uuid,
        state: DownloadState,
        error: Option<DownloadErrorInfo>,
        completed_at_ms: Option<i64>,
    ) -> Result<bool, CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.state = state;
            rec.summary.error = error.as_ref().map(redact_error_for_ephemeral);
            if let Some(ts) = completed_at_ms {
                rec.summary.completed_at_ms = Some(ts);
            }
            return Ok(true);
        }
        self.actor
            .write_async(move |conn| {
                update_download_state_on_conn_checked(
                    conn,
                    id,
                    state,
                    error.as_ref(),
                    completed_at_ms,
                )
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
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&id)
        {
            if let Some(rec) = g.downloads.get_mut(&id) {
                rec.summary.state = DownloadState::Completed;
                if total_bytes.is_some() {
                    rec.summary.total_bytes = total_bytes;
                }
                rec.summary.downloaded_bytes = downloaded_bytes;
                rec.summary.error = None;
                rec.summary.completed_at_ms = Some(completed_at_ms);
            }
            g.segments.remove(&id);
            return Ok(());
        }
        self.actor
            .write_async(move |conn| {
                let tx = conn.transaction()?;
                let id_str = id.to_string();
                {
                    let mut stmt = tx.prepare_cached(
                        "UPDATE downloads
                         SET state = 'completed',
                             total_bytes = COALESCE(?2, total_bytes),
                             downloaded_bytes = ?3,
                             error_json = NULL,
                             completed_at_ms = ?4
                         WHERE id = ?1",
                    )?;
                    stmt.execute(params![
                        &id_str,
                        total_bytes.map(|v| v as i64),
                        downloaded_bytes as i64,
                        completed_at_ms,
                    ])?;
                }
                {
                    let mut del =
                        tx.prepare_cached("DELETE FROM segments WHERE download_id = ?1")?;
                    del.execute(params![&id_str])?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
    }

    /// Updates `speed_limit_bps` for a persisted download.
    pub fn update_speed_limit(&self, id: Uuid, limit_bps: Option<u64>) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.speed_limit_bps = limit_bps;
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.speed_limit_bps = limit_bps;
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.max_connections = clamped;
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.max_connections = clamped;
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.downloaded_bytes = downloaded_bytes;
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.queue_id = queue_id;
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.link_refresh_armed = link_refresh_armed;
            if new_url.is_some() {
                rec.summary.url = "ephemeral://redacted".to_string();
                rec.summary.error = None;
            }
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.downloaded_bytes = downloaded_bytes;
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.downloaded_bytes = downloaded_bytes;
            g.segments.insert(id, spans.to_vec());
            return Ok(());
        }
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
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&id)
        {
            rec.summary.downloaded_bytes = downloaded_bytes;
            g.segments.insert(id, spans);
            return Ok(());
        }
        self.actor
            .write_async(move |conn| {
                checkpoint_segments_on_conn(conn, id, downloaded_bytes, &spans)
            })
            .await
    }

    /// Moves any downloads left in active states from an unclean crash to `paused`,
    /// preserving all persisted segment offsets for exact byte-level resume, deletes any
    /// legacy `ephemeral_session` rows from disk, and resets any interrupted `grabber_projects`
    /// back to `cancelled` so the UI unlocks cleanly.
    pub fn recover_interrupted_on_startup(&self) -> Result<usize, CoreError> {
        self.actor.write_sync(|conn| {
            let tx = conn.transaction()?;
            let purged_ephemeral =
                tx.execute("DELETE FROM downloads WHERE ephemeral_session != 0", [])?;
            let changed = tx.execute(
                "UPDATE downloads SET state = 'paused' WHERE state IN ('probing', 'downloading', 'merging', 'scanning')",
                [],
            )?;
            let _ = tx.execute(
                "UPDATE torrents SET seeding_active = 0 WHERE seeding_active != 0",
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
            Ok(changed + recovered_grabbers + purged_ephemeral)
        })
    }

    /// Counts downloads currently in `queued` state across all queues.
    pub fn count_queued_downloads(&self) -> Result<u32, CoreError> {
        let eph_queued = self
            .ephemeral
            .lock()
            .map(|g| {
                g.downloads
                    .values()
                    .filter(|r| r.summary.state == DownloadState::Queued)
                    .count() as u32
            })
            .unwrap_or(0);
        let db_queued = self.actor.read_sync(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM downloads WHERE state = 'queued'",
                [],
                |r| r.get(0),
            )?;
            Ok(count.max(0) as u32)
        })?;
        Ok(db_queued.saturating_add(eph_queued))
    }

    /// Returns distinct persisted `save_dir`s and `id -> DownloadState` map for startup temp cleanup.
    pub fn list_save_dirs_and_states(
        &self,
    ) -> Result<(Vec<PathBuf>, HashMap<Uuid, DownloadState>), CoreError> {
        self.actor.read_sync(|conn| {
            let mut dirs_set = std::collections::HashSet::new();
            let mut states = HashMap::new();
            let mut stmt = conn.prepare("SELECT id, save_dir, state FROM downloads")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let id_str: String = row.get(0)?;
                let save_dir: String = row.get(1)?;
                let state_str: String = row.get(2)?;
                if !save_dir.trim().is_empty() {
                    dirs_set.insert(PathBuf::from(save_dir));
                }
                if let Ok(id) = Uuid::parse_str(&id_str)
                    && let Ok(st) = str_to_download_state(&state_str)
                {
                    states.insert(id, st);
                }
            }
            Ok((dirs_set.into_iter().collect(), states))
        })
    }

    /// Loads a single persisted download record by ID.
    pub fn load_download(&self, id: Uuid) -> Result<Option<PersistedDownload>, CoreError> {
        if let Ok(g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get(&id)
        {
            return Ok(Some(rec.clone()));
        }
        self.actor
            .read_sync(move |conn| load_download_on_conn(conn, id))
    }

    pub async fn load_download_async(
        &self,
        id: Uuid,
    ) -> Result<Option<PersistedDownload>, CoreError> {
        if let Ok(g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get(&id)
        {
            return Ok(Some(rec.clone()));
        }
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
        let mut items = self.actor.read_sync(load_all_download_summaries_on_conn)?;
        if let Ok(g) = self.ephemeral.lock()
            && !g.downloads.is_empty()
        {
            items.extend(g.downloads.values().map(|r| r.summary.clone()));
            items.sort_by(|a, b| {
                b.created_at_ms
                    .cmp(&a.created_at_ms)
                    .then_with(|| b.id.cmp(&a.id))
            });
        }
        Ok(items)
    }

    /// Loads download summaries filtered and cursor-paginated directly in SQLite (plus
    /// matching RAM-only ephemeral records) so listing stays fast on large histories.
    pub async fn query_download_summaries_async(
        &self,
        filter_state: Option<DownloadState>,
        category: Option<CategoryKind>,
        queue_id: Option<String>,
        search: Option<String>,
        cursor: Option<Uuid>,
        limit: Option<usize>,
    ) -> Result<(Vec<DownloadSummary>, Option<String>), CoreError> {
        let state_str = filter_state.map(download_state_to_str);
        let category_str = category.map(category_kind_to_str);
        let search_trimmed = search
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let cursor_str = cursor.map(|id| id.to_string());
        let capped_limit = limit.map(|l| l.clamp(1, 1000));

        // Snapshot matching ephemeral items in memory first (for both cursor resolution & merge).
        let eph_snapshot: Vec<DownloadSummary> = self
            .ephemeral
            .lock()
            .map(|g| g.downloads.values().map(|r| r.summary.clone()).collect())
            .unwrap_or_default();
        let eph_cursor_key: Option<(i64, String)> = cursor.and_then(|cid| {
            eph_snapshot
                .iter()
                .find(|s| s.id == cid)
                .map(|s| (s.created_at_ms, s.id.to_string()))
        });

        let state_s = state_str.map(ToString::to_string);
        let cat_s = category_str.map(ToString::to_string);
        let qid_s = queue_id.clone();
        let search_s = search_trimmed.clone();

        let (mut sql_items, cursor_missing_everywhere) = self
            .actor
            .read_async(move |conn| {
                query_download_summaries_on_conn(
                    conn,
                    state_s.as_deref(),
                    cat_s.as_deref(),
                    qid_s.as_deref(),
                    search_s.as_deref(),
                    cursor_str.as_deref(),
                    eph_cursor_key,
                    capped_limit.map(|c| c + 1),
                )
            })
            .await?;

        if cursor_missing_everywhere {
            return Ok((Vec::new(), None));
        }

        if !eph_snapshot.is_empty() {
            let cursor_key_resolved = if let Some(cid) = cursor {
                if let Some(ek) = eph_snapshot
                    .iter()
                    .find(|s| s.id == cid)
                    .map(|s| (s.created_at_ms, s.id))
                {
                    Some(ek)
                } else {
                    self.actor
                        .read_async(move |conn| {
                            let key: Option<i64> = conn
                                .query_row(
                                    "SELECT created_at_ms FROM downloads WHERE id = ?1",
                                    params![cid.to_string()],
                                    |r| r.get(0),
                                )
                                .optional()?;
                            Ok(key.map(|ts| (ts, cid)))
                        })
                        .await?
                }
            } else {
                None
            };

            let matching_eph = eph_snapshot.into_iter().filter(|s| {
                if let Some(st) = filter_state
                    && s.state != st
                {
                    return false;
                }
                if let Some(cat) = category
                    && s.category != cat
                {
                    return false;
                }
                if let Some(ref qid) = queue_id
                    && s.queue_id != *qid
                {
                    return false;
                }
                if let Some(ref needle) = search_trimmed {
                    let match_any = s.filename.to_ascii_lowercase().contains(needle)
                        || s.url.to_ascii_lowercase().contains(needle)
                        || s.save_dir.to_ascii_lowercase().contains(needle);
                    if !match_any {
                        return false;
                    }
                }
                if let Some((c_ts, c_id)) = cursor_key_resolved
                    && (s.created_at_ms > c_ts || (s.created_at_ms == c_ts && s.id >= c_id))
                {
                    return false;
                }
                true
            });
            sql_items.extend(matching_eph);
            sql_items.sort_by(|a, b| {
                b.created_at_ms
                    .cmp(&a.created_at_ms)
                    .then_with(|| b.id.cmp(&a.id))
            });
        }

        let next_cursor = if let Some(capped) = capped_limit {
            if sql_items.len() > capped {
                sql_items.truncate(capped);
                sql_items.last().map(|last| last.id.to_string())
            } else {
                None
            }
        } else {
            None
        };

        Ok((sql_items, next_cursor))
    }

    /// Async counterpart of `load_all_download_summaries` (zero DPAPI IPC).
    pub async fn load_all_download_summaries_async(
        &self,
    ) -> Result<Vec<DownloadSummary>, CoreError> {
        let mut items = self
            .actor
            .read_async(load_all_download_summaries_on_conn)
            .await?;
        if let Ok(g) = self.ephemeral.lock()
            && !g.downloads.is_empty()
        {
            items.extend(g.downloads.values().map(|r| r.summary.clone()));
            items.sort_by(|a, b| {
                b.created_at_ms
                    .cmp(&a.created_at_ms)
                    .then_with(|| b.id.cmp(&a.id))
            });
        }
        Ok(items)
    }

    /// Loads IDs of downloads eligible for `resume_all_async` without decrypting blobs.
    pub async fn load_resumable_download_ids_async(&self) -> Result<Vec<Uuid>, CoreError> {
        let mut pairs: Vec<(i64, Uuid)> = self
            .actor
            .read_async(|conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, created_at_ms FROM downloads
                     WHERE state IN ('paused', 'error', 'queued')
                     ORDER BY created_at_ms DESC, id DESC",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                    .filter_map(|r| {
                        r.ok()
                            .and_then(|(s, ts)| Uuid::parse_str(&s).ok().map(|id| (ts, id)))
                    })
                    .collect();
                Ok(rows)
            })
            .await?;
        if let Ok(g) = self.ephemeral.lock() {
            for r in g.downloads.values() {
                if matches!(
                    r.summary.state,
                    DownloadState::Paused | DownloadState::Error | DownloadState::Queued
                ) {
                    pairs.push((r.summary.created_at_ms, r.summary.id));
                }
            }
        }
        pairs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        Ok(pairs.into_iter().map(|(_, id)| id).collect())
    }

    /// Loads all persisted download records ordered by creation time descending.
    pub fn load_all_downloads(&self) -> Result<Vec<PersistedDownload>, CoreError> {
        let mut items = self.actor.read_sync(load_all_downloads_on_conn)?;
        if let Ok(g) = self.ephemeral.lock()
            && !g.downloads.is_empty()
        {
            items.extend(g.downloads.values().cloned());
            items.sort_by(|a, b| {
                b.summary
                    .created_at_ms
                    .cmp(&a.summary.created_at_ms)
                    .then_with(|| b.summary.id.cmp(&a.summary.id))
            });
        }
        Ok(items)
    }

    pub async fn load_all_downloads_async(&self) -> Result<Vec<PersistedDownload>, CoreError> {
        let mut items = self.actor.read_async(load_all_downloads_on_conn).await?;
        if let Ok(g) = self.ephemeral.lock()
            && !g.downloads.is_empty()
        {
            items.extend(g.downloads.values().cloned());
            items.sort_by(|a, b| {
                b.summary
                    .created_at_ms
                    .cmp(&a.summary.created_at_ms)
                    .then_with(|| b.summary.id.cmp(&a.summary.id))
            });
        }
        Ok(items)
    }

    /// Counts downloads in `queued` state belonging to `queue_id` (index-only scan, zero DPAPI).
    pub async fn count_queued_in_queue_async(&self, queue_id: &str) -> Result<usize, CoreError> {
        let eph_count = self
            .ephemeral
            .lock()
            .map(|g| {
                g.downloads
                    .values()
                    .filter(|r| {
                        r.summary.queue_id == queue_id && r.summary.state == DownloadState::Queued
                    })
                    .count()
            })
            .unwrap_or(0);
        let qid = queue_id.to_string();
        let db_count = self
            .actor
            .read_async(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT COUNT(*) FROM downloads WHERE queue_id = ?1 AND state = 'queued'",
                )?;
                let count: i64 = stmt.query_row(params![qid], |r| r.get(0))?;
                Ok(count.max(0) as usize)
            })
            .await?;
        Ok(db_count.saturating_add(eph_count))
    }

    /// Loads up to `limit` downloads in `queued` state belonging to `queue_id` (oldest first).
    pub async fn load_queued_in_queue_limited_async(
        &self,
        queue_id: &str,
        limit: usize,
    ) -> Result<Vec<PersistedDownload>, CoreError> {
        let qid = queue_id.to_string();
        let lim = limit.max(1) as i64;
        let mut rows = self
            .actor
            .read_async(move |conn| {
                let mut stmt = conn.prepare_cached(SQL_SELECT_QUEUED_IN_QUEUE_LIMITED)?;
                let rows = stmt
                    .query_map(params![qid, lim], row_to_persisted_download)?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await?;
        if let Ok(g) = self.ephemeral.lock()
            && !g.downloads.is_empty()
        {
            let eph: Vec<PersistedDownload> = g
                .downloads
                .values()
                .filter(|r| {
                    r.summary.queue_id == queue_id && r.summary.state == DownloadState::Queued
                })
                .cloned()
                .collect();
            if !eph.is_empty() {
                rows.extend(eph);
                rows.sort_by(|a, b| {
                    a.summary
                        .created_at_ms
                        .cmp(&b.summary.created_at_ms)
                        .then_with(|| a.summary.id.cmp(&b.summary.id))
                });
                rows.truncate(limit.max(1));
            }
        }
        Ok(rows)
    }

    /// Loads all downloads in `queued` state belonging to `queue_id` (oldest first).
    pub fn load_queued_in_queue(&self, queue_id: &str) -> Result<Vec<PersistedDownload>, CoreError> {
        let qid = queue_id.to_string();
        let mut rows = self
            .actor
            .read_sync(move |conn| load_queued_in_queue_on_conn(conn, &qid))?;
        if let Ok(g) = self.ephemeral.lock()
            && !g.downloads.is_empty()
        {
            let eph: Vec<PersistedDownload> = g
                .downloads
                .values()
                .filter(|r| {
                    r.summary.queue_id == queue_id && r.summary.state == DownloadState::Queued
                })
                .cloned()
                .collect();
            if !eph.is_empty() {
                rows.extend(eph);
                rows.sort_by(|a, b| {
                    a.summary
                        .created_at_ms
                        .cmp(&b.summary.created_at_ms)
                        .then_with(|| a.summary.id.cmp(&b.summary.id))
                });
            }
        }
        Ok(rows)
    }

    pub async fn load_queued_in_queue_async(
        &self,
        queue_id: &str,
    ) -> Result<Vec<PersistedDownload>, CoreError> {
        let qid = queue_id.to_string();
        let mut rows = self
            .actor
            .read_async(move |conn| load_queued_in_queue_on_conn(conn, &qid))
            .await?;
        if let Ok(g) = self.ephemeral.lock()
            && !g.downloads.is_empty()
        {
            let eph: Vec<PersistedDownload> = g
                .downloads
                .values()
                .filter(|r| {
                    r.summary.queue_id == queue_id && r.summary.state == DownloadState::Queued
                })
                .cloned()
                .collect();
            if !eph.is_empty() {
                rows.extend(eph);
                rows.sort_by(|a, b| {
                    a.summary
                        .created_at_ms
                        .cmp(&b.summary.created_at_ms)
                        .then_with(|| a.summary.id.cmp(&b.summary.id))
                });
            }
        }
        Ok(rows)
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

    /// Detaches `part_path` and segment spans from `prior_id` when another download adopts its
    /// `.zingpart` via `ConflictPolicy::ResumeExisting`, preventing dual concurrent writers.
    pub async fn detach_part_path_async(&self, prior_id: Uuid) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && let Some(rec) = g.downloads.get_mut(&prior_id)
        {
            rec.part_path.clear();
            rec.summary.downloaded_bytes = 0;
            g.segments.remove(&prior_id);
            return Ok(());
        }
        self.actor
            .write_async(move |conn| {
                let id_str = prior_id.to_string();
                let tx = conn.transaction()?;
                tx.execute(
                    "UPDATE downloads SET part_path = '', downloaded_bytes = 0 WHERE id = ?1",
                    params![&id_str],
                )?;
                tx.execute("DELETE FROM segments WHERE download_id = ?1", params![&id_str])?;
                tx.commit()?;
                Ok(())
            })
            .await
    }

    /// Returns `true` if any existing non-completed download (persistent or ephemeral) owns `part_path`,
    /// excluding `exclude_id`, so `ConflictPolicy::Overwrite` cannot truncate another download's `.zingpart`.
    pub async fn has_non_completed_by_part_path_async(
        &self,
        part_path: String,
        exclude_id: Uuid,
    ) -> Result<bool, CoreError> {
        if let Ok(g) = self.ephemeral.lock()
            && g.downloads.values().any(|r| {
                r.summary.id != exclude_id
                    && r.part_path == part_path
                    && r.summary.state != DownloadState::Completed
            })
        {
            return Ok(true);
        }
        self.actor
            .read_async(move |conn| {
                let found: Option<i32> = conn
                    .query_row(
                        "SELECT 1 FROM downloads WHERE part_path = ?1 AND id != ?2 AND state != 'completed' LIMIT 1",
                        params![part_path, exclude_id.to_string()],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(found.is_some())
            })
            .await
    }

    /// Loads persisted byte-range segments for a download ordered by `seg_index`.
    pub fn load_segments(&self, id: Uuid) -> Result<Vec<SegmentSpan>, CoreError> {
        if let Ok(g) = self.ephemeral.lock()
            && g.downloads.contains_key(&id)
        {
            return Ok(g.segments.get(&id).cloned().unwrap_or_default());
        }
        self.actor
            .read_sync(move |conn| load_segments_on_conn(conn, id))
    }

    pub async fn load_segments_async(&self, id: Uuid) -> Result<Vec<SegmentSpan>, CoreError> {
        if let Ok(g) = self.ephemeral.lock()
            && g.downloads.contains_key(&id)
        {
            return Ok(g.segments.get(&id).cloned().unwrap_or_default());
        }
        self.actor
            .read_async(move |conn| load_segments_on_conn(conn, id))
            .await
    }

    /// Deletes a download and cascades to its segments.
    pub fn delete_download(&self, id: Uuid) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.remove(&id).is_some()
        {
            g.segments.remove(&id);
            g.torrents.remove(&id);
            return Ok(());
        }
        self.actor.write_sync(move |conn| {
            conn.execute("DELETE FROM downloads WHERE id = ?1", params![id.to_string()])?;
            Ok(())
        })
    }

    pub async fn delete_download_async(&self, id: Uuid) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.remove(&id).is_some()
        {
            g.segments.remove(&id);
            g.torrents.remove(&id);
            return Ok(());
        }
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
            let tx = conn.transaction()?;
            tx.execute("DELETE FROM scheduled_downloads WHERE queue_id = ?1", params![id])?;
            tx.execute("DELETE FROM queues WHERE id = ?1", params![id])?;
            tx.commit()?;
            Ok(())
        })
    }

    pub async fn delete_queue_async(&self, id: String) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| {
                let tx = conn.transaction()?;
                tx.execute("DELETE FROM scheduled_downloads WHERE queue_id = ?1", params![id])?;
                tx.execute("DELETE FROM queues WHERE id = ?1", params![id])?;
                tx.commit()?;
                Ok(())
            })
            .await
    }

    // --- Scheduled Downloads CRUD ---

    pub fn insert_scheduled_download(&self, item: &ScheduledDownload) -> Result<(), CoreError> {
        let item = item.clone();
        self.actor
            .write_sync(move |conn| insert_scheduled_download_on_conn(conn, &item))
    }

    pub async fn insert_scheduled_download_async(
        &self,
        item: ScheduledDownload,
    ) -> Result<(), CoreError> {
        self.actor
            .write_async(move |conn| insert_scheduled_download_on_conn(conn, &item))
            .await
    }

    pub fn list_scheduled_downloads(
        &self,
        queue_id: Option<&str>,
    ) -> Result<Vec<ScheduledDownload>, CoreError> {
        let queue_id = queue_id.map(str::to_string);
        self.actor
            .read_sync(move |conn| list_scheduled_downloads_on_conn(conn, queue_id.as_deref()))
    }

    pub async fn list_scheduled_downloads_async(
        &self,
        queue_id: Option<String>,
    ) -> Result<Vec<ScheduledDownload>, CoreError> {
        self.actor
            .read_async(move |conn| list_scheduled_downloads_on_conn(conn, queue_id.as_deref()))
            .await
    }

    pub async fn get_scheduled_download_async(
        &self,
        id: String,
    ) -> Result<Option<ScheduledDownload>, CoreError> {
        self.actor
            .read_async(move |conn| get_scheduled_download_on_conn(conn, &id))
            .await
    }

    pub async fn list_due_scheduled_downloads_async(
        &self,
        now_ms: i64,
    ) -> Result<Vec<ScheduledDownload>, CoreError> {
        self.actor
            .read_async(move |conn| list_due_scheduled_downloads_on_conn(conn, now_ms))
            .await
    }

    pub async fn next_pending_scheduled_download_ms_async(&self) -> Result<Option<i64>, CoreError> {
        self.actor
            .read_async(next_pending_scheduled_download_ms_on_conn)
            .await
    }

    pub async fn mark_scheduled_download_triggered_async(
        &self,
        id: String,
        download_id: String,
        triggered_at_ms: i64,
    ) -> Result<bool, CoreError> {
        self.actor
            .write_async(move |conn| {
                let changed = conn.execute(
                    "UPDATE scheduled_downloads
                     SET status = 'triggered', download_id = ?2, error_message = NULL, triggered_at_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![id, download_id, triggered_at_ms],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    pub async fn mark_scheduled_download_failed_async(
        &self,
        id: String,
        error_message: String,
        triggered_at_ms: i64,
    ) -> Result<bool, CoreError> {
        self.actor
            .write_async(move |conn| {
                let changed = conn.execute(
                    "UPDATE scheduled_downloads
                     SET status = 'failed', error_message = ?2, triggered_at_ms = ?3
                     WHERE id = ?1 AND status = 'pending'",
                    params![id, error_message, triggered_at_ms],
                )?;
                Ok(changed > 0)
            })
            .await
    }

    pub async fn delete_scheduled_download_async(&self, id: String) -> Result<bool, CoreError> {
        self.actor
            .write_async(move |conn| {
                let changed =
                    conn.execute("DELETE FROM scheduled_downloads WHERE id = ?1", params![id])?;
                Ok(changed > 0)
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

    // --- BitTorrent Metadata & Seeding State CRUD ---

    /// Atomically persists `torrents` and `torrent_files` metadata inside a single transaction.
    /// When `downloads.ephemeral_session != 0`, `magnet_uri` and `torrent_file_path` are cleared
    /// and `info_hash` is redacted to `"ephemeral"`.
    pub fn upsert_torrent_metadata(
        &self,
        download_id: Uuid,
        info: &PersistedTorrent,
    ) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            g.torrents
                .insert(download_id, sanitize_ephemeral_torrent(info));
            return Ok(());
        }
        let info = info.clone();
        self.actor
            .write_sync(move |conn| upsert_torrent_metadata_on_conn(conn, download_id, &info))
    }

    pub async fn upsert_torrent_metadata_async(
        &self,
        download_id: Uuid,
        info: PersistedTorrent,
    ) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            g.torrents
                .insert(download_id, sanitize_ephemeral_torrent(&info));
            return Ok(());
        }
        self.actor
            .write_async(move |conn| upsert_torrent_metadata_on_conn(conn, download_id, &info))
            .await
    }

    pub fn load_torrent_metadata(
        &self,
        download_id: Uuid,
    ) -> Result<Option<PersistedTorrent>, CoreError> {
        if let Ok(g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            return Ok(g.torrents.get(&download_id).cloned());
        }
        self.actor
            .read_sync(move |conn| load_torrent_metadata_on_conn(conn, download_id))
    }

    pub async fn load_torrent_metadata_async(
        &self,
        download_id: Uuid,
    ) -> Result<Option<PersistedTorrent>, CoreError> {
        if let Ok(g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            return Ok(g.torrents.get(&download_id).cloned());
        }
        self.actor
            .read_async(move |conn| load_torrent_metadata_on_conn(conn, download_id))
            .await
    }

    pub fn update_torrent_file_selection(
        &self,
        download_id: Uuid,
        selected_indices: &[u32],
    ) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            let Some(meta) = g.torrents.get_mut(&download_id) else {
                return Err(CoreError::NotFound(download_id));
            };
            let sel_set: std::collections::HashSet<u32> =
                selected_indices.iter().copied().collect();
            for f in &mut meta.files {
                f.selected = sel_set.contains(&f.file_index);
            }
            let selected_count = meta.files.iter().filter(|f| f.selected).count();
            meta.selected_files_only = !meta.files.is_empty() && selected_count < meta.files.len();
            return Ok(());
        }
        let indices = selected_indices.to_vec();
        self.actor
            .write_sync(move |conn| update_torrent_file_selection_on_conn(conn, download_id, &indices))
    }

    pub async fn update_torrent_file_selection_async(
        &self,
        download_id: Uuid,
        selected_indices: &[u32],
    ) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            let Some(meta) = g.torrents.get_mut(&download_id) else {
                return Err(CoreError::NotFound(download_id));
            };
            let sel_set: std::collections::HashSet<u32> =
                selected_indices.iter().copied().collect();
            for f in &mut meta.files {
                f.selected = sel_set.contains(&f.file_index);
            }
            let selected_count = meta.files.iter().filter(|f| f.selected).count();
            meta.selected_files_only = !meta.files.is_empty() && selected_count < meta.files.len();
            return Ok(());
        }
        let indices = selected_indices.to_vec();
        self.actor
            .write_async(move |conn| update_torrent_file_selection_on_conn(conn, download_id, &indices))
            .await
    }

    /// Persists per-file byte progress (`torrent_files.downloaded_bytes`) during checkpoints,
    /// pauses, and completion (kept strictly in RAM when `ephemeral_session == true`).
    pub async fn update_torrent_file_progress_async(
        &self,
        download_id: Uuid,
        file_progress: Vec<u64>,
    ) -> Result<(), CoreError> {
        if file_progress.is_empty() {
            return Ok(());
        }
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            if let Some(meta) = g.torrents.get_mut(&download_id) {
                for f in &mut meta.files {
                    if let Some(&done) = file_progress.get(f.file_index as usize) {
                        f.downloaded_bytes = done.min(f.length_bytes);
                    }
                }
            }
            return Ok(());
        }
        self.actor
            .write_async(move |conn| {
                update_torrent_file_progress_on_conn(conn, download_id, &file_progress)
            })
            .await
    }

    pub fn update_torrent_seeding_state(
        &self,
        download_id: Uuid,
        seeding_active: bool,
        uploaded_bytes: u64,
        seeding_elapsed_ms: i64,
        seeding_policy: Option<SeedingPolicy>,
    ) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            let Some(meta) = g.torrents.get_mut(&download_id) else {
                return Err(CoreError::NotFound(download_id));
            };
            meta.seeding_active = seeding_active;
            meta.uploaded_bytes = uploaded_bytes;
            meta.seeding_elapsed_ms = seeding_elapsed_ms;
            if let Some(policy) = seeding_policy {
                meta.seeding_policy = policy;
            }
            return Ok(());
        }
        self.actor.write_sync(move |conn| {
            update_torrent_seeding_state_on_conn(
                conn,
                download_id,
                seeding_active,
                uploaded_bytes,
                seeding_elapsed_ms,
                seeding_policy,
            )
        })
    }

    pub async fn update_torrent_seeding_state_async(
        &self,
        download_id: Uuid,
        seeding_active: bool,
        uploaded_bytes: u64,
        seeding_elapsed_ms: i64,
        seeding_policy: Option<SeedingPolicy>,
    ) -> Result<(), CoreError> {
        if let Ok(mut g) = self.ephemeral.lock()
            && g.downloads.contains_key(&download_id)
        {
            let Some(meta) = g.torrents.get_mut(&download_id) else {
                return Err(CoreError::NotFound(download_id));
            };
            meta.seeding_active = seeding_active;
            meta.uploaded_bytes = uploaded_bytes;
            meta.seeding_elapsed_ms = seeding_elapsed_ms;
            if let Some(policy) = seeding_policy {
                meta.seeding_policy = policy;
            }
            return Ok(());
        }
        self.actor
            .write_async(move |conn| {
                update_torrent_seeding_state_on_conn(
                    conn,
                    download_id,
                    seeding_active,
                    uploaded_bytes,
                    seeding_elapsed_ms,
                    seeding_policy,
                )
            })
            .await
    }

    pub fn find_duplicate_torrent_by_info_hash(
        &self,
        info_hash: &str,
    ) -> Result<Option<Uuid>, CoreError> {
        let hash = info_hash.to_string();
        self.actor
            .read_sync(move |conn| find_duplicate_torrent_by_info_hash_on_conn(conn, &hash))
    }

    pub async fn find_duplicate_torrent_by_info_hash_async(
        &self,
        info_hash: &str,
    ) -> Result<Option<Uuid>, CoreError> {
        let hash = info_hash.to_string();
        self.actor
            .read_async(move |conn| find_duplicate_torrent_by_info_hash_on_conn(conn, &hash))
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
    let _ = write_download_on_conn(conn, rec, false)?;
    Ok(())
}

fn write_download_on_conn(
    conn: &Connection,
    rec: &PersistedDownload,
    only_if_exists: bool,
) -> Result<bool, CoreError> {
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

    if only_if_exists {
        let mut stmt = conn.prepare_cached(
            "
            UPDATE downloads SET
                url = ?2,
                source_page_url = ?3,
                filename = ?4,
                save_dir = ?5,
                part_path = ?6,
                category = ?7,
                queue_id = ?8,
                state = ?9,
                total_bytes = ?10,
                downloaded_bytes = ?11,
                resumable = ?12,
                max_connections = ?13,
                speed_limit_bps = ?14,
                source_kind = ?15,
                etag = ?16,
                last_modified = ?17,
                expected_checksum_json = ?18,
                error_json = ?19,
                headers_json = ?20,
                cookies_json = ?21,
                link_refresh_armed = ?22,
                completed_at_ms = ?23,
                proxy_blob = ?24,
                ftp_mode = ?25,
                conflict_policy = ?26,
                explicit_save_dir = ?27,
                headers_blob = ?28,
                cookies_blob = ?29,
                ephemeral_session = ?30,
                explicit_category = ?31,
                media_selection_json = ?32
            WHERE id = ?1
            ",
        )?;
        let rows = stmt.execute(params![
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
        return Ok(rows > 0);
    }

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
    Ok(true)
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

/// Scrubs any embedded `http://`/`https://`/`ftp://`/`ftps://`/`magnet:`/`torrent://` URIs
/// (including query tokens) from error diagnostics for Incognito (`ephemeral_session`) items.
pub(crate) fn scrub_urls_for_ephemeral(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut rest = msg;
    while let Some(pos) = rest.find("://") {
        // Walk backwards over ASCII scheme chars before `://`.
        let before = &rest[..pos];
        let scheme_start = before
            .char_indices()
            .rfind(|&(_, c)| !c.is_ascii_alphanumeric() && c != '+' && c != '-' && c != '.')
            .map(|(idx, c)| idx + c.len_utf8())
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
            "http" | "https" | "ftp" | "ftps" | "torrent"
        ) {
            out.push_str(&before[..scheme_start]);
            out.push_str("ephemeral://redacted");
        } else {
            out.push_str(&rest[..pos + 3 + token_end]);
        }
        rest = &after[token_end..];
    }
    out.push_str(rest);
    if out.contains("magnet:?") {
        let mut scrubbed = String::with_capacity(out.len());
        let mut rem = out.as_str();
        while let Some(pos) = rem.find("magnet:?") {
            scrubbed.push_str(&rem[..pos]);
            scrubbed.push_str("ephemeral://redacted");
            let after = &rem[pos + 8..];
            let end = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, ')' | ']' | '}' | '"' | '\'' | '<' | '>' | ',')
                })
                .unwrap_or(after.len());
            rem = &after[end..];
        }
        scrubbed.push_str(rem);
        return scrubbed;
    }
    out
}

pub(crate) fn redact_error_for_ephemeral(err: &DownloadErrorInfo) -> DownloadErrorInfo {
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
    let _ = update_download_state_on_conn_checked(conn, id, state, error, completed_at_ms)?;
    Ok(())
}

fn update_download_state_on_conn_checked(
    conn: &Connection,
    id: Uuid,
    state: DownloadState,
    error: Option<&DownloadErrorInfo>,
    completed_at_ms: Option<i64>,
) -> Result<bool, CoreError> {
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
    let rows = stmt.execute(params![id_str, state_str, error_json, completed_at_ms])?;
    Ok(rows > 0)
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
        let is_dense_from_zero = spans
            .iter()
            .enumerate()
            .all(|(i, s)| s.index as usize == i);
        if is_dense_from_zero {
            let mut del_stale = tx.prepare_cached(
                "DELETE FROM segments WHERE download_id = ?1 AND (seg_index < 0 OR seg_index >= ?2)",
            )?;
            del_stale.execute(params![id_str, spans.len() as i64])?;
        } else {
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

fn escape_sql_like_needle(needle: &str) -> String {
    let mut out = String::with_capacity(needle.len() + 4);
    for ch in needle.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn query_download_summaries_on_conn(
    conn: &Connection,
    filter_state: Option<&str>,
    category: Option<&str>,
    queue_id: Option<&str>,
    search_lower: Option<&str>,
    cursor_id: Option<&str>,
    eph_cursor_key: Option<(i64, String)>,
    sql_limit: Option<usize>,
) -> Result<(Vec<DownloadSummary>, bool), CoreError> {
    use rusqlite::types::Value as SqlVal;

    let cursor_key: Option<(i64, String)> = if let Some(ek) = eph_cursor_key {
        Some(ek)
    } else if let Some(cid) = cursor_id {
        let ts: Option<i64> = conn
            .query_row(
                "SELECT created_at_ms FROM downloads WHERE id = ?1",
                params![cid],
                |r| r.get(0),
            )
            .optional()?;
        match ts {
            Some(ts) => Some((ts, cid.to_string())),
            None => return Ok((Vec::new(), true)),
        }
    } else {
        None
    };

    let mut sql = String::from(
        "SELECT
            d.id, d.url, d.source_page_url, d.filename, d.save_dir,
            d.category, d.queue_id, d.state, d.total_bytes, d.downloaded_bytes,
            d.resumable, d.max_connections, d.speed_limit_bps, d.source_kind,
            d.etag, d.last_modified, d.expected_checksum_json, d.error_json,
            d.link_refresh_armed, d.created_at_ms, d.completed_at_ms,
            t.info_hash, t.seeding_policy_json, t.seeding_active,
            t.uploaded_bytes, t.piece_count, t.private_torrent
        FROM downloads d
        LEFT JOIN torrents t ON t.download_id = d.id",
    );

    let mut clauses: Vec<&'static str> = Vec::new();
    let mut bind_vals: Vec<SqlVal> = Vec::new();

    if let Some(st) = filter_state {
        clauses.push("d.state = ?");
        bind_vals.push(SqlVal::Text(st.to_string()));
    }
    if let Some(cat) = category {
        clauses.push("d.category = ?");
        bind_vals.push(SqlVal::Text(cat.to_string()));
    }
    if let Some(qid) = queue_id {
        clauses.push("d.queue_id = ?");
        bind_vals.push(SqlVal::Text(qid.to_string()));
    }
    if let Some(needle) = search_lower {
        let pat = format!("%{}%", escape_sql_like_needle(needle));
        clauses.push(
            "(LOWER(d.filename) LIKE ? ESCAPE '\\' OR LOWER(d.url) LIKE ? ESCAPE '\\' OR LOWER(d.save_dir) LIKE ? ESCAPE '\\')",
        );
        bind_vals.push(SqlVal::Text(pat.clone()));
        bind_vals.push(SqlVal::Text(pat.clone()));
        bind_vals.push(SqlVal::Text(pat));
    }
    if let Some((c_ts, c_id)) = cursor_key {
        clauses.push("(d.created_at_ms < ? OR (d.created_at_ms = ? AND d.id < ?))");
        bind_vals.push(SqlVal::Integer(c_ts));
        bind_vals.push(SqlVal::Integer(c_ts));
        bind_vals.push(SqlVal::Text(c_id));
    }

    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    sql.push_str(" ORDER BY d.created_at_ms DESC, d.id DESC");
    if let Some(lim) = sql_limit {
        sql.push_str(" LIMIT ?");
        bind_vals.push(SqlVal::Integer(lim as i64));
    }

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(bind_vals), row_to_download_summary)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((rows, false))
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
    let raw_rows = stmt
        .query_map(params![id.to_string()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(raw_rows.len());
    for (index, start_byte, current_byte, end_byte) in raw_rows {
        if index < 0
            || start_byte < 0
            || current_byte < 0
            || end_byte < 0
            || current_byte < start_byte
            || current_byte > end_byte
        {
            return Err(CoreError::Internal(format!(
                "corrupt segment bounds in SQLite for {id}: idx={index}, start={start_byte}, cur={current_byte}, end={end_byte}"
            )));
        }
        let start = start_byte as u64;
        let current = current_byte as u64;
        let end = end_byte as u64;
        let idx = u32::try_from(index).map_err(|_| {
            CoreError::Internal(format!("segment index {index} out of u32 range for {id}"))
        })?;
        out.push(SegmentSpan {
            index: idx,
            start_byte: start,
            end_byte: end,
            downloaded_bytes: current.saturating_sub(start),
            active: false,
        });
    }
    Ok(out)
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

fn scheduled_download_status_to_str(status: ScheduledDownloadStatus) -> &'static str {
    match status {
        ScheduledDownloadStatus::Pending => "pending",
        ScheduledDownloadStatus::Triggered => "triggered",
        ScheduledDownloadStatus::Failed => "failed",
    }
}

fn scheduled_download_status_from_str(s: &str) -> ScheduledDownloadStatus {
    match s {
        "triggered" => ScheduledDownloadStatus::Triggered,
        "failed" => ScheduledDownloadStatus::Failed,
        _ => ScheduledDownloadStatus::Pending,
    }
}

fn row_to_scheduled_download(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduledDownload> {
    let status_str: String = row.get(5)?;
    let speed_limit_i64: Option<i64> = row.get(4)?;
    Ok(ScheduledDownload {
        id: row.get(0)?,
        queue_id: row.get(1)?,
        url: row.get(2)?,
        scheduled_at_ms: row.get(3)?,
        speed_limit_bps: speed_limit_i64.and_then(|v| u64::try_from(v).ok()),
        status: scheduled_download_status_from_str(&status_str),
        download_id: row.get(6)?,
        error_message: row.get(7)?,
        created_at_ms: row.get(8)?,
        triggered_at_ms: row.get(9)?,
    })
}

fn insert_scheduled_download_on_conn(
    conn: &Connection,
    item: &ScheduledDownload,
) -> Result<(), CoreError> {
    let speed_i64: Option<i64> = item
        .speed_limit_bps
        .map(|v| i64::try_from(v).unwrap_or(i64::MAX));
    conn.execute(
        "INSERT INTO scheduled_downloads (
            id, queue_id, url, scheduled_at_ms, speed_limit_bps, status,
            download_id, error_message, created_at_ms, triggered_at_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            item.id,
            item.queue_id,
            item.url,
            item.scheduled_at_ms,
            speed_i64,
            scheduled_download_status_to_str(item.status),
            item.download_id,
            item.error_message,
            item.created_at_ms,
            item.triggered_at_ms,
        ],
    )?;
    Ok(())
}

fn list_scheduled_downloads_on_conn(
    conn: &Connection,
    queue_id: Option<&str>,
) -> Result<Vec<ScheduledDownload>, CoreError> {
    if let Some(qid) = queue_id {
        let mut stmt = conn.prepare_cached(
            "SELECT id, queue_id, url, scheduled_at_ms, speed_limit_bps, status,
                    download_id, error_message, created_at_ms, triggered_at_ms
             FROM scheduled_downloads
             WHERE queue_id = ?1
             ORDER BY scheduled_at_ms ASC, created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map(params![qid], row_to_scheduled_download)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    } else {
        let mut stmt = conn.prepare_cached(
            "SELECT id, queue_id, url, scheduled_at_ms, speed_limit_bps, status,
                    download_id, error_message, created_at_ms, triggered_at_ms
             FROM scheduled_downloads
             ORDER BY scheduled_at_ms ASC, created_at_ms ASC",
        )?;
        let rows = stmt
            .query_map([], row_to_scheduled_download)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

fn get_scheduled_download_on_conn(
    conn: &Connection,
    id: &str,
) -> Result<Option<ScheduledDownload>, CoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, queue_id, url, scheduled_at_ms, speed_limit_bps, status,
                download_id, error_message, created_at_ms, triggered_at_ms
         FROM scheduled_downloads
         WHERE id = ?1",
    )?;
    let row = stmt
        .query_row(params![id], row_to_scheduled_download)
        .optional()?;
    Ok(row)
}

fn list_due_scheduled_downloads_on_conn(
    conn: &Connection,
    now_ms: i64,
) -> Result<Vec<ScheduledDownload>, CoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, queue_id, url, scheduled_at_ms, speed_limit_bps, status,
                download_id, error_message, created_at_ms, triggered_at_ms
         FROM scheduled_downloads
         WHERE status = 'pending' AND scheduled_at_ms <= ?1
         ORDER BY scheduled_at_ms ASC, created_at_ms ASC",
    )?;
    let rows = stmt
        .query_map(params![now_ms], row_to_scheduled_download)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn next_pending_scheduled_download_ms_on_conn(conn: &Connection) -> Result<Option<i64>, CoreError> {
    let next: Option<i64> = conn.query_row(
        "SELECT MIN(scheduled_at_ms) FROM scheduled_downloads WHERE status = 'pending'",
        [],
        |r| r.get(0),
    )?;
    Ok(next)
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
    let downloaded_u64 = downloaded_bytes.max(0) as u64;
    let torrent = parse_torrent_summary_meta(row, 21, downloaded_u64)?;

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
        downloaded_bytes: downloaded_u64,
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
        ephemeral_session: false,
        torrent,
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
                let parsed = match serde_json::from_slice(&plain) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(download_id = %id, "corrupt decrypted headers_blob JSON; falling back to empty headers: {e}");
                        HashMap::new()
                    }
                };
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
                let parsed = match serde_json::from_slice(&plain) {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(download_id = %id, "corrupt decrypted cookies_blob JSON; falling back to empty cookies: {e}");
                        Vec::new()
                    }
                };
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
                let parsed = match serde_json::from_slice::<ProxyConfig>(&plain) {
                    Ok(cfg) => Some(cfg),
                    Err(e) => {
                        tracing::warn!(download_id = %id, "corrupt decrypted proxy_blob JSON; falling back to default proxy: {e}");
                        None
                    }
                };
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

    let downloaded_u64 = downloaded_bytes.max(0) as u64;
    let torrent = parse_torrent_summary_meta(row, 33, downloaded_u64)?;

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
            downloaded_bytes: downloaded_u64,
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
            ephemeral_session: ephemeral_session != 0,
            torrent,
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
        SourceKind::Torrent => "torrent",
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
        "torrent" => Ok(SourceKind::Torrent),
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

fn parse_torrent_summary_meta(
    row: &rusqlite::Row<'_>,
    start_col: usize,
    downloaded_bytes: u64,
) -> rusqlite::Result<Option<TorrentSummaryMeta>> {
    let Some(info_hash) = row.get::<_, Option<String>>(start_col)? else {
        return Ok(None);
    };
    let policy_json: Option<String> = row.get(start_col + 1)?;
    let seeding_policy = match policy_json {
        Some(raw) => serde_json::from_str::<SeedingPolicy>(&raw).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                start_col + 1,
                rusqlite::types::Type::Text,
                Box::new(e),
            )
        })?,
        None => SeedingPolicy::default(),
    };
    let seeding = row.get::<_, Option<i32>>(start_col + 2)?.unwrap_or(0) != 0;
    let uploaded_bytes = row
        .get::<_, Option<i64>>(start_col + 3)?
        .unwrap_or(0)
        .max(0) as u64;
    let piece_count = row
        .get::<_, Option<i64>>(start_col + 4)?
        .unwrap_or(0)
        .max(0) as u32;
    let private_torrent = row.get::<_, Option<i32>>(start_col + 5)?.unwrap_or(0) != 0;
    let ratio_percent = if downloaded_bytes > 0 {
        ((u128::from(uploaded_bytes) * 100) / u128::from(downloaded_bytes))
            .min(u128::from(u32::MAX)) as u32
    } else {
        0
    };
    Ok(Some(TorrentSummaryMeta {
        info_hash,
        seeding,
        uploaded_bytes,
        upload_bps: 0,
        ratio_percent,
        peers: 0,
        seeds: 0,
        piece_count,
        pieces_completed: 0,
        seeding_policy,
        private_torrent,
    }))
}

fn upsert_torrent_metadata_on_conn(
    conn: &mut Connection,
    download_id: Uuid,
    info: &PersistedTorrent,
) -> Result<(), CoreError> {
    let id_str = download_id.to_string();
    let is_ephemeral: bool = conn
        .query_row(
            "SELECT ephemeral_session FROM downloads WHERE id = ?1",
            params![&id_str],
            |row| row.get::<_, i32>(0),
        )
        .optional()?
        .ok_or(CoreError::NotFound(download_id))?
        != 0;

    let (info_hash, magnet_uri, torrent_file_path) = if is_ephemeral {
        ("ephemeral".to_string(), None, None)
    } else {
        (
            info.info_hash.clone(),
            info.magnet_uri.clone(),
            info.torrent_file_path.clone(),
        )
    };
    let policy_json = serde_json::to_string(&info.seeding_policy)
        .map_err(|e| CoreError::Internal(e.to_string()))?;

    let tx = conn.transaction()?;
    tx.execute(
        "INSERT INTO torrents (
            download_id, info_hash, magnet_uri, torrent_file_path,
            seeding_policy_json, seeding_active, uploaded_bytes, seeding_elapsed_ms,
            selected_files_only, sequential, piece_count, piece_length, private_torrent
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
        ON CONFLICT(download_id) DO UPDATE SET
            info_hash = excluded.info_hash,
            magnet_uri = excluded.magnet_uri,
            torrent_file_path = excluded.torrent_file_path,
            seeding_policy_json = excluded.seeding_policy_json,
            seeding_active = excluded.seeding_active,
            uploaded_bytes = excluded.uploaded_bytes,
            seeding_elapsed_ms = excluded.seeding_elapsed_ms,
            selected_files_only = excluded.selected_files_only,
            sequential = excluded.sequential,
            piece_count = excluded.piece_count,
            piece_length = excluded.piece_length,
            private_torrent = excluded.private_torrent",
        params![
            &id_str,
            info_hash,
            magnet_uri,
            torrent_file_path,
            policy_json,
            i32::from(info.seeding_active),
            info.uploaded_bytes as i64,
            info.seeding_elapsed_ms,
            i32::from(info.selected_files_only),
            i32::from(info.sequential),
            i64::from(info.piece_count),
            info.piece_length as i64,
            i32::from(info.private_torrent),
        ],
    )?;

    tx.execute(
        "DELETE FROM torrent_files WHERE download_id = ?1",
        params![&id_str],
    )?;
    if !info.files.is_empty() {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO torrent_files (
                download_id, file_index, rel_path, length_bytes,
                downloaded_bytes, selected, priority
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for file in &info.files {
            stmt.execute(params![
                &id_str,
                i64::from(file.file_index),
                &file.rel_path,
                file.length_bytes as i64,
                file.downloaded_bytes as i64,
                i32::from(file.selected),
                i64::from(file.priority),
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn load_torrent_metadata_on_conn(
    conn: &Connection,
    download_id: Uuid,
) -> Result<Option<PersistedTorrent>, CoreError> {
    let id_str = download_id.to_string();
    let row = conn
        .query_row(
            "SELECT
                info_hash, magnet_uri, torrent_file_path, seeding_policy_json,
                seeding_active, uploaded_bytes, seeding_elapsed_ms,
                selected_files_only, sequential, piece_count, piece_length, private_torrent
            FROM torrents
            WHERE download_id = ?1",
            params![&id_str],
            |r| {
                let policy_raw: String = r.get(3)?;
                let seeding_policy =
                    serde_json::from_str::<SeedingPolicy>(&policy_raw).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    seeding_policy,
                    r.get::<_, i32>(4)? != 0,
                    r.get::<_, i64>(5)?.max(0) as u64,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i32>(7)? != 0,
                    r.get::<_, i32>(8)? != 0,
                    r.get::<_, i64>(9)?.max(0) as u32,
                    r.get::<_, i64>(10)?.max(0) as u64,
                    r.get::<_, i32>(11)? != 0,
                ))
            },
        )
        .optional()?;

    let Some((
        info_hash,
        magnet_uri,
        torrent_file_path,
        seeding_policy,
        seeding_active,
        uploaded_bytes,
        seeding_elapsed_ms,
        selected_files_only,
        sequential,
        piece_count,
        piece_length,
        private_torrent,
    )) = row
    else {
        return Ok(None);
    };

    let mut stmt = conn.prepare_cached(
        "SELECT file_index, rel_path, length_bytes, downloaded_bytes, selected, priority
         FROM torrent_files
         WHERE download_id = ?1
         ORDER BY file_index ASC",
    )?;
    let files = stmt
        .query_map(params![&id_str], |r| {
            Ok(PersistedTorrentFile {
                file_index: r.get::<_, i64>(0)?.max(0) as u32,
                rel_path: r.get(1)?,
                length_bytes: r.get::<_, i64>(2)?.max(0) as u64,
                downloaded_bytes: r.get::<_, i64>(3)?.max(0) as u64,
                selected: r.get::<_, i32>(4)? != 0,
                priority: r.get::<_, i64>(5)?.clamp(0, 255) as u8,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(Some(PersistedTorrent {
        download_id,
        info_hash,
        magnet_uri,
        torrent_file_path,
        seeding_policy,
        seeding_active,
        uploaded_bytes,
        seeding_elapsed_ms,
        selected_files_only,
        sequential,
        piece_count,
        piece_length,
        private_torrent,
        files,
    }))
}

fn update_torrent_file_selection_on_conn(
    conn: &mut Connection,
    download_id: Uuid,
    selected_indices: &[u32],
) -> Result<(), CoreError> {
    let id_str = download_id.to_string();
    let tx = conn.transaction()?;
    let exists: Option<i32> = tx
        .query_row(
            "SELECT 1 FROM torrents WHERE download_id = ?1",
            params![&id_str],
            |r| r.get(0),
        )
        .optional()?;
    if exists.is_none() {
        return Err(CoreError::NotFound(download_id));
    }

    tx.execute(
        "UPDATE torrent_files SET selected = 0 WHERE download_id = ?1",
        params![&id_str],
    )?;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE torrent_files SET selected = 1 WHERE download_id = ?1 AND file_index = ?2",
        )?;
        for &idx in selected_indices {
            stmt.execute(params![&id_str, i64::from(idx)])?;
        }
    }

    let (total_files, selected_files): (i64, i64) = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN selected != 0 THEN 1 ELSE 0 END), 0)
         FROM torrent_files WHERE download_id = ?1",
        params![&id_str],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let selected_files_only = total_files > 0 && selected_files < total_files;
    tx.execute(
        "UPDATE torrents SET selected_files_only = ?2 WHERE download_id = ?1",
        params![&id_str, i32::from(selected_files_only)],
    )?;

    tx.commit()?;
    Ok(())
}

fn update_torrent_file_progress_on_conn(
    conn: &mut Connection,
    download_id: Uuid,
    file_progress: &[u64],
) -> Result<(), CoreError> {
    let id_str = download_id.to_string();
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "UPDATE torrent_files
             SET downloaded_bytes = MIN(length_bytes, MAX(0, ?3))
             WHERE download_id = ?1 AND file_index = ?2",
        )?;
        for (idx, &done) in file_progress.iter().enumerate() {
            let clamped = i64::try_from(done).unwrap_or(i64::MAX);
            stmt.execute(params![&id_str, idx as i64, clamped])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn update_torrent_seeding_state_on_conn(
    conn: &Connection,
    download_id: Uuid,
    seeding_active: bool,
    uploaded_bytes: u64,
    seeding_elapsed_ms: i64,
    seeding_policy: Option<SeedingPolicy>,
) -> Result<(), CoreError> {
    let id_str = download_id.to_string();
    let changed = if let Some(policy) = seeding_policy {
        let policy_json =
            serde_json::to_string(&policy).map_err(|e| CoreError::Internal(e.to_string()))?;
        conn.execute(
            "UPDATE torrents
             SET seeding_active = ?2,
                 uploaded_bytes = ?3,
                 seeding_elapsed_ms = ?4,
                 seeding_policy_json = ?5
             WHERE download_id = ?1",
            params![
                &id_str,
                i32::from(seeding_active),
                uploaded_bytes as i64,
                seeding_elapsed_ms,
                policy_json,
            ],
        )?
    } else {
        conn.execute(
            "UPDATE torrents
             SET seeding_active = ?2,
                 uploaded_bytes = ?3,
                 seeding_elapsed_ms = ?4
             WHERE download_id = ?1",
            params![
                &id_str,
                i32::from(seeding_active),
                uploaded_bytes as i64,
                seeding_elapsed_ms,
            ],
        )?
    };
    if changed == 0 {
        return Err(CoreError::NotFound(download_id));
    }
    Ok(())
}

fn find_duplicate_torrent_by_info_hash_on_conn(
    conn: &Connection,
    info_hash: &str,
) -> Result<Option<Uuid>, CoreError> {
    let trimmed = info_hash.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("ephemeral") {
        return Ok(None);
    }
    let id_str: Option<String> = conn
        .query_row(
            "SELECT t.download_id
             FROM torrents t
             INNER JOIN downloads d ON d.id = t.download_id
             WHERE LOWER(t.info_hash) = LOWER(?1) AND d.ephemeral_session = 0
             ORDER BY d.created_at_ms DESC
             LIMIT 1",
            params![trimmed],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id_str.and_then(|s| Uuid::parse_str(&s).ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn db_enables_incremental_auto_vacuum_upgrades_legacy_db_and_deletes_segments_on_complete()
    {
        let tmp = TempDir::new().unwrap();

        // 1. Pre-create a legacy auto_vacuum=NONE (0) database at user_version=3.
        let legacy_path = tmp.path().join("legacy.db");
        {
            let conn = Connection::open(&legacy_path).unwrap();
            conn.execute_batch(
                "
                PRAGMA auto_vacuum = NONE;
                CREATE TABLE dummy (id INTEGER PRIMARY KEY);
                PRAGMA user_version = 3;
                ",
            )
            .unwrap();
            let mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0)).unwrap();
            assert_eq!(mode, 0);
        }

        // Opening via StateDb upgrades auto_vacuum -> INCREMENTAL (2) and mmap_size -> 0.
        let db = StateDb::open_with_save_dir(&legacy_path, tmp.path()).unwrap();
        let (auto_vac, mmap_sz, user_ver): (i64, i64, i64) = db
            .actor
            .write_sync(|conn| {
                Ok((
                    conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?,
                    conn.query_row("PRAGMA mmap_size", [], |r| r.get(0))?,
                    conn.query_row("PRAGMA user_version", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(auto_vac, 2);
        assert_eq!(mmap_sz, 0);
        assert_eq!(user_ver, SCHEMA_VERSION);

        // 2. mark_download_completed_async deletes segments atomically in one transaction.
        let id = Uuid::now_v7();
        let rec = PersistedDownload {
            summary: DownloadSummary {
                id,
                url: "https://example.com/a.bin".to_string(),
                source_page_url: None,
                filename: "a.bin".to_string(),
                save_dir: tmp.path().to_string_lossy().into_owned(),
                category: CategoryKind::General,
                queue_id: "main".to_string(),
                state: DownloadState::Downloading,
                total_bytes: Some(1024),
                downloaded_bytes: 512,
                resumable: true,
                max_connections: 4,
                active_connections: 0,
                speed_bps: 0,
                speed_limit_bps: None,
                eta_seconds: None,
                source_kind: SourceKind::Http,
                etag: None,
                last_modified: None,
                expected_checksum: None,
                error: None,
                link_refresh_armed: false,
                ephemeral_session: false,
                created_at_ms: 1,
                completed_at_ms: None,
                torrent: None,
            },
            headers: HashMap::new(),
            cookies: Vec::new(),
            part_path: tmp.path().join("a.bin.zingpart").to_string_lossy().into_owned(),
            proxy: None,
            ftp_mode: FtpMode::Passive,
            conflict_policy: ConflictPolicy::AutoRename,
            explicit_save_dir: false,
            explicit_category: false,
            ephemeral_session: false,
            media_selection: None,
        };
        db.upsert_download_async(rec).await.unwrap();
        db.checkpoint_segments_async(
            id,
            512,
            vec![SegmentSpan {
                index: 0,
                start_byte: 0,
                downloaded_bytes: 512,
                end_byte: 1023,
                active: true,
            }],
        )
        .await
        .unwrap();

        db.mark_download_completed_async(id, Some(1024), 1024, 100)
            .await
            .unwrap();

        let seg_count: i64 = db
            .actor
            .read_sync(move |conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM segments WHERE download_id = ?1",
                    params![id.to_string()],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(seg_count, 0, "segments must be deleted on completion");
    }

    #[tokio::test]
    async fn checkpoint_prunes_non_dense_ghost_segments_and_loader_rejects_corrupt_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let db = StateDb::open_with_save_dir(&dir.path().join("state.db"), dir.path()).unwrap();
        let id = Uuid::now_v7();
        let rec = PersistedDownload {
            summary: DownloadSummary {
                id,
                url: "https://example.com/a.bin".to_string(),
                source_page_url: None,
                filename: "a.bin".to_string(),
                save_dir: dir.path().to_string_lossy().into_owned(),
                category: CategoryKind::General,
                queue_id: "main".to_string(),
                state: DownloadState::Paused,
                total_bytes: Some(4096),
                downloaded_bytes: 0,
                resumable: true,
                max_connections: 4,
                active_connections: 0,
                speed_bps: 0,
                eta_seconds: None,
                speed_limit_bps: None,
                source_kind: SourceKind::Http,
                etag: None,
                last_modified: None,
                expected_checksum: None,
                error: None,
                link_refresh_armed: false,
                created_at_ms: 1,
                completed_at_ms: None,
                ephemeral_session: false,
                torrent: None,
            },
            part_path: String::new(),
            headers: HashMap::new(),
            cookies: Vec::new(),
            proxy: None,
            ftp_mode: FtpMode::default(),
            conflict_policy: ConflictPolicy::AutoRename,
            explicit_save_dir: false,
            explicit_category: false,
            ephemeral_session: false,
            media_selection: None,
        };
        db.upsert_download_async(rec).await.unwrap();

        // Seed non-dense ghost segment indices [10, 11]
        db.checkpoint_segments_async(
            id,
            0,
            vec![
                SegmentSpan { index: 10, start_byte: 0, end_byte: 511, downloaded_bytes: 0, active: false },
                SegmentSpan { index: 11, start_byte: 512, end_byte: 1023, downloaded_bytes: 0, active: false },
            ],
        )
        .await
        .unwrap();

        // Checkpoint 4 dense segments [0..3]; ghost indices 10, 11 must be deleted!
        let dense: Vec<SegmentSpan> = (0u32..4)
            .map(|i| SegmentSpan {
                index: i,
                start_byte: u64::from(i) * 1024,
                end_byte: u64::from(i) * 1024 + 1023,
                downloaded_bytes: 0,
                active: false,
            })
            .collect();
        db.checkpoint_segments_async(id, 0, dense).await.unwrap();
        let loaded = db.load_segments_async(id).await.unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded.iter().map(|s| s.index).collect::<Vec<_>>(), vec![0, 1, 2, 3]);

        // Negative or inverted bounds must return Err instead of wrapping to u64::MAX / inflating end_byte
        db.actor
            .write_sync(move |conn| {
                conn.execute(
                    "UPDATE segments SET current_byte = -5 WHERE download_id = ?1 AND seg_index = 0",
                    params![id.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(db.load_segments_async(id).await.is_err());

        db.actor
            .write_sync(move |conn| {
                conn.execute(
                    "UPDATE segments SET current_byte = 9999 WHERE download_id = ?1 AND seg_index = 0",
                    params![id.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(db.load_segments_async(id).await.is_err());
    }

    #[test]
    fn scrub_urls_for_ephemeral_handles_multibyte_utf8_before_scheme() {
        let s1 = "下载失败：https://example.com/secret?t=1";
        assert_eq!(scrub_urls_for_ephemeral(s1), "下载失败：ephemeral://redacted");

        let s2 = "error—ftp://user:pass@host/a and 🦀http://127.0.0.1/x";
        assert_eq!(
            scrub_urls_for_ephemeral(s2),
            "error—ephemeral://redacted and 🦀ephemeral://redacted"
        );
    }
}
