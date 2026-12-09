use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue};
use reqwest::header::{CONTENT_RANGE, IF_RANGE, RANGE, RETRY_AFTER};
use reqwest::{Client, Method, StatusCode};
use tokio::sync::{Notify, broadcast};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use url::Url;
use uuid::Uuid;
use zing_ipc::{
    AntivirusConfig, AntivirusScanOutcome, ChecksumAlgo, CookieSpec, DownloadState,
    DownloadSummary, FtpMode, ProxyConfig, SegmentSpan, ServerEvent, SourceKind,
    redact_url_userinfo, sanitize_error_text,
};

use crate::antivirus::scan_file_cancellable;
use crate::categories::{claim_target_path, match_category, resolve_category_save_dir};
use crate::engine::emit_state_changed;
use crate::engine::segment::{
    ActiveSegment, MIN_SPLIT_BYTES, SegmentPool, validate_persisted_segments,
};
use crate::engine::telemetry::ActiveTelemetry;
use crate::error::CoreError;
use crate::limiter::HierarchicalLimiter;
use crate::link_refresh::{
    select_orphan_prefix_canary_ranges, verify_canary_integrity, verify_canary_ranges,
};
use crate::net::ftp::{
    FtpCheckpoint, FtpSession, download_ftp_segmented, download_ftp_with_session,
    probe_ftp_with_session,
};
use crate::net::probe::{
    apply_request_headers, parse_and_validate_url, parse_content_range,
    probe_url_with_context_and_stream, send_http_with_auth,
};
use crate::net::proxy::{
    build_http_client_with_proxy_and_roots, build_http1_bulk_client_with_proxy_and_roots,
    expand_proxy_candidates,
};
use crate::storage::db::{PersistedDownload, StateDb};
use crate::storage::file::{
    clear_sparse_flag, compute_md5_file_cancellable, compute_sha256_file_cancellable,
    configure_part_file, finalize_part_file, free_disk_space_bytes, part_path_for,
    prepare_part_file, to_windows_extended_path, write_all_at,
};
use crate::storage::vault::CredentialVault;

const WRITE_SLAB_BYTES: usize = 256 * 1024;
const MIN_INITIAL_SEGMENT_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct PendingSyncCommit {
    pub sync_item_id: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_length: Option<u64>,
}

pub struct SupervisorConfig {
    pub max_retries: u32,
    pub retry_base_delay_ms: u64,
    pub checkpoint_interval_ms: u64,
    pub auto_route_categories: bool,
    pub antivirus: AntivirusConfig,
    pub ffmpeg_path: Option<String>,
    pub ytdlp_path: Option<String>,
    pub quickjs_path: Option<String>,
    pub managed_tools_dir: Option<PathBuf>,
    pub resource_dir: Option<PathBuf>,
    pub active_ytdlp_global: Arc<AtomicU32>,
    pub active_ytdlp_queue: Arc<AtomicU32>,
    pub(crate) pending_sync_commits: Arc<Mutex<HashMap<Uuid, PendingSyncCommit>>>,
    pub bulk_client: Option<Client>,
    pub extra_ca_der: Vec<Vec<u8>>,
    pub torrent_ctx: Option<crate::torrent::supervisor::TorrentSupervisorContext>,
    pub torrent_init_err: Option<CoreError>,
}

/// Returns true when a transport/proxy failure should trigger automatic failover to the next
/// configured proxy candidate or direct fallback.
fn is_proxy_failover_error(err: &CoreError) -> bool {
    matches!(
        err,
        CoreError::Network(_)
            | CoreError::Proxy(_)
            | CoreError::HttpStatus {
                status: 502 | 503 | 504,
                ..
            }
    )
}

async fn build_proxy_candidate_client(
    cand_idx: usize,
    primary_client: &Client,
    cand_proxy: Option<&ProxyConfig>,
    shared_client: &Client,
    extra_ca_der: &[Vec<u8>],
) -> Result<Client, CoreError> {
    if cand_idx == 0 {
        return Ok(primary_client.clone());
    }
    let refs: Vec<&[u8]> = extra_ca_der.iter().map(Vec::as_slice).collect();
    match cand_proxy {
        Some(p) => build_http_client_with_proxy_and_roots(Some(p), &refs),
        None => Ok(shared_client.clone()),
    }
}

fn build_bulk_client_for_proxy(
    proxy: Option<&ProxyConfig>,
    shared_bulk_client: Option<&Client>,
    extra_ca_der: &[Vec<u8>],
) -> Result<Client, CoreError> {
    if proxy.is_none()
        && let Some(c) = shared_bulk_client
    {
        return Ok(c.clone());
    }
    let refs: Vec<&[u8]> = extra_ca_der.iter().map(Vec::as_slice).collect();
    build_http1_bulk_client_with_proxy_and_roots(proxy, &refs)
}

/// Drives a download from `Probing` -> `Downloading` -> `Scanning` -> `Completed` (or `Paused`/`Error`).
#[allow(clippy::too_many_arguments)]
pub async fn run_download_supervisor(
    rec: PersistedDownload,
    is_resume: bool,
    shared_client: Client,
    default_proxy: Option<ProxyConfig>,
    db: StateDb,
    vault: CredentialVault,
    limiter: HierarchicalLimiter,
    max_connections_live: Arc<AtomicU32>,
    max_connections_notify: Arc<Notify>,
    telemetry: Arc<ActiveTelemetry>,
    events_tx: broadcast::Sender<ServerEvent>,
    cancel: CancellationToken,
    cfg: SupervisorConfig,
) -> DownloadSummary {
    let pending_commits = cfg.pending_sync_commits.clone();
    let db_c = db.clone();
    let tx_c = events_tx.clone();
    let (summary, prev_state) = run_download_supervisor_impl(
        rec,
        is_resume,
        shared_client,
        default_proxy,
        db,
        vault,
        limiter,
        max_connections_live,
        max_connections_notify,
        telemetry,
        events_tx,
        cancel,
        cfg,
    )
    .await;

    if matches!(summary.state, DownloadState::Completed | DownloadState::Error)
        && let Some(pending) = pending_commits
            .lock()
            .ok()
            .and_then(|mut g| g.remove(&summary.id))
    {
        finalize_pending_sync_commit(&db_c, &tx_c, &summary, pending).await;
    }

    emit_state_changed(&tx_c, summary.id, prev_state, &summary);
    summary
}

#[allow(clippy::too_many_arguments)]
async fn run_download_supervisor_impl(
    mut rec: PersistedDownload,
    is_resume: bool,
    shared_client: Client,
    default_proxy: Option<ProxyConfig>,
    db: StateDb,
    vault: CredentialVault,
    limiter: HierarchicalLimiter,
    max_connections_live: Arc<AtomicU32>,
    max_connections_notify: Arc<Notify>,
    telemetry: Arc<ActiveTelemetry>,
    events_tx: broadcast::Sender<ServerEvent>,
    cancel: CancellationToken,
    mut cfg: SupervisorConfig,
) -> (DownloadSummary, DownloadState) {
    if rec.summary.source_kind == SourceKind::Torrent {
        let Some(t_ctx) = cfg.torrent_ctx.take() else {
            let err = cfg
                .torrent_init_err
                .take()
                .unwrap_or_else(|| CoreError::Internal("torrent runtime context unavailable".to_string()));
            return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
        };
        return crate::torrent::supervisor::run_torrent_supervisor(
            rec,
            is_resume,
            db,
            telemetry,
            events_tx,
            cancel,
            t_ctx,
        )
        .await;
    }

    let id = rec.summary.id;
    let prev_state = rec.summary.state;

    // 1. Transition -> Probing
    rec.summary.state = DownloadState::Probing;
    rec.summary.error = None;
    telemetry.set_state(DownloadState::Probing);
    let _ = db
        .update_download_state_async(id, DownloadState::Probing, None, None)
        .await;
    emit_state_changed(&events_tx, id, prev_state, &rec.summary);

    // Build proxy-configured client when per-download or default proxy is active.
    let eff_proxy_cfg = rec.proxy.as_ref().or(default_proxy.as_ref());
    let mut active_proxy_owned: Option<ProxyConfig> = eff_proxy_cfg.cloned();
    let mut client = match eff_proxy_cfg {
        Some(p) => {
            let extra_ca_refs: Vec<&[u8]> = cfg.extra_ca_der.iter().map(Vec::as_slice).collect();
            match build_http_client_with_proxy_and_roots(Some(p), &extra_ca_refs) {
                Ok(c) => c,
                Err(err) => return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await,
            }
        }
        None => shared_client.clone(),
    };

    // 2. Branch to yt-dlp or HLS/DASH pipeline when applicable, otherwise HTTP/FTP probe + transfer
    let (pre_scanning_state, part_path) = if rec.summary.source_kind == SourceKind::YtDlp {
        let mut claimed_fresh = false;
        if !is_resume {
            if cfg.auto_route_categories
                && !rec.explicit_save_dir
                && let Ok(rules) = db.list_categories_async().await
            {
                if rec.explicit_category {
                    if let Some(dir) = resolve_category_save_dir(&rules, rec.summary.category) {
                        rec.summary.save_dir = dir;
                    }
                } else if let Some(matched) =
                    match_category(&rules, &rec.summary.url, &rec.summary.filename, None)
                {
                    rec.summary.category = matched.kind;
                    if !matched.save_dir.is_empty() {
                        rec.summary.save_dir = matched.save_dir;
                    }
                } else if let Some(dir) = resolve_category_save_dir(&rules, rec.summary.category) {
                    rec.summary.save_dir = dir;
                }
            }

            let target_dir = PathBuf::from(&rec.summary.save_dir);
            let desired_name = rec.summary.filename.clone();
            let policy = rec.conflict_policy;
            if let Err(err) = ensure_no_active_overwrite_conflict(
                &db,
                &target_dir,
                &desired_name,
                policy,
                id,
            )
            .await
            {
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            let claimed = match tokio::task::spawn_blocking(move || {
                claim_target_path(&target_dir, &desired_name, policy)
            })
            .await
            {
                Ok(Ok(c)) => c,
                Ok(Err(err)) => {
                    return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                }
                Err(e) => {
                    return transition_error(
                        rec,
                        &CoreError::Internal(e.to_string()),
                        1,
                        &db,
                        &telemetry,
                        &events_tx,
                    )
                    .await;
                }
            };
            rec.summary.filename = claimed
                .final_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&rec.summary.filename)
                .to_string();
            rec.part_path = claimed.part_path.to_string_lossy().into_owned();
            claimed_fresh = !claimed.resume_existing_part;
            // Close handle so yt-dlp's output can replace `.zingpart` cleanly on Windows.
            drop(claimed.file);

            let new_scratch =
                PathBuf::from(&rec.summary.save_dir).join(format!(".zing_{}", rec.summary.id));
            if claimed.resume_existing_part
                && let Ok(Some((prior, _))) = db
                    .find_resumable_by_part_path_async(rec.part_path.clone(), id)
                    .await
                && prior.summary.id != id
            {
                let prior_scratch = PathBuf::from(&prior.summary.save_dir)
                    .join(format!(".zing_{}", prior.summary.id));
                let _ = adopt_media_scratch_dir(&prior_scratch, &new_scratch).await;
                if prior.summary.downloaded_bytes > 0 {
                    rec.summary.downloaded_bytes = prior.summary.downloaded_bytes;
                    telemetry
                        .downloaded_bytes
                        .store(prior.summary.downloaded_bytes, Ordering::Relaxed);
                }
                if rec.summary.total_bytes.is_none() {
                    rec.summary.total_bytes = prior.summary.total_bytes;
                }
            }
            let _ = tokio::fs::create_dir_all(to_windows_extended_path(&new_scratch)).await;
            if matches!(db.update_download_if_exists_async(rec.clone()).await, Ok(false)) {
                return (rec.summary.clone(), DownloadState::Paused);
            }
        }

        let part_path = PathBuf::from(&rec.part_path);
        let rate_budget = crate::media::YtDlpRateBudget {
            limiter: limiter.clone(),
            active_global: cfg.active_ytdlp_global.clone(),
            active_queue: cfg.active_ytdlp_queue.clone(),
        };
        match crate::media::run_ytdlp_download(
            &mut rec.summary,
            &part_path,
            rec.media_selection.as_ref(),
            cfg.ytdlp_path.as_deref(),
            cfg.ffmpeg_path.as_deref(),
            cfg.quickjs_path.as_deref(),
            cfg.managed_tools_dir.as_deref(),
            cfg.resource_dir.as_deref(),
            active_proxy_owned.as_ref(),
            &rec.headers,
            &rec.cookies,
            rec.ephemeral_session,
            &rate_budget,
            &max_connections_live,
            &db,
            cfg.checkpoint_interval_ms,
            &telemetry,
            &events_tx,
            &cancel,
        )
        .await
        {
            Ok(pre_state) => (pre_state, part_path),
            Err(CoreError::Cancelled) => {
                return transition_paused(rec, &db, &telemetry, &events_tx).await;
            }
            Err(err) => {
                // Only remove the 0-byte `.zingpart` and empty scratch dir when no `.part` or
                // partial files were written yet; if partial files exist, preserve `.zingpart`
                // so `retry()` recognizes `media_scratch_exists && part_exists` (`is_resume = true`).
                let scratch_dir = PathBuf::from(&rec.summary.save_dir)
                    .join(format!(".zing_{}", rec.summary.id));
                let scratch_dir_check = scratch_dir.clone();
                let has_partial_files = tokio::task::spawn_blocking(move || {
                    std::fs::read_dir(to_windows_extended_path(&scratch_dir_check))
                        .ok()
                        .is_some_and(|mut it| {
                            it.any(|entry| {
                                entry
                                    .ok()
                                    .and_then(|e| e.file_name().into_string().ok())
                                    .is_some_and(|name| !name.starts_with(".zing_cookies_"))
                            })
                        })
                })
                .await
                .unwrap_or(false);
                if !has_partial_files {
                    if claimed_fresh
                        && tokio::fs::metadata(to_windows_extended_path(&part_path))
                            .await
                            .is_ok_and(|m| m.len() == 0)
                    {
                        let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
                    }
                    let _ = tokio::fs::remove_dir_all(to_windows_extended_path(&scratch_dir)).await;
                }
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
        }
    } else if matches!(rec.summary.source_kind, SourceKind::Hls | SourceKind::Dash)
        || rec.media_selection.is_some()
    {
            let mut claimed_fresh = false;
            if !is_resume {
                if cfg.auto_route_categories
                    && !rec.explicit_save_dir
                    && let Ok(rules) = db.list_categories_async().await
                {
                    if rec.explicit_category {
                        if let Some(dir) = resolve_category_save_dir(&rules, rec.summary.category) {
                            rec.summary.save_dir = dir;
                        }
                    } else if let Some(matched) = match_category(
                        &rules,
                        &rec.summary.url,
                        &rec.summary.filename,
                        None,
                    ) {
                        rec.summary.category = matched.kind;
                        if !matched.save_dir.is_empty() {
                            rec.summary.save_dir = matched.save_dir;
                        }
                    }
                }

                let target_dir = PathBuf::from(&rec.summary.save_dir);
                let desired_name = rec.summary.filename.clone();
                let policy = rec.conflict_policy;
                if let Err(err) = ensure_no_active_overwrite_conflict(
                    &db,
                    &target_dir,
                    &desired_name,
                    policy,
                    id,
                )
                .await
                {
                    return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                }
                let claimed = match tokio::task::spawn_blocking(move || {
                    claim_target_path(&target_dir, &desired_name, policy)
                })
                .await
                {
                    Ok(Ok(c)) => c,
                    Ok(Err(err)) => {
                        return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                    }
                    Err(e) => {
                        return transition_error(
                            rec,
                            &CoreError::Internal(e.to_string()),
                            1,
                            &db,
                            &telemetry,
                            &events_tx,
                        )
                        .await;
                    }
                };
                rec.summary.filename = claimed
                    .final_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&rec.summary.filename)
                    .to_string();
                rec.part_path = claimed.part_path.to_string_lossy().into_owned();
                claimed_fresh = !claimed.resume_existing_part;
                // Close handle so ffmpeg can write directly to `.zingpart` on Windows.
                drop(claimed.file);
                // Create the per-item scratch dir immediately after claiming `.zingpart` so a
                // pause before the first segment checkpoint still recognizes this item as resumable
                // without triggering self-conflict under Prompt/AutoRename.
                let scratch_dir =
                    PathBuf::from(&rec.summary.save_dir).join(format!(".zing_{}", rec.summary.id));
                if claimed.resume_existing_part
                    && let Ok(Some((prior, _))) = db
                        .find_resumable_by_part_path_async(rec.part_path.clone(), id)
                        .await
                    && prior.summary.id != id
                {
                    let prior_scratch = PathBuf::from(&prior.summary.save_dir)
                        .join(format!(".zing_{}", prior.summary.id));
                    let _ = adopt_media_scratch_dir(&prior_scratch, &scratch_dir).await;
                    if prior.summary.downloaded_bytes > 0 {
                        rec.summary.downloaded_bytes = prior.summary.downloaded_bytes;
                        telemetry
                            .downloaded_bytes
                            .store(prior.summary.downloaded_bytes, Ordering::Relaxed);
                    }
                    if rec.summary.total_bytes.is_none() {
                        rec.summary.total_bytes = prior.summary.total_bytes;
                    }
                }
                let _ = tokio::fs::create_dir_all(
                    crate::storage::file::to_windows_extended_path(&scratch_dir),
                )
                .await;
                if matches!(db.update_download_if_exists_async(rec.clone()).await, Ok(false)) {
                    return (rec.summary.clone(), DownloadState::Paused);
                }
            }

            let part_path = PathBuf::from(&rec.part_path);
            let proxy_candidates = expand_proxy_candidates(eff_proxy_cfg);
            let mut hls_res: Option<Result<(), CoreError>> = None;
            let mut last_failover_err: Option<CoreError> = None;

            for (cand_idx, cand_proxy) in proxy_candidates.iter().enumerate() {
                let is_last_candidate = cand_idx + 1 == proxy_candidates.len();
                let cand_client = match build_proxy_candidate_client(
                    cand_idx,
                    &client,
                    cand_proxy.as_ref(),
                    &shared_client,
                    &cfg.extra_ca_der,
                )
                .await
                {
                    Ok(c) => c,
                    Err(err) => {
                        last_failover_err = Some(err);
                        continue;
                    }
                };
                let seg_client = build_bulk_client_for_proxy(
                    cand_proxy.as_ref(),
                    cfg.bulk_client.as_ref(),
                    &cfg.extra_ca_der,
                )
                .unwrap_or_else(|_| cand_client.clone());
                let cand_retries = if is_last_candidate { cfg.max_retries } else { 1 };

                match crate::media::run_hls_dash_download(
                    &mut rec.summary,
                    &part_path,
                    rec.media_selection.as_ref(),
                    cfg.ffmpeg_path.as_deref(),
                    cfg.managed_tools_dir.as_deref(),
                    cfg.resource_dir.as_deref(),
                    &seg_client,
                    cand_proxy.as_ref(),
                    &rec.headers,
                    &rec.cookies,
                    &db,
                    &vault,
                    &limiter,
                    &max_connections_live,
                    &max_connections_notify,
                    cfg.checkpoint_interval_ms,
                    &telemetry,
                    &events_tx,
                    &cancel,
                    cand_retries,
                    cfg.retry_base_delay_ms,
                )
                .await
                {
                    Ok(()) => {
                        hls_res = Some(Ok(()));
                        break;
                    }
                    Err(CoreError::Cancelled) => {
                        hls_res = Some(Err(CoreError::Cancelled));
                        break;
                    }
                    Err(err) if !is_last_candidate && is_proxy_failover_error(&err) => {
                        tracing::warn!(
                            download_id = %id,
                            candidate_idx = cand_idx,
                            error = %err,
                            "proxy unreachable during HLS/DASH transfer; failing over to next proxy candidate"
                        );
                        last_failover_err = Some(err);
                        continue;
                    }
                    Err(err) => {
                        hls_res = Some(Err(err));
                        break;
                    }
                }
            }

            let outcome = hls_res.unwrap_or_else(|| {
                Err(last_failover_err.unwrap_or_else(|| {
                    CoreError::Proxy("all configured proxy candidates failed".to_string())
                }))
            });

            match outcome {
                Ok(()) => (DownloadState::Merging, part_path),
                Err(CoreError::Cancelled) => {
                    return transition_paused(rec, &db, &telemetry, &events_tx).await;
                }
                Err(err) => {
                    // Always remove `.zing_<id>` and empty `.zingpart` on non-resumable errors
                    // (DRM / missing ffmpeg) or when zero non-empty media segments were downloaded.
                    let scratch_dir = PathBuf::from(&rec.summary.save_dir)
                        .join(format!(".zing_{}", rec.summary.id));
                    let non_resumable_err = matches!(
                        err,
                        CoreError::DrmProtected(_)
                            | CoreError::FfmpegMissing(_)
                            | CoreError::InvalidUrl(_)
                            | CoreError::FileConflict { .. }
                    );
                    let scratch_dir_check = scratch_dir.clone();
                    let has_cached_segments = !non_resumable_err
                        && tokio::task::spawn_blocking(move || {
                            std::fs::read_dir(
                                crate::storage::file::to_windows_extended_path(&scratch_dir_check),
                            )
                            .ok()
                            .is_some_and(|mut it| {
                                it.any(|entry| {
                                    entry.ok().is_some_and(|e| {
                                        let is_seg = e
                                            .file_name()
                                            .to_str()
                                            .is_some_and(|n| {
                                                n.ends_with(".bin") || n.ends_with(".tmp")
                                            });
                                        is_seg && e.metadata().is_ok_and(|m| m.len() > 0)
                                    })
                                })
                            })
                        })
                        .await
                        .unwrap_or(false);
                    if !has_cached_segments {
                        if claimed_fresh
                            && tokio::fs::metadata(
                                crate::storage::file::to_windows_extended_path(&part_path),
                            )
                            .await
                            .is_ok_and(|m| m.len() == 0)
                        {
                            let _ = tokio::fs::remove_file(
                                crate::storage::file::to_windows_extended_path(&part_path),
                            )
                            .await;
                        }
                        let _ = tokio::fs::remove_dir_all(
                            crate::storage::file::to_windows_extended_path(&scratch_dir),
                        )
                        .await;
                    }
                    return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                }
            }
        } else {
    // 2. Probe remote URL (with automatic proxy failover & retry on transient errors)
    let proxy_candidates = expand_proxy_candidates(eff_proxy_cfg);
    let mut probe_opt = None;
    let mut probed_ftp_session: Option<FtpSession> = None;
    let mut probed_http_stream: Option<reqwest::Response> = None;
    let mut last_probe_err: Option<CoreError> = None;

    for (cand_idx, cand_proxy) in proxy_candidates.iter().enumerate() {
        let is_last_candidate = cand_idx + 1 == proxy_candidates.len();
        let cand_client = match build_proxy_candidate_client(
            cand_idx,
            &client,
            cand_proxy.as_ref(),
            &shared_client,
            &cfg.extra_ca_der,
        )
        .await
        {
            Ok(c) => c,
            Err(err) => {
                last_probe_err = Some(err);
                continue;
            }
        };

        let cand_retries = if is_last_candidate {
            cfg.max_retries
        } else {
            // Fast failover on dead/unreachable primary proxy before moving to backup
            1
        };

        match probe_with_retry(
            &cand_client,
            &rec.summary.url,
            &rec.headers,
            &rec.cookies,
            rec.ftp_mode,
            cand_proxy.as_ref(),
            &vault,
            &cancel,
            cand_retries,
            cfg.retry_base_delay_ms,
        )
        .await
        {
            Ok((p, ftp_sess, http_stream)) => {
                client = cand_client;
                active_proxy_owned = cand_proxy.clone();
                probe_opt = Some(p);
                probed_ftp_session = ftp_sess;
                probed_http_stream = http_stream;
                break;
            }
            Err(CoreError::Cancelled) => {
                return transition_paused(rec, &db, &telemetry, &events_tx).await;
            }
            Err(err) => {
                if !is_last_candidate && is_proxy_failover_error(&err) {
                    tracing::warn!(
                        download_id = %id,
                        candidate_idx = cand_idx,
                        error = %err,
                        "proxy unreachable during probe; failing over to next proxy candidate"
                    );
                    last_probe_err = Some(err);
                    continue;
                }
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
        }
    }

    let probe = match probe_opt {
        Some(p) => p,
        None => {
            let err = last_probe_err
                .unwrap_or_else(|| CoreError::Proxy("all configured proxy candidates failed".to_string()));
            return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
        }
    };
    let eff_proxy = active_proxy_owned.as_ref();

    // Strip sensitive origin headers & host-only cookies if probing redirected cross-origin or
    // downgraded HTTPS -> HTTP so secrets are never forwarded to third-party CDNs or cleartext HTTP
    // (including during canary range verification).
    let origin_changed = match (Url::parse(&rec.summary.url), Url::parse(&probe.final_url)) {
        (Ok(a), Ok(b)) => {
            !a.scheme().eq_ignore_ascii_case(b.scheme())
                || a.host_str().map(|h| h.to_ascii_lowercase())
                    != b.host_str().map(|h| h.to_ascii_lowercase())
                || a.port_or_known_default() != b.port_or_known_default()
        }
        _ => false,
    };
    if origin_changed {
        rec.headers
            .retain(|k, _| !zing_ipc::is_sensitive_header_name(k));
        rec.cookies.retain(|c| !c.domain.trim().is_empty());
    }

    // Validate resume invariants before touching `.zingpart`
    if is_resume && rec.summary.downloaded_bytes > 0 {
        if let Err(err) = validate_resume_metadata(&rec.summary, &probe) {
            return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
        }
        if probe.total_bytes.is_some() {
            if !probe.resumable {
                let err = CoreError::RemoteFileChanged {
                    expected: "Accept-Ranges: bytes".to_string(),
                    actual: "non-resumable endpoint".to_string(),
                };
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            if !has_matching_strong_resume_validator(&rec.summary, &probe)
                && !rec.part_path.is_empty()
                && Url::parse(&probe.final_url)
                    .ok()
                    .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
            {
                let segs = db.load_segments_async(id).await.unwrap_or_default();
                let part_meta_len = tokio::fs::metadata(to_windows_extended_path(Path::new(&rec.part_path)))
                    .await
                    .ok()
                    .map(|m| m.len());
                if probe
                    .total_bytes
                    .is_some_and(|total| validate_persisted_segments(&segs, total, part_meta_len).is_ok())
                    && let Err(err) = verify_canary_integrity(
                        &client,
                        &probe.final_url,
                        &rec.headers,
                        &rec.cookies,
                        eff_proxy,
                        Some(&vault),
                        Path::new(&rec.part_path),
                        &segs,
                        rec.summary.downloaded_bytes,
                        rec.summary.total_bytes,
                    )
                    .await
                {
                    return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                }
            }
        }
    }

    // Populate probed metadata on fresh start (while respecting explicit filename/category overrides)
    rec.summary.url = redact_url_userinfo(&probe.final_url);
    rec.summary.total_bytes = probe.total_bytes;
    rec.summary.resumable = probe.resumable && probe.total_bytes.is_some();
    rec.summary.etag = probe.etag.clone();
    rec.summary.last_modified = probe.last_modified.clone();
    telemetry.set_total_bytes(probe.total_bytes);

    let mut effective_resume = is_resume;
    let mut claimed_file: Option<std::fs::File> = None;
    let mut claimed_fresh = false;
    let mut existing_part_len: u64 = 0;
    let mut adopted_segments: Option<Vec<SegmentSpan>> = None;

    if !is_resume {
        if rec.summary.filename.is_empty() {
            rec.summary.filename = probe.filename.clone();
        }
        if cfg.auto_route_categories
            && !rec.explicit_save_dir
            && let Ok(rules) = db.list_categories_async().await
        {
            if rec.explicit_category {
                // Explicit category override must NEVER be overwritten by auto-routing;
                // resolve default save_dir from the overridden category's configured folder.
                if let Some(dir) = resolve_category_save_dir(&rules, rec.summary.category) {
                    rec.summary.save_dir = dir;
                }
            } else if let Some(matched) = match_category(
                &rules,
                &rec.summary.url,
                &rec.summary.filename,
                probe.content_type.as_deref(),
            ) {
                rec.summary.category = matched.kind;
                if !matched.save_dir.is_empty() {
                    rec.summary.save_dir = matched.save_dir;
                }
            }
        }

        let target_dir = PathBuf::from(&rec.summary.save_dir);
        let desired_name = rec.summary.filename.clone();
        let policy = rec.conflict_policy;

        if let Err(err) = ensure_no_active_overwrite_conflict(
            &db,
            &target_dir,
            &desired_name,
            policy,
            id,
        )
        .await
        {
            return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
        }

        let claimed = match tokio::task::spawn_blocking(move || {
            claim_target_path(&target_dir, &desired_name, policy)
        })
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(err)) => {
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            Err(e) => {
                return transition_error(
                    rec,
                    &CoreError::Internal(e.to_string()),
                    1,
                    &db,
                    &telemetry,
                    &events_tx,
                )
                .await;
            }
        };
        rec.summary.filename = claimed
            .final_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rec.summary.filename)
            .to_string();
        rec.part_path = claimed.part_path.to_string_lossy().into_owned();
        effective_resume = claimed.resume_existing_part;
        existing_part_len = claimed.existing_part_len;
        claimed_fresh = !claimed.resume_existing_part;
        claimed_file = Some(claimed.file);

        if effective_resume {
            if let Ok(Some((prior, prior_spans))) = db
                .find_resumable_by_part_path_async(rec.part_path.clone(), id)
                .await
            {
                if prior.summary.downloaded_bytes > 0 {
                    if let Err(err) = validate_resume_metadata(&prior.summary, &probe) {
                        return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                    }
                    if !probe.resumable {
                        let err = CoreError::RemoteFileChanged {
                            expected: "Accept-Ranges: bytes".to_string(),
                            actual: "non-resumable endpoint".to_string(),
                        };
                        return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                    }
                    if probe.total_bytes.is_some()
                        && !has_matching_strong_resume_validator(&prior.summary, &probe)
                        && Url::parse(&probe.final_url)
                            .ok()
                            .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
                        && let Err(err) = verify_canary_integrity(
                            &client,
                            &probe.final_url,
                            &rec.headers,
                            &rec.cookies,
                            eff_proxy,
                            Some(&vault),
                            Path::new(&rec.part_path),
                            &prior_spans,
                            prior.summary.downloaded_bytes,
                            prior.summary.total_bytes,
                        )
                        .await
                    {
                        return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                    }
                }
                if !prior_spans.is_empty() {
                    let dl: u64 = prior_spans.iter().map(|s| s.downloaded_bytes).sum();
                    rec.summary.downloaded_bytes = dl;
                    adopted_segments = Some(prior_spans);
                } else if prior.summary.downloaded_bytes > 0 {
                    rec.summary.downloaded_bytes = prior.summary.downloaded_bytes;
                }
                let _ = db.detach_part_path_async(prior.summary.id).await;
            } else if probe.resumable
                && let Some(total) = rec.summary.total_bytes
                && existing_part_len > 0
                && existing_part_len < total
                && Url::parse(&probe.final_url)
                    .ok()
                    .is_some_and(|u| matches!(u.scheme(), "http" | "https"))
            {
                let candidate_spans = build_prefix_resume_spans(
                    existing_part_len,
                    total,
                    max_connections_live.load(Ordering::Relaxed),
                );
                let orphan_ranges = select_orphan_prefix_canary_ranges(existing_part_len);
                match verify_canary_ranges(
                    &client,
                    &probe.final_url,
                    &rec.headers,
                    &rec.cookies,
                    eff_proxy,
                    Some(&vault),
                    Path::new(&rec.part_path),
                    &orphan_ranges,
                    Some(total),
                )
                .await
                {
                    Ok(()) => {
                        rec.summary.downloaded_bytes = existing_part_len;
                        adopted_segments = Some(candidate_spans);
                    }
                    Err(reason) => {
                        tracing::warn!(
                            download_id = %id,
                            error = %reason,
                            "orphan .zingpart prefix failed canary integrity check under ResumeExisting; truncating and restarting from byte 0"
                        );
                        effective_resume = false;
                        claimed_file = None;
                        existing_part_len = 0;
                        rec.summary.downloaded_bytes = 0;
                    }
                }
            } else {
                effective_resume = false;
                claimed_file = None;
                existing_part_len = 0;
                rec.summary.downloaded_bytes = 0;
            }
            telemetry
                .downloaded_bytes
                .store(rec.summary.downloaded_bytes, Ordering::Relaxed);
        }
    }

    match db.update_download_if_exists_async(rec.clone()).await {
        Ok(true) => {}
        Ok(false) => {
            drop(claimed_file);
            if claimed_fresh && !rec.part_path.is_empty() {
                let _ = tokio::fs::remove_file(to_windows_extended_path(Path::new(&rec.part_path))).await;
            }
            return (rec.summary.clone(), DownloadState::Paused);
        }
        Err(err) => {
            drop(claimed_file);
            if claimed_fresh && !rec.part_path.is_empty() {
                let _ = tokio::fs::remove_file(to_windows_extended_path(Path::new(&rec.part_path))).await;
            }
            return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
        }
    }
    if let Some(ref spans) = adopted_segments {
        let _ = db
            .checkpoint_segments_async(id, rec.summary.downloaded_bytes, spans.clone())
            .await;
    }

    let part_path = PathBuf::from(&rec.part_path);

    // Handle 0-byte empty files by preparing the empty `.zingpart` and routing straight
    // into `Scanning` so checksum verification and antivirus scanning ALWAYS run!
    let pre_scanning_state: DownloadState = if probe.total_bytes == Some(0) {
        let pp = part_path.clone();
        let prep_res = tokio::task::spawn_blocking(move || {
            let f = match claimed_file {
                Some(f) => configure_part_file(f, Some(0), effective_resume)?,
                None => prepare_part_file(&pp, Some(0), effective_resume)?,
            };
            clear_sparse_flag(&f);
            Ok::<_, CoreError>(f)
        })
        .await;
        match prep_res {
            Ok(Ok(f)) => drop(f),
            Ok(Err(err)) => {
                if claimed_fresh {
                    let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
                }
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            Err(e) => {
                return transition_error(
                    rec,
                    &CoreError::Internal(e.to_string()),
                    1,
                    &db,
                    &telemetry,
                    &events_tx,
                )
                .await;
            }
        }
        DownloadState::Probing
    } else {
        // 3. Transition -> Downloading
        rec.summary.state = DownloadState::Downloading;
        telemetry.set_state(DownloadState::Downloading);
        let _ = db
            .update_download_state_async(id, DownloadState::Downloading, None, None)
            .await;
        emit_state_changed(&events_tx, id, DownloadState::Probing, &rec.summary);

        // Corrupt `.zingpart` & SQLite segment metadata recovery guard:
        // Inspect actual on-disk `.zingpart` length BEFORE `configure_part_file` / `prepare_part_file`
        // so a missing or truncated `.zingpart` or corrupt segment table is never silently zero-filled.
        let mut validated_resume_spans: Option<Vec<SegmentSpan>> = None;
        let on_disk_part_len: Option<u64> = if claimed_file.is_some() {
            if effective_resume {
                Some(existing_part_len)
            } else {
                Some(0)
            }
        } else {
            let pp_check = to_windows_extended_path(&part_path);
            tokio::fs::metadata(&pp_check).await.ok().map(|m| m.len())
        };

        let parsed_url_scheme = Url::parse(&rec.summary.url)
            .ok()
            .map(|u| u.scheme().to_ascii_lowercase());
        let is_ftp_scheme = matches!(parsed_url_scheme.as_deref(), Some("ftp" | "ftps"));
        let use_segmented = !is_ftp_scheme
            && rec.summary.resumable
            && rec.summary.total_bytes.is_some_and(|b| b > 0);
        let ftp_use_segmented = is_ftp_scheme
            && rec.summary.resumable
            && rec.summary.total_bytes.is_some_and(|b| b >= 2 * 1024 * 1024)
            && max_connections_live.load(Ordering::Relaxed).clamp(1, 4) > 1;

        if !is_ftp_scheme && !use_segmented {
            effective_resume = false;
            claimed_file = None;
            rec.summary.resumable = false;
            rec.summary.downloaded_bytes = 0;
            telemetry.downloaded_bytes.store(0, Ordering::Relaxed);
        }

        if effective_resume && is_ftp_scheme {
            let total_bytes = rec.summary.total_bytes.unwrap_or(0);
            let candidate_spans = match adopted_segments.take() {
                Some(spans) => spans,
                None => db.load_segments_async(id).await.unwrap_or_default(),
            };
            if ftp_use_segmented && !candidate_spans.is_empty() {
                match validate_persisted_segments(&candidate_spans, total_bytes, on_disk_part_len) {
                    Ok(()) => {
                        validated_resume_spans = Some(candidate_spans);
                    }
                    Err(reason) => {
                        tracing::warn!(
                            download_id = %id,
                            reason = %reason,
                            "FTP .zingpart/segment metadata invalid on resume; recovering from byte 0"
                        );
                        effective_resume = false;
                        claimed_file = None;
                        rec.summary.downloaded_bytes = 0;
                        telemetry.downloaded_bytes.store(0, Ordering::Relaxed);
                        let _ = db.checkpoint_segments_async(id, 0, Vec::new()).await;
                        let _ = db.update_download_if_exists_async(rec.clone()).await;
                    }
                }
            } else if rec.summary.downloaded_bytes > 0
                && on_disk_part_len.is_none_or(|len| len < rec.summary.downloaded_bytes)
            {
                tracing::warn!(
                    download_id = %id,
                    "FTP .zingpart missing or truncated below committed offset; recovering from byte 0"
                );
                effective_resume = false;
                claimed_file = None;
                rec.summary.downloaded_bytes = 0;
                telemetry.downloaded_bytes.store(0, Ordering::Relaxed);
                let _ = db.checkpoint_segments_async(id, 0, Vec::new()).await;
                let _ = db.update_download_if_exists_async(rec.clone()).await;
            }
        } else if effective_resume && use_segmented {
            let total_bytes = rec.summary.total_bytes.unwrap_or(0);
            let candidate_spans = match adopted_segments.take() {
                Some(spans) => spans,
                None => db.load_segments_async(id).await.unwrap_or_default(),
            };
            match validate_persisted_segments(&candidate_spans, total_bytes, on_disk_part_len) {
                Ok(()) => {
                    validated_resume_spans = Some(candidate_spans);
                }
                Err(reason) => {
                    tracing::warn!(
                        download_id = %id,
                        reason = %reason,
                        "detected corrupt or missing .zingpart/segment metadata on resume; recovering cleanly from byte 0"
                    );
                    effective_resume = false;
                    claimed_file = None;
                    rec.summary.downloaded_bytes = 0;
                    telemetry.downloaded_bytes.store(0, Ordering::Relaxed);
                    let _ = db.checkpoint_segments_async(id, 0, Vec::new()).await;
                    let _ = db.update_download_if_exists_async(rec.clone()).await;
                }
            }
        }

        // Upfront free-disk-space preflight rejection before pre-allocating `.zingpart`.
        if let Some(total_bytes) = rec.summary.total_bytes
            && total_bytes > 0
        {
            let already_allocated = if effective_resume {
                on_disk_part_len.unwrap_or(0)
            } else {
                0
            };
            let needed_bytes = total_bytes.saturating_sub(already_allocated);
            if needed_bytes > 0 {
                let save_dir_check = PathBuf::from(&rec.summary.save_dir);
                if let Ok(Some(avail_bytes)) =
                    tokio::task::spawn_blocking(move || free_disk_space_bytes(&save_dir_check))
                        .await
                    && avail_bytes < needed_bytes
                {
                    drop(claimed_file);
                    if claimed_fresh {
                        let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
                    }
                    let err = CoreError::DiskFull {
                        required_bytes: needed_bytes,
                        available_bytes: avail_bytes,
                    };
                    return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
                }
            }
        }

        let pp = part_path.clone();
        let total_opt = rec.summary.total_bytes;
        let file = match tokio::task::spawn_blocking(move || match claimed_file {
            Some(f) => configure_part_file(f, total_opt, effective_resume),
            None => prepare_part_file(&pp, total_opt, effective_resume),
        })
        .await
        {
            Ok(Ok(f)) => Arc::new(f),
            Ok(Err(err)) => {
                if claimed_fresh {
                    let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
                }
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            Err(e) => {
                return transition_error(
                    rec,
                    &CoreError::Internal(e.to_string()),
                    1,
                    &db,
                    &telemetry,
                    &events_tx,
                )
                .await;
            }
        };

        let mut parsed_url = match Url::parse(&rec.summary.url) {
            Ok(u) => u,
            Err(e) => {
                drop(file);
                return transition_error(
                    rec,
                    &CoreError::InvalidUrl(sanitize_error_text(&e.to_string())),
                    1,
                    &db,
                    &telemetry,
                    &events_tx,
                )
                .await;
            }
        };

        let is_ftp = matches!(parsed_url.scheme(), "ftp" | "ftps");
        if is_ftp {
            crate::net::auth::apply_basic_auth_header_to_ftp_url(&mut parsed_url, &rec.headers);
        }
        let download_result = if is_ftp {
            let checkpoint_dur = Duration::from_millis(cfg.checkpoint_interval_ms.max(100));
            let ftp_conns = max_connections_live.load(Ordering::Relaxed).clamp(1, 4);
            let total_bytes = rec.summary.total_bytes.unwrap_or(0);
            let current_offset = if effective_resume {
                if rec.summary.downloaded_bytes > 0 {
                    rec.summary.downloaded_bytes
                } else {
                    existing_part_len
                }
            } else {
                0
            };

            if ftp_use_segmented && current_offset < total_bytes {
                let pool = if let Some(spans) = validated_resume_spans {
                    Arc::new(SegmentPool::from_persisted(spans))
                } else if effective_resume && current_offset > 0 {
                    Arc::new(SegmentPool::from_persisted(build_prefix_resume_spans(
                        current_offset,
                        total_bytes,
                        ftp_conns,
                    )))
                } else {
                    let pool = Arc::new(SegmentPool::new_partitioned(total_bytes, ftp_conns));
                    let _ = db
                        .checkpoint_segments_async(id, 0, pool.snapshot_spans())
                        .await;
                    pool
                };
                telemetry.set_pool(Some(pool.clone()));

                let mut attempt = 0u32;
                let res: Result<(), CoreError> = loop {
                    if cancel.is_cancelled() {
                        break Err(CoreError::Cancelled);
                    }
                    let prev_dl = pool.total_downloaded_bytes();
                    let seg_res = download_ftp_segmented(
                        &parsed_url,
                        rec.ftp_mode,
                        eff_proxy,
                        Some(&vault),
                        file.clone(),
                        pool.clone(),
                        &limiter,
                        &telemetry,
                        &cancel,
                        Some(FtpCheckpoint {
                            db: &db,
                            download_id: id,
                            interval: checkpoint_dur,
                        }),
                        ftp_conns,
                        probed_ftp_session.take(),
                    )
                    .await;
                    if pool.total_downloaded_bytes() > prev_dl {
                        attempt = 0;
                    }
                    match seg_res {
                        Ok(()) => break Ok(()),
                        Err(CoreError::Cancelled) => break Err(CoreError::Cancelled),
                        Err(err) if err.is_retryable() && attempt < cfg.max_retries => {
                            attempt += 1;
                            if let Err(cancel_err) =
                                sleep_backoff(attempt, cfg.retry_base_delay_ms, &cancel).await
                            {
                                break Err(cancel_err);
                            }
                        }
                        Err(err) => break Err(err),
                    }
                };

                let spans = pool.snapshot_spans();
                let dl_bytes: u64 = spans.iter().map(|s| s.downloaded_bytes).sum();
                rec.summary.downloaded_bytes = dl_bytes;
                let file_for_finish = file.clone();
                let res_is_ok = res.is_ok();
                let sync_res = tokio::task::spawn_blocking(move || {
                    if res_is_ok {
                        clear_sparse_flag(&file_for_finish);
                    }
                    file_for_finish.sync_data()
                })
                .await
                .map_err(|e| CoreError::Internal(e.to_string()))
                .and_then(|r| r.map_err(CoreError::Io));
                if sync_res.is_ok() {
                    let _ = db.checkpoint_segments_async(id, dl_bytes, spans).await;
                }
                telemetry.set_pool(None);
                match res {
                    Ok(()) => sync_res,
                    Err(e) => Err(e),
                }
            } else {
                let mut current_offset = current_offset;
                let mut attempt = 0u32;

                let res: Result<(), CoreError> = loop {
                    if cancel.is_cancelled() {
                        break Err(CoreError::Cancelled);
                    }
                    let prev_offset = current_offset;
                    let ftp_res = download_ftp_with_session(
                        &parsed_url,
                        rec.ftp_mode,
                        current_offset,
                        eff_proxy,
                        Some(&vault),
                        file.clone(),
                        &limiter,
                        &telemetry,
                        &cancel,
                        Some(FtpCheckpoint {
                            db: &db,
                            download_id: id,
                            interval: checkpoint_dur,
                        }),
                        probed_ftp_session.take(),
                    )
                    .await;

                    current_offset = telemetry.downloaded_bytes.load(Ordering::Relaxed);
                    if current_offset > prev_offset {
                        attempt = 0;
                    }

                    match ftp_res {
                        Ok(final_off) => {
                            current_offset = final_off;
                            if let Some(expected_total) = rec.summary.total_bytes
                                && current_offset < expected_total
                            {
                                if attempt < cfg.max_retries {
                                    attempt += 1;
                                    if !rec.summary.resumable {
                                        current_offset = 0;
                                    }
                                    if let Err(cancel_err) =
                                        sleep_backoff(attempt, cfg.retry_base_delay_ms, &cancel)
                                            .await
                                    {
                                        break Err(cancel_err);
                                    }
                                    continue;
                                }
                                break Err(CoreError::Network(format!(
                                    "FTP transfer ended prematurely at {current_offset}/{expected_total} bytes"
                                )));
                            }
                            break Ok(());
                        }
                        Err(CoreError::Cancelled) => break Err(CoreError::Cancelled),
                        Err(err) if err.is_retryable() && attempt < cfg.max_retries => {
                            attempt += 1;
                            if current_offset > 0 && !rec.summary.resumable {
                                current_offset = 0;
                            }
                            if let Err(cancel_err) =
                                sleep_backoff(attempt, cfg.retry_base_delay_ms, &cancel).await
                            {
                                break Err(cancel_err);
                            }
                        }
                        Err(err) => break Err(err),
                    }
                };

                rec.summary.downloaded_bytes = current_offset;
                let file_clone = file.clone();
                let sync_res = sync_file_data_and_clear_sparse(file_clone, res.is_ok()).await;
                if sync_res.is_ok() {
                    let _ = db.update_download_if_exists_async(rec.clone()).await;
                }
                match res {
                    Ok(()) => sync_res,
                    Err(e) => Err(e),
                }
            }
        } else if use_segmented {
            let total_bytes = rec.summary.total_bytes.unwrap_or(0);
            let live_max = max_connections_live.load(Ordering::Relaxed).clamp(1, 32);
            let init_conns =
                (total_bytes / MIN_INITIAL_SEGMENT_BYTES).clamp(1, live_max as u64) as u32;
            let pool = if let Some(spans) = validated_resume_spans {
                Arc::new(SegmentPool::from_persisted(spans))
            } else {
                let pool = Arc::new(SegmentPool::new_partitioned(total_bytes, init_conns));
                let _ = db
                    .checkpoint_segments_async(id, 0, pool.snapshot_spans())
                    .await;
                pool
            };

            let allow_200_fallback = !effective_resume && rec.summary.downloaded_bytes == 0;
            telemetry.set_pool(Some(pool.clone()));
            let bulk_seg_client = build_bulk_client_for_proxy(
                eff_proxy,
                cfg.bulk_client.as_ref(),
                &cfg.extra_ca_der,
            )
            .unwrap_or_else(|_| client.clone());
            let seg_res = run_segmented_transfer(
                id,
                parsed_url.clone(),
                &rec,
                allow_200_fallback,
                &bulk_seg_client,
                eff_proxy,
                &vault,
                file.clone(),
                pool.clone(),
                &db,
                &limiter,
                &max_connections_live,
                &max_connections_notify,
                &cancel,
                &cfg,
            )
            .await;

            match seg_res {
                Ok(SegmentedOutcome::FallbackSingleStream) => {
                    telemetry.set_pool(None);
                    rec.summary.resumable = false;
                    rec.summary.downloaded_bytes = 0;
                    let _ = db.checkpoint_segments_async(id, 0, Vec::new()).await;
                    let _ = db.update_download_if_exists_async(rec.clone()).await;
                    let f_trunc = file.clone();
                    let _ = tokio::task::spawn_blocking(move || f_trunc.set_len(0)).await;

                    let res = run_single_stream_transfer(
                        parsed_url,
                        &rec,
                        &client,
                        eff_proxy,
                        &vault,
                        file.clone(),
                        &limiter,
                        &telemetry,
                        &cancel,
                        &cfg,
                        None,
                    )
                    .await;
                    rec.summary.downloaded_bytes =
                        telemetry.downloaded_bytes.load(Ordering::Relaxed);
                    let sync_res =
                        sync_file_data_and_clear_sparse(file.clone(), res.is_ok()).await;
                    match res {
                        Ok(()) => sync_res,
                        Err(e) => Err(e),
                    }
                }
                Ok(SegmentedOutcome::Completed) => {
                    let spans = pool.snapshot_spans();
                    let dl_bytes: u64 = spans.iter().map(|s| s.downloaded_bytes).sum();
                    rec.summary.downloaded_bytes = dl_bytes;
                    let file_for_finish = file.clone();
                    let sync_res = tokio::task::spawn_blocking(move || {
                        clear_sparse_flag(&file_for_finish);
                        file_for_finish.sync_data()
                    })
                    .await
                    .map_err(|e| CoreError::Internal(e.to_string()))
                    .and_then(|r| r.map_err(CoreError::Io));
                    if sync_res.is_ok() {
                        let _ = db.checkpoint_segments_async(id, dl_bytes, spans).await;
                    }
                    telemetry.set_pool(None);
                    sync_res
                }
                Err(err) => {
                    let spans = pool.snapshot_spans();
                    let dl_bytes: u64 = spans.iter().map(|s| s.downloaded_bytes).sum();
                    rec.summary.downloaded_bytes = dl_bytes;
                    if sync_file_data(file.clone()).await.is_ok() {
                        let _ = db.checkpoint_segments_async(id, dl_bytes, spans).await;
                    }
                    telemetry.set_pool(None);
                    Err(err)
                }
            }
        } else {
            // Single-stream fallback (non-resumable or unknown total_bytes): reuse warm `200 OK`
            // probe response stream when present to skip an extra HTTP GET roundtrip.
            let res = run_single_stream_transfer(
                parsed_url,
                &rec,
                &client,
                eff_proxy,
                &vault,
                file.clone(),
                &limiter,
                &telemetry,
                &cancel,
                &cfg,
                probed_http_stream.take(),
            )
            .await;
            rec.summary.downloaded_bytes = telemetry.downloaded_bytes.load(Ordering::Relaxed);
            let sync_res = sync_file_data_and_clear_sparse(file.clone(), res.is_ok()).await;
            match res {
                Ok(()) => sync_res,
                Err(e) => Err(e),
            }
        };

        // Explicitly close our `Arc<File>` handle before atomic rename or cleanup on Windows.
        drop(file);

        match download_result {
            Ok(()) => {}
            Err(CoreError::Cancelled) => {
                if !rec.summary.resumable {
                    let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
                    rec.summary.downloaded_bytes = 0;
                    telemetry.downloaded_bytes.store(0, Ordering::Relaxed);
                }
                return transition_paused(rec, &db, &telemetry, &events_tx).await;
            }
            Err(err) => {
                if !rec.summary.resumable {
                    let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
                    rec.summary.downloaded_bytes = 0;
                    telemetry.downloaded_bytes.store(0, Ordering::Relaxed);
                }
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
        }
        DownloadState::Downloading
    };
    (pre_scanning_state, part_path)
    };

    // 4. Transition -> Scanning (checksum verification + antivirus scan + atomic rename)
    rec.summary.state = DownloadState::Scanning;
    rec.summary.max_connections = max_connections_live.load(Ordering::Relaxed).clamp(1, 32);
    telemetry.set_state(DownloadState::Scanning);
    let _ = db
        .update_download_state_async(id, DownloadState::Scanning, None, None)
        .await;
    emit_state_changed(&events_tx, id, pre_scanning_state, &rec.summary);

    if let Some(expected) = &rec.summary.expected_checksum {
        let p_clone = part_path.clone();
        let algo = expected.algo;
        let hash_cancel = cancel.clone();
        let actual = match tokio::task::spawn_blocking(move || match algo {
            ChecksumAlgo::Sha256 => compute_sha256_file_cancellable(&p_clone, &hash_cancel),
            ChecksumAlgo::Md5 => compute_md5_file_cancellable(&p_clone, &hash_cancel),
        })
        .await
        {
            Ok(Ok(digest)) => digest,
            Ok(Err(CoreError::Cancelled)) => {
                return transition_paused(rec, &db, &telemetry, &events_tx).await;
            }
            Ok(Err(err)) => {
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            Err(e) => {
                return transition_error(
                    rec,
                    &CoreError::Internal(e.to_string()),
                    1,
                    &db,
                    &telemetry,
                    &events_tx,
                )
                .await;
            }
        };
        if !actual.eq_ignore_ascii_case(&expected.hex) {
            let err = CoreError::ChecksumMismatch {
                expected: expected.hex.clone(),
                actual,
            };
            return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
        }
    }

    if cfg.antivirus.enabled {
        match scan_file_cancellable(&cfg.antivirus, &part_path, &cancel).await {
            Ok(AntivirusScanOutcome::Clean | AntivirusScanOutcome::Skipped) => {}
            Ok(AntivirusScanOutcome::ThreatDetected {
                exit_code,
                quarantined_path,
                details,
            }) => {
                let err = CoreError::AntivirusThreat {
                    exit_code,
                    quarantined_path,
                    details,
                };
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            Ok(AntivirusScanOutcome::ScanError { exit_code, details }) => {
                let err = CoreError::AntivirusScanError { exit_code, details };
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
            Err(CoreError::Cancelled) => {
                return transition_paused(rec, &db, &telemetry, &events_tx).await;
            }
            Err(err) => {
                return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
            }
        }
    }

    let final_path = PathBuf::from(&rec.summary.save_dir).join(&rec.summary.filename);
    let pp_fin = part_path.clone();
    let fp_fin = final_path.clone();
    let motw_url = rec.summary.url.clone();
    let motw_ref = rec.summary.source_page_url.clone();
    let motw_ephemeral = rec.ephemeral_session;
    match tokio::task::spawn_blocking(move || {
        finalize_part_file(&pp_fin, &fp_fin)?;
        crate::storage::file::write_mark_of_the_web(
            &fp_fin,
            Some(&motw_url),
            motw_ref.as_deref(),
            motw_ephemeral,
        );
        Ok::<(), CoreError>(())
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            return transition_error(rec, &err, 1, &db, &telemetry, &events_tx).await;
        }
        Err(e) => {
            return transition_error(
                rec,
                &CoreError::Internal(e.to_string()),
                1,
                &db,
                &telemetry,
                &events_tx,
            )
            .await;
        }
    }

    transition_completed(rec, &db, &telemetry, &events_tx).await
}

#[allow(clippy::too_many_arguments)]
async fn probe_with_retry(
    client: &Client,
    url: &str,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    ftp_mode: FtpMode,
    proxy: Option<&ProxyConfig>,
    vault: &CredentialVault,
    cancel: &CancellationToken,
    max_retries: u32,
    base_delay_ms: u64,
) -> Result<(zing_ipc::ProbeResult, Option<FtpSession>, Option<reqwest::Response>), CoreError> {
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let probe_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CoreError::Cancelled),
            res = async {
                let mut parsed = parse_and_validate_url(url)?;
                if matches!(parsed.scheme(), "ftp" | "ftps") {
                    crate::net::auth::apply_basic_auth_header_to_ftp_url(&mut parsed, headers);
                    probe_ftp_with_session(&parsed, ftp_mode, proxy, Some(vault), cancel)
                        .await
                        .map(|(meta, sess)| (meta, sess, None))
                } else {
                    probe_url_with_context_and_stream(
                        client,
                        url,
                        headers,
                        cookies,
                        ftp_mode,
                        proxy,
                        Some(vault),
                    )
                    .await
                    .map(|(meta, stream)| (meta, None, stream))
                }
            } => res,
        };
        match probe_res {
            Ok(tuple) => return Ok(tuple),
            Err(err) if err.is_retryable() && attempt < max_retries => {
                attempt += 1;
                let shift = attempt.min(6);
                let delay = Duration::from_millis((base_delay_ms * (1u64 << shift)).min(5000));
                tokio::select! {
                    _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                    _ = tokio::time::sleep(delay) => {}
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn is_weak_etag(etag: &str) -> bool {
    let trimmed = etag.trim_start();
    trimmed.starts_with("W/") || trimmed.starts_with("w/")
}

fn has_matching_strong_resume_validator(
    stored: &DownloadSummary,
    probed: &zing_ipc::ProbeResult,
) -> bool {
    let etag_matches = match (stored.etag.as_deref(), probed.etag.as_deref()) {
        (Some(exp), Some(act)) if !is_weak_etag(exp) && !is_weak_etag(act) => exp == act,
        _ => false,
    };
    let lm_matches = match (
        stored.last_modified.as_deref(),
        probed.last_modified.as_deref(),
    ) {
        (Some(exp), Some(act)) => exp == act,
        _ => false,
    };
    etag_matches || lm_matches
}

fn validate_resume_metadata(
    stored: &DownloadSummary,
    probed: &zing_ipc::ProbeResult,
) -> Result<(), CoreError> {
    match (stored.total_bytes, probed.total_bytes) {
        (Some(exp_len), Some(act_len)) if exp_len != act_len => {
            return Err(CoreError::RemoteFileChanged {
                expected: format!("length={exp_len}"),
                actual: format!("length={act_len}"),
            });
        }
        (Some(exp_len), None) => {
            return Err(CoreError::RemoteFileChanged {
                expected: format!("length={exp_len}"),
                actual: "length=<missing>".to_string(),
            });
        }
        _ => {}
    }
    match (&stored.etag, &probed.etag) {
        (Some(exp_etag), Some(act_etag)) if exp_etag != act_etag => {
            return Err(CoreError::RemoteFileChanged {
                expected: format!("ETag={exp_etag}"),
                actual: format!("ETag={act_etag}"),
            });
        }
        (Some(exp_etag), None) => {
            return Err(CoreError::RemoteFileChanged {
                expected: format!("ETag={exp_etag}"),
                actual: "ETag=<missing>".to_string(),
            });
        }
        _ => {}
    }
    match (&stored.last_modified, &probed.last_modified) {
        (Some(exp_lm), Some(act_lm)) if exp_lm != act_lm => {
            return Err(CoreError::RemoteFileChanged {
                expected: format!("Last-Modified={exp_lm}"),
                actual: format!("Last-Modified={act_lm}"),
            });
        }
        (Some(exp_lm), None) => {
            return Err(CoreError::RemoteFileChanged {
                expected: format!("Last-Modified={exp_lm}"),
                actual: "Last-Modified=<missing>".to_string(),
            });
        }
        _ => {}
    }
    Ok(())
}

enum SegmentedOutcome {
    Completed,
    FallbackSingleStream,
}

enum WorkerErr {
    FallbackSingleStream,
    SteppedDown,
    Core(CoreError),
}

const STREAM_STALL_TIMEOUT: Duration = Duration::from_secs(12);

/// Parses an HTTP `Retry-After` header (integer delta-seconds or RFC 7231 HTTP-date) clamped
/// to `[100ms, 30_000ms]` so transient rate-limit sleeps remain responsive and bounded.
fn parse_retry_after(val: Option<&HeaderValue>) -> Option<Duration> {
    let raw = val?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        let ms = secs.saturating_mul(1000).clamp(100, 30_000);
        return Some(Duration::from_millis(ms));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let delta_ms = (dt.with_timezone(&Utc) - Utc::now())
            .num_milliseconds()
            .max(100) as u64;
        return Some(Duration::from_millis(delta_ms.clamp(100, 30_000)));
    }
    None
}

async fn ensure_no_active_overwrite_conflict(
    db: &StateDb,
    target_dir: &Path,
    desired_name: &str,
    policy: zing_ipc::ConflictPolicy,
    self_id: Uuid,
) -> Result<(), CoreError> {
    if policy == zing_ipc::ConflictPolicy::Overwrite {
        let candidate_final = target_dir.join(desired_name);
        let candidate_part = part_path_for(&candidate_final);
        if db
            .has_non_completed_by_part_path_async(
                candidate_part.to_string_lossy().into_owned(),
                self_id,
            )
            .await
            .unwrap_or(false)
        {
            return Err(CoreError::FileConflict {
                path: candidate_final.to_string_lossy().into_owned(),
            });
        }
    }
    Ok(())
}

async fn sync_file_data(file: Arc<std::fs::File>) -> Result<(), CoreError> {
    sync_file_data_and_clear_sparse(file, false).await
}

async fn sync_file_data_and_clear_sparse(
    file: Arc<std::fs::File>,
    clear_sparse: bool,
) -> Result<(), CoreError> {
    tokio::task::spawn_blocking(move || {
        if clear_sparse {
            clear_sparse_flag(&file);
        }
        file.sync_data()
    })
    .await
    .map_err(|e| CoreError::Internal(e.to_string()))?
    .map_err(CoreError::Io)
}

fn build_prefix_resume_spans(
    existing_len: u64,
    total_bytes: u64,
    max_connections: u32,
) -> Vec<SegmentSpan> {
    let mut spans = vec![SegmentSpan {
        index: 0,
        start_byte: 0,
        end_byte: existing_len,
        downloaded_bytes: existing_len,
        active: false,
    }];
    let remaining = total_bytes.saturating_sub(existing_len);
    let conns = if remaining > MIN_SPLIT_BYTES {
        max_connections.clamp(1, 32) as u64
    } else {
        1
    };
    let chunk = remaining / conns;
    let mut offset = existing_len;
    for i in 0..conns {
        let end = if i + 1 == conns {
            total_bytes
        } else {
            offset + chunk
        };
        spans.push(SegmentSpan {
            index: (i + 1) as u32,
            start_byte: offset,
            end_byte: end,
            downloaded_bytes: 0,
            active: false,
        });
        offset = end;
    }
    spans
}

struct WorkerSlotGuard {
    active_workers: Arc<AtomicU32>,
    worker_done: Arc<Notify>,
    already_decremented: bool,
}

impl Drop for WorkerSlotGuard {
    fn drop(&mut self) {
        if !self.already_decremented && self.active_workers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.worker_done.notify_waiters();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_segmented_transfer(
    id: uuid::Uuid,
    url: Url,
    rec: &PersistedDownload,
    allow_200_fallback: bool,
    client: &Client,
    proxy: Option<&ProxyConfig>,
    vault: &CredentialVault,
    file: Arc<std::fs::File>,
    pool: Arc<SegmentPool>,
    db: &StateDb,
    limiter: &HierarchicalLimiter,
    max_connections_live: &Arc<AtomicU32>,
    max_connections_notify: &Arc<Notify>,
    cancel: &CancellationToken,
    cfg: &SupervisorConfig,
) -> Result<SegmentedOutcome, CoreError> {
    if pool.all_complete() {
        return Ok(SegmentedOutcome::Completed);
    }

    let internal_cancel = cancel.child_token();
    let tracker = TaskTracker::new();
    let (err_tx, mut err_rx) = tokio::sync::mpsc::channel::<WorkerErr>(32);

    let active_workers = Arc::new(AtomicU32::new(0));
    let worker_done = Arc::new(Notify::new());
    let initial_cap = max_connections_live.load(Ordering::Relaxed).clamp(1, 32);
    let effective_max_conns = Arc::new(AtomicU32::new(initial_cap));
    let last_step_down_ms = Arc::new(AtomicU64::new(0));
    let expected_total = rec.summary.total_bytes;
    let if_range = rec
        .summary
        .etag
        .as_deref()
        .filter(|e| !is_weak_etag(e))
        .map(str::to_string)
        .or_else(|| rec.summary.last_modified.clone());
    let mut base_headers = apply_request_headers(HeaderMap::new(), &rec.headers, &rec.cookies, &url);
    if let Some(ref ir) = if_range
        && let Ok(hv) = HeaderValue::from_str(ir)
    {
        base_headers.insert(IF_RANGE, hv);
    }
    let shared_worker = Arc::new(SegmentWorkerShared {
        url,
        base_headers,
        proxy: proxy.cloned(),
        expected_total,
        allow_200_fallback,
        client: client.clone(),
        vault: vault.clone(),
        file: file.clone(),
        pool: pool.clone(),
        limiter: limiter.clone(),
        max_retries: cfg.max_retries,
        retry_base_ms: cfg.retry_base_delay_ms,
        effective_max_conns: effective_max_conns.clone(),
        active_workers: active_workers.clone(),
        worker_done: worker_done.clone(),
        step_down_mu: std::sync::Mutex::new(()),
        transfer_started: Instant::now(),
        last_step_down_ms,
    });

    let spawn_one_worker = |initial_seg: Option<Arc<ActiveSegment>>| {
        active_workers.fetch_add(1, Ordering::AcqRel);
        let guard = WorkerSlotGuard {
            active_workers: active_workers.clone(),
            worker_done: worker_done.clone(),
            already_decremented: false,
        };

        let shared = shared_worker.clone();
        let worker_cancel = internal_cancel.clone();
        let err_tx = err_tx.clone();
        let max_conns = max_connections_live.clone();
        let eff_conns = effective_max_conns.clone();
        let active_cnt = active_workers.clone();

        tracker.spawn(async move {
            let mut slot_guard = guard;
            let mut current_seg = initial_seg;
            // Hoist 256 KiB write slab across stolen segments so work-stealing never reallocates.
            let mut slab = Vec::with_capacity(WRITE_SLAB_BYTES);
            loop {
                let seg = match current_seg.take() {
                    Some(s) => s,
                    None => {
                        let desired = max_conns
                            .load(Ordering::Relaxed)
                            .clamp(1, 32)
                            .min(eff_conns.load(Ordering::Acquire).clamp(1, 32));
                        // Atomically claim a connection-reduction exit slot so two finishing
                        // workers can never both observe `active > desired` and both exit.
                        if active_cnt
                            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                                if cur > desired { Some(cur - 1) } else { None }
                            })
                            .is_ok()
                        {
                            slot_guard.already_decremented = true;
                            break;
                        }
                        match shared.pool.acquire_next_segment() {
                            Some(next) => next,
                            None => break,
                        }
                    }
                };

                slab.clear();
                match run_segment_worker(&shared, &seg, &mut slab, &worker_cancel).await {
                    Ok(()) => {}
                    Err(WorkerErr::SteppedDown) => {
                        slot_guard.already_decremented = true;
                        break;
                    }
                    Err(err) => {
                        let _ = err_tx.send(err).await;
                        worker_cancel.cancel();
                        break;
                    }
                }

                if worker_cancel.is_cancelled() {
                    break;
                }
            }
        });
    };

    let desired = max_connections_live.load(Ordering::Relaxed).clamp(1, 32);
    let incomplete = pool.incomplete_segments();
    let remaining_total: u64 = incomplete
        .iter()
        .map(|s| s.current_end().saturating_sub(s.current_committed()))
        .sum();
    let max_useful = ((remaining_total / MIN_SPLIT_BYTES).max(1) as usize)
        .max(incomplete.len().min(desired as usize));
    let worker_count = (desired as usize).min(max_useful).max(1);
    for _ in 0..worker_count {
        let initial_seg = pool.pop_unclaimed_segment();
        spawn_one_worker(initial_seg);
    }

    // Periodic crash-safe checkpointing: skip unchanged bytes, commit SQLite at `checkpoint_dur`,
    // and issue physical `sync_data()` every 5th checkpoint (unconditional `sync_data()` still
    // runs on pause, cancel, error, and completion immediately after this loop).
    let checkpoint_dur = Duration::from_millis(cfg.checkpoint_interval_ms.max(100));
    let mut checkpoint_ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + checkpoint_dur,
        checkpoint_dur,
    );
    checkpoint_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_checkpointed_bytes: u64 = pool.total_downloaded_bytes();
    let mut first_error: Option<CoreError> = None;
    let mut fallback_single_stream = false;

    loop {
        if active_workers.load(Ordering::Acquire) == 0 {
            if !internal_cancel.is_cancelled()
                && !pool.all_complete()
                && let Some(seg) = pool.acquire_next_segment()
            {
                spawn_one_worker(Some(seg));
                continue;
            }
            break;
        }
        tokio::select! {
            _ = worker_done.notified() => {
                if active_workers.load(Ordering::Acquire) == 0 {
                    if !internal_cancel.is_cancelled()
                        && !pool.all_complete()
                        && let Some(seg) = pool.acquire_next_segment()
                    {
                        spawn_one_worker(Some(seg));
                        continue;
                    }
                    break;
                }
            }
            _ = max_connections_notify.notified() => {
                if !internal_cancel.is_cancelled() && !pool.all_complete() {
                    let user_cap = max_connections_live.load(Ordering::Relaxed).clamp(1, 32);
                    effective_max_conns.store(user_cap, Ordering::Release);
                    let current = active_workers.load(Ordering::Acquire);
                    if user_cap > current {
                        for _ in current..user_cap {
                            if let Some(seg) = pool.acquire_next_segment() {
                                spawn_one_worker(Some(seg));
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
            maybe_err = err_rx.recv() => {
                if let Some(err) = maybe_err {
                    match err {
                        WorkerErr::FallbackSingleStream => {
                            fallback_single_stream = true;
                        }
                        WorkerErr::SteppedDown => continue,
                        WorkerErr::Core(core_err) => {
                            if first_error.is_none() && !matches!(core_err, CoreError::Cancelled) {
                                first_error = Some(core_err);
                            }
                        }
                    }
                    internal_cancel.cancel();
                }
            }
            _ = checkpoint_ticker.tick() => {
                let dl_bytes = pool.total_downloaded_bytes();
                if dl_bytes != last_checkpointed_bytes {
                    let spans = pool.snapshot_spans();
                    let snapshot_bytes: u64 = spans.iter().map(|s| s.downloaded_bytes).sum();
                    if sync_file_data(file.clone()).await.is_ok() {
                        let _ = db.checkpoint_segments_async(id, snapshot_bytes, spans).await;
                        last_checkpointed_bytes = snapshot_bytes;
                    }
                }
            }
        }
    }

    drop(err_tx);
    tracker.close();
    tracker.wait().await;

    while let Ok(err) = err_rx.try_recv() {
        match err {
            WorkerErr::FallbackSingleStream => {
                fallback_single_stream = true;
            }
            WorkerErr::SteppedDown => {}
            WorkerErr::Core(core_err) => {
                if first_error.is_none() && !matches!(core_err, CoreError::Cancelled) {
                    first_error = Some(core_err);
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }
    if fallback_single_stream {
        return Ok(SegmentedOutcome::FallbackSingleStream);
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    if !pool.all_complete() {
        return Err(CoreError::Internal(
            "workers exited before all segments completed".to_string(),
        ));
    }

    Ok(SegmentedOutcome::Completed)
}

struct SegmentWorkerShared {
    url: Url,
    base_headers: HeaderMap,
    proxy: Option<ProxyConfig>,
    expected_total: Option<u64>,
    allow_200_fallback: bool,
    client: Client,
    vault: CredentialVault,
    file: Arc<std::fs::File>,
    pool: Arc<SegmentPool>,
    limiter: HierarchicalLimiter,
    max_retries: u32,
    retry_base_ms: u64,
    effective_max_conns: Arc<AtomicU32>,
    active_workers: Arc<AtomicU32>,
    worker_done: Arc<Notify>,
    step_down_mu: std::sync::Mutex<()>,
    transfer_started: Instant,
    last_step_down_ms: Arc<AtomicU64>,
}

async fn run_segment_worker(
    shared: &SegmentWorkerShared,
    seg: &Arc<ActiveSegment>,
    slab: &mut Vec<u8>,
    cancel: &CancellationToken,
) -> Result<(), WorkerErr> {
    struct ActiveGuard<'a>(&'a ActiveSegment);
    impl Drop for ActiveGuard<'_> {
        fn drop(&mut self) {
            self.0.set_active(false);
        }
    }

    let url = &shared.url;
    let expected_total = shared.expected_total;
    let allow_200_fallback = shared.allow_200_fallback;
    let client = &shared.client;
    let proxy = shared.proxy.as_ref();
    let vault = &shared.vault;
    let file = &shared.file;
    let pool = shared.pool.as_ref();
    let limiter = &shared.limiter;
    let max_retries = shared.max_retries;
    let retry_base_ms = shared.retry_base_ms;

    seg.set_active(true);
    let _active_guard = ActiveGuard(seg);

    let mut attempt = 0u32;
    let mut last_speed_tick = Instant::now();
    let mut bytes_since_tick = 0u64;

    loop {
        if cancel.is_cancelled() {
            return Err(WorkerErr::Core(CoreError::Cancelled));
        }

        let Some((req_start, req_end)) = seg.next_request_range() else {
            return Ok(());
        };

        let mut headers = shared.base_headers.clone();
        let range_val = format!("bytes={req_start}-{}", req_end - 1);
        if let Ok(hv) = HeaderValue::from_str(&range_val) {
            headers.insert(RANGE, hv);
        }

        let resp_res =
            send_http_with_auth(client, Method::GET, url, headers, proxy, Some(vault)).await;
        let resp = match resp_res {
            Ok(r) => r,
            Err(err) => {
                if err.is_retryable() && attempt < max_retries {
                    if let Some(host) = url.host_str() {
                        crate::net::proxy::invalidate_dns_cache(host);
                    }
                    attempt += 1;
                    sleep_backoff(attempt, retry_base_ms, cancel)
                        .await
                        .map_err(WorkerErr::Core)?;
                    continue;
                }
                return Err(WorkerErr::Core(err));
            }
        };

        let status = resp.status();
        if status == StatusCode::OK {
            if allow_200_fallback && pool.total_downloaded_bytes() == 0 {
                return Err(WorkerErr::FallbackSingleStream);
            }
            // Server ignored Range / If-Range failed and sent full entity!
            return Err(WorkerErr::Core(CoreError::RemoteFileChanged {
                expected: "206 Partial Content".to_string(),
                actual: "200 OK".to_string(),
            }));
        }
        if status != StatusCode::PARTIAL_CONTENT {
            let is_rate_limited = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            );
            if is_rate_limited {
                // Step down concurrency at most once per 1 s cooldown (halving toward 1).
                // Offset by +1000ms so an immediate 429 at t=0 triggers step-down without waiting 1s.
                let now_ms = shared.transfer_started.elapsed().as_millis() as u64 + 1000;
                let prev_step = shared.last_step_down_ms.load(Ordering::Relaxed);
                if now_ms.saturating_sub(prev_step) >= 1000
                    && shared
                        .last_step_down_ms
                        .compare_exchange(prev_step, now_ms, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                {
                    let _ = shared.effective_max_conns.try_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |cur| if cur > 1 { Some((cur / 2).max(1)) } else { None },
                    );
                }
                let target = shared.effective_max_conns.load(Ordering::Acquire).clamp(1, 32);
                if let Ok(_sd_guard) = shared.step_down_mu.lock()
                    && shared.active_workers.load(Ordering::Acquire) > target
                {
                    shared.pool.requeue_segment(seg.clone());
                    shared.active_workers.fetch_sub(1, Ordering::AcqRel);
                    shared.worker_done.notify_one();
                    return Err(WorkerErr::SteppedDown);
                }
            }

            let err = CoreError::HttpStatus {
                status: status.as_u16(),
                message: status.canonical_reason().unwrap_or("HTTP error").to_string(),
            };
            let effective_max_retries = if is_rate_limited {
                max_retries.saturating_add(4)
            } else {
                max_retries
            };
            if err.is_retryable() && attempt < effective_max_retries {
                attempt += 1;
                if is_rate_limited
                    && let Some(delay) = parse_retry_after(resp.headers().get(RETRY_AFTER))
                {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(WorkerErr::Core(CoreError::Cancelled)),
                        _ = tokio::time::sleep(delay) => {}
                    }
                } else {
                    sleep_backoff(attempt, retry_base_ms, cancel)
                        .await
                        .map_err(WorkerErr::Core)?;
                }
                continue;
            }
            return Err(WorkerErr::Core(err));
        }

        crate::link_refresh::validate_identity_content_encoding(resp.headers())
            .map_err(WorkerErr::Core)?;

        // Validate `Content-Range` on every 206 response before writing any bytes.
        let cr_raw = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok());
        if cr_raw.is_none() && allow_200_fallback && pool.total_downloaded_bytes() == 0 {
            return Err(WorkerErr::FallbackSingleStream);
        }
        let Some(cr) = cr_raw.and_then(parse_content_range) else {
            return Err(WorkerErr::Core(CoreError::RemoteFileChanged {
                expected: format!("valid Content-Range starting at {req_start}"),
                actual: cr_raw.unwrap_or("<missing Content-Range>").to_string(),
            }));
        };
        if cr.start != req_start {
            return Err(WorkerErr::Core(CoreError::RemoteFileChanged {
                expected: format!("Content-Range start={req_start}"),
                actual: format!("Content-Range start={}", cr.start),
            }));
        }
        if let (Some(exp_total), Some(act_total)) = (expected_total, cr.total)
            && exp_total != act_total
        {
            return Err(WorkerErr::Core(CoreError::RemoteFileChanged {
                expected: format!("Content-Range total={exp_total}"),
                actual: format!("Content-Range total={act_total}"),
            }));
        }
        if let Some(exp_total) = expected_total
            && cr.end_inclusive >= exp_total
        {
            return Err(WorkerErr::Core(CoreError::RemoteFileChanged {
                expected: format!("Content-Range end < {exp_total}"),
                actual: format!("Content-Range end={}", cr.end_inclusive),
            }));
        }
        let req_end_inclusive = req_end.saturating_sub(1);
        let server_overran_range = cr.end_inclusive > req_end_inclusive;

        // Stream chunks and double-buffer 256 KiB slabs so TCP reads overlap with previous disk write.
        let mut stream = resp.bytes_stream();
        let mut stream_error: Option<CoreError> = None;
        slab.clear();
        let mut spare_slab: Option<Vec<u8>> = None;
        let mut in_flight_write: Option<tokio::task::JoinHandle<Result<(Vec<u8>, usize), CoreError>>> =
            None;
        let mut in_flight_bytes: u64 = 0;

        loop {
            let next_item = tokio::select! {
                _ = cancel.cancelled() => {
                    let in_flight_ok = finish_in_flight_write(
                        &mut in_flight_write,
                        &mut in_flight_bytes,
                        &mut spare_slab,
                        seg,
                    )
                    .await
                    .is_ok();
                    if in_flight_ok && !slab.is_empty() {
                        let _ = flush_slab_async(file, seg, slab).await;
                    }
                    return Err(WorkerErr::Core(CoreError::Cancelled));
                }
                timed = tokio::time::timeout(STREAM_STALL_TIMEOUT, stream.next()) => {
                    match timed {
                        Ok(item) => item,
                        Err(_) => {
                            stream_error = Some(CoreError::Network(
                                "segment stream stalled for 12s; reconnecting".to_string(),
                            ));
                            break;
                        }
                    }
                }
            };

            match next_item {
                Some(Ok(chunk)) => {
                    if !chunk.is_empty() {
                        // Stop immediately if our segment has no remaining budget (whether stolen
                        // by work-stealing or because a server ignored the Range end and streamed
                        // past `req_end`). Compliant servers yield `None` EOF right after the final
                        // range byte without hitting this branch, preserving HTTP/1.1 keep-alive.
                        let remaining_allowed = seg
                            .current_end()
                            .saturating_sub(seg.current_committed() + in_flight_bytes + slab.len() as u64);
                        if remaining_allowed == 0 {
                            break;
                        }
                        let take = (chunk.len() as u64).min(remaining_allowed) as usize;
                        attempt = 0; // Reset retry budget only after actual forward progress
                        if let Err(err) = limiter.acquire(take, cancel).await {
                            let in_flight_ok = finish_in_flight_write(
                                &mut in_flight_write,
                                &mut in_flight_bytes,
                                &mut spare_slab,
                                seg,
                            )
                            .await
                            .is_ok();
                            if in_flight_ok && !slab.is_empty() {
                                let _ = flush_slab_async(file, seg, slab).await;
                            }
                            return Err(WorkerErr::Core(err));
                        }

                        bytes_since_tick += take as u64;
                        let elapsed = last_speed_tick.elapsed().as_secs_f64();
                        if elapsed >= 0.05 {
                            seg.update_speed_sample((bytes_since_tick as f64 / elapsed) as u64);
                            bytes_since_tick = 0;
                            last_speed_tick = Instant::now();
                        }

                        // Fill slab strictly up to `WRITE_SLAB_BYTES` so Vec capacity never doubles to 512 KiB.
                        let mut src = &chunk[..take];
                        let mut stolen_done = false;
                        while !src.is_empty() {
                            let room = WRITE_SLAB_BYTES.saturating_sub(slab.len());
                            let copy_len = src.len().min(room);
                            slab.extend_from_slice(&src[..copy_len]);
                            src = &src[copy_len..];
                            if slab.len() >= WRITE_SLAB_BYTES {
                                finish_in_flight_write(
                                    &mut in_flight_write,
                                    &mut in_flight_bytes,
                                    &mut spare_slab,
                                    seg,
                                )
                                .await
                                .map_err(WorkerErr::Core)?;
                                if seg.current_end() < req_end && seg.is_complete() {
                                    stolen_done = true;
                                    break;
                                }
                                let (handle_opt, reserved_bytes) =
                                    submit_slab_write(file, seg, slab, &mut spare_slab);
                                in_flight_write = handle_opt;
                                in_flight_bytes = reserved_bytes;
                                if in_flight_bytes == 0 && seg.current_end() < req_end && seg.is_complete() {
                                    stolen_done = true;
                                    break;
                                }
                            }
                        }

                        if stolen_done
                            || ((seg.current_end() < req_end || server_overran_range)
                                && (take as u64) >= remaining_allowed)
                        {
                            break;
                        }
                    }
                }
                Some(Err(e)) => {
                    stream_error = Some(CoreError::Network(sanitize_error_text(&e.to_string())));
                    break;
                }
                None => break,
            }
        }

        finish_in_flight_write(
            &mut in_flight_write,
            &mut in_flight_bytes,
            &mut spare_slab,
            seg,
        )
        .await
        .map_err(WorkerErr::Core)?;

        if !slab.is_empty() {
            flush_slab_async(file, seg, slab)
                .await
                .map_err(WorkerErr::Core)?;
        }

        drop(stream);

        if seg.is_complete() {
            // Yield once so hyper's background HTTP/1.1 driver returns the idle keep-alive
            // socket to reqwest's pool before this worker checks out a connection for a stolen range.
            tokio::task::yield_now().await;
            return Ok(());
        }

        if let Some(err) = stream_error {
            if attempt < max_retries {
                attempt += 1;
                sleep_backoff(attempt, retry_base_ms, cancel)
                    .await
                    .map_err(WorkerErr::Core)?;
                continue;
            }
            return Err(WorkerErr::Core(err));
        }

        // Stream ended cleanly before `seg.end` (e.g. server closed connection early): retry from committed offset.
        if attempt < max_retries {
            attempt += 1;
            sleep_backoff(attempt, retry_base_ms, cancel)
                .await
                .map_err(WorkerErr::Core)?;
            continue;
        }
        return Err(WorkerErr::Core(CoreError::Network(
            "remote stream ended prematurely before segment completion".to_string(),
        )));
    }
}

fn submit_slab_write(
    file: &Arc<std::fs::File>,
    seg: &ActiveSegment,
    slab: &mut Vec<u8>,
    spare_slab: &mut Option<Vec<u8>>,
) -> (
    Option<tokio::task::JoinHandle<Result<(Vec<u8>, usize), CoreError>>>,
    u64,
) {
    if slab.is_empty() {
        return (None, 0);
    }
    let Some((offset, allowed)) = seg.reserve_write(slab.len()) else {
        slab.clear();
        return (None, 0);
    };
    let next_buf = spare_slab
        .take()
        .unwrap_or_else(|| Vec::with_capacity(WRITE_SLAB_BYTES));
    let buf = std::mem::replace(slab, next_buf);
    let file_clone = file.clone();
    let handle = tokio::task::spawn_blocking(move || {
        write_all_at(&file_clone, offset, &buf[..allowed]).map_err(CoreError::Io)?;
        Ok((buf, allowed))
    });
    (Some(handle), allowed as u64)
}

async fn finish_in_flight_write(
    in_flight_write: &mut Option<tokio::task::JoinHandle<Result<(Vec<u8>, usize), CoreError>>>,
    in_flight_bytes: &mut u64,
    spare_slab: &mut Option<Vec<u8>>,
    seg: &ActiveSegment,
) -> Result<(), CoreError> {
    let Some(handle) = in_flight_write.take() else {
        return Ok(());
    };
    *in_flight_bytes = 0;
    match handle.await {
        Ok(Ok((mut recycled, allowed))) => {
            recycled.clear();
            if spare_slab.is_none() {
                *spare_slab = Some(recycled);
            }
            seg.commit_write(allowed);
            Ok(())
        }
        Ok(Err(err)) => {
            seg.rollback_reserved();
            Err(err)
        }
        Err(join_err) => {
            seg.rollback_reserved();
            Err(CoreError::Internal(join_err.to_string()))
        }
    }
}

async fn flush_slab_async(
    file: &Arc<std::fs::File>,
    seg: &ActiveSegment,
    slab: &mut Vec<u8>,
) -> Result<(), CoreError> {
    if slab.is_empty() {
        return Ok(());
    }
    let Some((offset, allowed)) = seg.reserve_write(slab.len()) else {
        slab.clear();
        return Ok(());
    };
    let buf = std::mem::take(slab);
    let file_clone = file.clone();
    let (write_res, mut returned) = tokio::task::spawn_blocking(move || {
        let res = write_all_at(&file_clone, offset, &buf[..allowed]);
        (res, buf)
    })
    .await
    .map_err(|e| {
        seg.rollback_reserved();
        CoreError::Internal(e.to_string())
    })?;
    returned.clear();
    *slab = returned;
    if let Err(e) = write_res {
        seg.rollback_reserved();
        return Err(CoreError::Io(e));
    }
    seg.commit_write(allowed);
    Ok(())
}

async fn write_slab_at_async(
    file: &Arc<std::fs::File>,
    offset: u64,
    slab: &mut Vec<u8>,
) -> Result<u64, CoreError> {
    let len = slab.len();
    if len == 0 {
        return Ok(0);
    }
    let buf = std::mem::take(slab);
    let file_clone = file.clone();
    let (write_res, mut returned) = tokio::task::spawn_blocking(move || {
        let res = write_all_at(&file_clone, offset, &buf);
        (res, buf)
    })
    .await
    .map_err(|e| CoreError::Internal(e.to_string()))?;
    returned.clear();
    *slab = returned;
    write_res.map_err(CoreError::Io)?;
    Ok(len as u64)
}

#[allow(clippy::too_many_arguments)]
async fn run_single_stream_transfer(
    url: Url,
    rec: &PersistedDownload,
    client: &Client,
    proxy: Option<&ProxyConfig>,
    vault: &CredentialVault,
    file: Arc<std::fs::File>,
    limiter: &HierarchicalLimiter,
    telemetry: &Arc<ActiveTelemetry>,
    cancel: &CancellationToken,
    cfg: &SupervisorConfig,
    mut initial_response: Option<reqwest::Response>,
) -> Result<(), CoreError> {
    struct ActiveConnGuard<'a>(&'a ActiveTelemetry);
    impl Drop for ActiveConnGuard<'_> {
        fn drop(&mut self) {
            self.0.active_connections.store(0, Ordering::Relaxed);
        }
    }

    telemetry.active_connections.store(1, Ordering::Relaxed);
    let _conn_guard = ActiveConnGuard(telemetry);
    let mut attempt = 0u32;

    let res = loop {
        if cancel.is_cancelled() {
            break Err(CoreError::Cancelled);
        }

        let resp = if let Some(warm_resp) = initial_response.take() {
            warm_resp
        } else {
            let headers = apply_request_headers(HeaderMap::new(), &rec.headers, &rec.cookies, &url);
            match send_http_with_auth(client, Method::GET, &url, headers, proxy, Some(vault)).await {
                Ok(r) => r,
                Err(err) => {
                    if err.is_retryable() && attempt < cfg.max_retries {
                        if let Some(host) = url.host_str() {
                            crate::net::proxy::invalidate_dns_cache(host);
                        }
                        attempt += 1;
                        sleep_backoff(attempt, cfg.retry_base_delay_ms, cancel).await?;
                        continue;
                    }
                    break Err(err);
                }
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let err = CoreError::HttpStatus {
                status: status.as_u16(),
                message: status.canonical_reason().unwrap_or("HTTP error").to_string(),
            };
            if err.is_retryable() && attempt < cfg.max_retries {
                attempt += 1;
                sleep_backoff(attempt, cfg.retry_base_delay_ms, cancel).await?;
                continue;
            }
            break Err(err);
        }

        let expected_total = rec.summary.total_bytes.or_else(|| resp.content_length());
        let mut offset = 0u64;
        telemetry.downloaded_bytes.store(0, Ordering::Relaxed);
        let mut slab = Vec::with_capacity(WRITE_SLAB_BYTES);
        let mut stream = resp.bytes_stream();
        let mut stream_err = None;

        loop {
            let item = tokio::select! {
                _ = cancel.cancelled() => {
                    stream_err = Some(CoreError::Cancelled);
                    break;
                }
                next = stream.next() => next,
            };

            match item {
                Some(Ok(chunk)) => {
                    if !chunk.is_empty() {
                        limiter.acquire(chunk.len(), cancel).await?;
                        let mut src = &chunk[..];
                        while !src.is_empty() {
                            let room = WRITE_SLAB_BYTES.saturating_sub(slab.len());
                            let copy_len = src.len().min(room);
                            slab.extend_from_slice(&src[..copy_len]);
                            src = &src[copy_len..];
                            if slab.len() >= WRITE_SLAB_BYTES {
                                let written = write_slab_at_async(&file, offset, &mut slab).await?;
                                offset += written;
                                telemetry.downloaded_bytes.store(offset, Ordering::Relaxed);
                            }
                        }
                    }
                }
                Some(Err(e)) => {
                    stream_err = Some(CoreError::Network(sanitize_error_text(&e.to_string())));
                    break;
                }
                None => break,
            }
        }

        if let Some(err) = stream_err {
            if matches!(err, CoreError::Cancelled) {
                break Err(err);
            }
            if attempt < cfg.max_retries {
                attempt += 1;
                sleep_backoff(attempt, cfg.retry_base_delay_ms, cancel).await?;
                continue;
            }
            break Err(err);
        }

        if !slab.is_empty() {
            let written = write_slab_at_async(&file, offset, &mut slab).await?;
            offset += written;
            telemetry.downloaded_bytes.store(offset, Ordering::Relaxed);
        }
        if let Some(expected) = expected_total
            && offset < expected
        {
            if attempt < cfg.max_retries {
                attempt += 1;
                sleep_backoff(attempt, cfg.retry_base_delay_ms, cancel).await?;
                continue;
            }
            break Err(CoreError::Network(format!(
                "truncated single-stream transfer: received {offset} of {expected} bytes"
            )));
        }
        let f_len = file.clone();
        tokio::task::spawn_blocking(move || f_len.set_len(offset))
            .await
            .map_err(|e| CoreError::Internal(e.to_string()))?
            .map_err(CoreError::Io)?;
        break Ok(());
    };

    telemetry.active_connections.store(0, Ordering::Relaxed);
    res
}

async fn sleep_backoff(
    attempt: u32,
    base_delay_ms: u64,
    cancel: &CancellationToken,
) -> Result<(), CoreError> {
    let shift = attempt.min(6);
    let base = (base_delay_ms.saturating_mul(1u64 << shift)).min(5000);
    // Add deterministic-free ±20% jitter so concurrent workers do not retry in lockstep.
    let jitter_pct = u64::from(Uuid::now_v7().as_bytes()[15] % 41); // 0..=40 -> 80%..=120%
    let jittered = (base.saturating_mul(80 + jitter_pct) / 100).min(5000);
    let delay = Duration::from_millis(jittered);
    tokio::select! {
        _ = cancel.cancelled() => Err(CoreError::Cancelled),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}

async fn finalize_pending_sync_commit(
    db: &StateDb,
    events_tx: &broadcast::Sender<ServerEvent>,
    summary: &DownloadSummary,
    pending: PendingSyncCommit,
) {
    let Ok(Some(mut item)) = db.get_sync_item_async(pending.sync_item_id).await else {
        return;
    };
    if item.last_download_id != Some(summary.id) {
        return;
    }

    if summary.state == DownloadState::Completed {
        item.last_etag = summary.etag.clone().or(pending.etag);
        item.last_modified = summary.last_modified.clone().or(pending.last_modified);
        item.last_content_length = summary.total_bytes.or(pending.content_length);
        if item.filename.is_none() && !summary.filename.is_empty() {
            item.filename = Some(summary.filename.clone());
        }
        item.last_status = "updated".to_string();
        item.last_error = None;
    } else if summary.state == DownloadState::Error {
        item.last_status = "error".to_string();
        item.last_error = summary.error.as_ref().map(|e| e.message.clone());
    }

    let _ = db.upsert_sync_item_async(item.clone()).await;
    let _ = events_tx.send(ServerEvent::SyncUpdated { item });
}

async fn transition_paused(
    mut rec: PersistedDownload,
    db: &StateDb,
    telemetry: &ActiveTelemetry,
    _events_tx: &broadcast::Sender<ServerEvent>,
) -> (DownloadSummary, DownloadState) {
    let prev = rec.summary.state;
    rec.summary.state = DownloadState::Paused;
    rec.summary.active_connections = 0;
    rec.summary.speed_bps = 0;
    rec.summary.eta_seconds = None;
    let _ = db
        .update_downloaded_bytes_async(rec.summary.id, rec.summary.downloaded_bytes)
        .await;
    let _ = db
        .update_download_state_async(rec.summary.id, DownloadState::Paused, None, None)
        .await;
    telemetry.speed_bps.store(0, Ordering::Relaxed);
    telemetry.set_eta_seconds(None);
    telemetry.set_state(DownloadState::Paused);
    (rec.summary.clone(), prev)
}

async fn transition_error(
    mut rec: PersistedDownload,
    err: &CoreError,
    attempts: u32,
    db: &StateDb,
    telemetry: &ActiveTelemetry,
    _events_tx: &broadcast::Sender<ServerEvent>,
) -> (DownloadSummary, DownloadState) {
    let prev = rec.summary.state;
    let raw_info = err.to_error_info(attempts);
    let info = if rec.ephemeral_session {
        crate::storage::db::redact_error_for_ephemeral(&raw_info)
    } else {
        raw_info
    };
    rec.summary.state = DownloadState::Error;
    rec.summary.error = Some(info.clone());
    rec.summary.active_connections = 0;
    rec.summary.speed_bps = 0;
    rec.summary.eta_seconds = None;
    // Commit state + error metadata to SQLite BEFORE exposing terminal state via telemetry/events.
    let _ = db
        .update_download_state_async(rec.summary.id, DownloadState::Error, Some(info), None)
        .await;
    telemetry.speed_bps.store(0, Ordering::Relaxed);
    telemetry.set_eta_seconds(None);
    telemetry.set_state(DownloadState::Error);
    (rec.summary.clone(), prev)
}

async fn transition_completed(
    mut rec: PersistedDownload,
    db: &StateDb,
    telemetry: &ActiveTelemetry,
    _events_tx: &broadcast::Sender<ServerEvent>,
) -> (DownloadSummary, DownloadState) {
    let prev = rec.summary.state;
    let completed_ms = Utc::now().timestamp_millis();
    rec.summary.state = DownloadState::Completed;
    rec.summary.completed_at_ms = Some(completed_ms);
    if let Some(tot) = rec.summary.total_bytes {
        rec.summary.downloaded_bytes = tot;
    }
    rec.summary.active_connections = 0;
    rec.summary.speed_bps = 0;
    rec.summary.eta_seconds = None;
    rec.summary.error = None;
    // Commit terminal summary to SQLite BEFORE exposing Completed via telemetry/events
    // using a targeted UPDATE so DPAPI blobs are not re-encrypted on completion.
    let _ = db
        .mark_download_completed_async(
            rec.summary.id,
            rec.summary.total_bytes,
            rec.summary.downloaded_bytes,
            completed_ms,
        )
        .await;
    telemetry.speed_bps.store(0, Ordering::Relaxed);
    telemetry.set_eta_seconds(None);
    telemetry.set_state(DownloadState::Completed);
    (rec.summary.clone(), prev)
}

/// Adopts partial `.part` / segment scratch files from a prior interrupted media download
/// (`ConflictPolicy::ResumeExisting`) into `new_scratch`.
async fn adopt_media_scratch_dir(prior_scratch: &Path, new_scratch: &Path) -> Result<(), CoreError> {
    let prior_eff = to_windows_extended_path(prior_scratch);
    let new_eff = to_windows_extended_path(new_scratch);
    if !tokio::fs::try_exists(&prior_eff).await.unwrap_or(false) {
        return Ok(());
    }
    if let Some(parent) = new_eff.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    if tokio::fs::rename(&prior_eff, &new_eff).await.is_ok() {
        return Ok(());
    }
    tokio::fs::create_dir_all(&new_eff).await?;
    let mut rd = tokio::fs::read_dir(&prior_eff).await?;
    while let Some(entry) = rd.next_entry().await? {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with(".zing_cookies_") {
            continue;
        }
        let dst = new_scratch.join(&name);
        let dst_eff = to_windows_extended_path(&dst);
        let src_eff = to_windows_extended_path(&entry.path());
        if tokio::fs::rename(&src_eff, &dst_eff).await.is_err() {
            let _ = tokio::fs::copy(&src_eff, &dst_eff).await;
        }
    }
    let _ = tokio::fs::remove_dir_all(&prior_eff).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_retry_after_delta_and_http_date() {
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("0"))),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("5"))),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            parse_retry_after(Some(&HeaderValue::from_static("120"))),
            Some(Duration::from_secs(30))
        );
        assert_eq!(parse_retry_after(Some(&HeaderValue::from_static("bogus"))), None);
        assert_eq!(parse_retry_after(None), None);
    }

    #[test]
    fn strong_resume_validator_requires_matching_stored_and_probed_validators() {
        let mut stored = DownloadSummary {
            id: Uuid::now_v7(),
            url: "https://example.com/a.bin".to_string(),
            source_page_url: None,
            filename: "a.bin".to_string(),
            save_dir: ".".to_string(),
            category: zing_ipc::CategoryKind::General,
            queue_id: "main".to_string(),
            state: DownloadState::Paused,
            total_bytes: Some(1024),
            downloaded_bytes: 512,
            resumable: true,
            max_connections: 4,
            active_connections: 0,
            speed_bps: 0,
            eta_seconds: None,
            speed_limit_bps: None,
            source_kind: zing_ipc::SourceKind::Http,
            etag: None,
            last_modified: None,
            expected_checksum: None,
            error: None,
            link_refresh_armed: false,
            created_at_ms: 0,
            completed_at_ms: None,
            ephemeral_session: false,
            torrent: None,
        };
        let mut probed = zing_ipc::ProbeResult {
            final_url: "https://example.com/a.bin".to_string(),
            filename: "a.bin".to_string(),
            total_bytes: Some(1024),
            resumable: true,
            etag: Some("\"v2\"".to_string()),
            last_modified: None,
            content_type: None,
            category: zing_ipc::CategoryKind::General,
            disk_free_bytes: None,
            duplicate_of_id: None,
        };
        assert!(!has_matching_strong_resume_validator(&stored, &probed));

        stored.etag = Some("\"v2\"".to_string());
        assert!(has_matching_strong_resume_validator(&stored, &probed));

        stored.etag = Some("W/\"v2\"".to_string());
        probed.etag = Some("W/\"v2\"".to_string());
        assert!(!has_matching_strong_resume_validator(&stored, &probed));

        stored.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string());
        probed.last_modified = Some("Wed, 21 Oct 2015 07:28:00 GMT".to_string());
        assert!(has_matching_strong_resume_validator(&stored, &probed));
    }

    #[tokio::test]
    async fn sync_file_data_and_clear_sparse_completes_without_error() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("single.zingpart");
        let file = Arc::new(
            std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .expect("open part file"),
        );
        sync_file_data_and_clear_sparse(file, true)
            .await
            .expect("sync and clear sparse");
    }

    #[tokio::test]
    async fn ensure_no_active_overwrite_conflict_blocks_active_sibling_part_path() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let db = StateDb::open_with_save_dir(&dir.path().join("state.db"), dir.path()).expect("db");
        let existing_id = Uuid::now_v7();
        let part_path = part_path_for(&dir.path().join("video.mp4"));
        let existing = crate::storage::db::PersistedDownload {
            summary: DownloadSummary {
                id: existing_id,
                url: "https://example.com/video".to_string(),
                source_page_url: None,
                filename: "video.mp4".to_string(),
                save_dir: dir.path().to_string_lossy().into_owned(),
                category: zing_ipc::CategoryKind::Video,
                queue_id: "main".to_string(),
                state: DownloadState::Paused,
                total_bytes: None,
                downloaded_bytes: 128,
                resumable: true,
                max_connections: 4,
                active_connections: 0,
                speed_bps: 0,
                eta_seconds: None,
                speed_limit_bps: None,
                source_kind: zing_ipc::SourceKind::YtDlp,
                etag: None,
                last_modified: None,
                expected_checksum: None,
                error: None,
                link_refresh_armed: false,
                created_at_ms: 0,
                completed_at_ms: None,
                ephemeral_session: false,
                torrent: None,
            },
            headers: Default::default(),
            cookies: Vec::new(),
            proxy: None,
            ftp_mode: Default::default(),
            conflict_policy: zing_ipc::ConflictPolicy::Overwrite,
            part_path: part_path.to_string_lossy().into_owned(),
            explicit_save_dir: true,
            explicit_category: false,
            media_selection: None,
            ephemeral_session: false,
        };
        db.upsert_download_async(existing).await.expect("upsert");

        let other_id = Uuid::now_v7();
        let err = ensure_no_active_overwrite_conflict(
            &db,
            dir.path(),
            "video.mp4",
            zing_ipc::ConflictPolicy::Overwrite,
            other_id,
        )
        .await
        .expect_err("must reject active sibling overwrite");
        assert!(matches!(err, CoreError::FileConflict { .. }));

        // Self-id is allowed
        ensure_no_active_overwrite_conflict(
            &db,
            dir.path(),
            "video.mp4",
            zing_ipc::ConflictPolicy::Overwrite,
            existing_id,
        )
        .await
        .expect("self id allowed");
    }
}
