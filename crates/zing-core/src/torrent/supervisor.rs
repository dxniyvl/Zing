use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::Utc;
use librqbit::api::TorrentIdOrHash;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, CloneToOwned, torrent_from_bytes,
};
use reqwest::Client;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_ipc::{
    AntivirusConfig, AntivirusScanOutcome, CategoryKind, DownloadState, DownloadSummary,
    ProxyConfig, SeedingMode, SeedingPolicy, ServerEvent, TorrentSelection, TorrentSummaryMeta,
};

use crate::antivirus::scan_file_cancellable;
use crate::categories::{match_category, resolve_category_save_dir};
use crate::engine::emit_state_changed;
use crate::engine::telemetry::ActiveTelemetry;
use crate::error::CoreError;
use crate::net::probe::{infer_category, sanitize_windows_filename};
use crate::storage::db::{PersistedDownload, PersistedTorrent, PersistedTorrentFile, StateDb};
use crate::storage::file::{free_disk_space_bytes, to_windows_extended_path};
use crate::storage::vault::CredentialVault;
use crate::torrent::is_magnet_uri;
use crate::torrent::preview::{
    PreviewCache, decode_torrent_base64, fetch_torrent_bytes_from_url, resolve_magnet_bytes,
};
use crate::torrent::runtime::{
    ActiveSeederEntry, TorrentRuntime, resolve_torrent_socks5_proxy_url,
};
use crate::torrent::sanitize::{
    resolve_confined_torrent_path, resolve_output_folder, validate_torrent_manifest_paths,
    validate_torrent_name,
};

const TORRENT_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Context passed from `DownloadEngine` into [`run_torrent_supervisor`].
pub struct TorrentSupervisorContext {
    pub runtime: Arc<TorrentRuntime>,
    pub preview_cache: Arc<PreviewCache>,
    pub active_telemetry: Arc<Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>>,
    pub shared_client: Client,
    pub default_proxy: Option<ProxyConfig>,
    pub vault: CredentialVault,
    pub extra_ca_der: Vec<Vec<u8>>,
    pub antivirus: AntivirusConfig,
    pub default_seeding_policy: SeedingPolicy,
    pub sequential_default: bool,
    pub auto_route_categories: bool,
    pub checkpoint_interval_ms: u64,
    pub pending_selection: Option<TorrentSelection>,
}

fn ratio_percent(uploaded: u64, downloaded: u64) -> u32 {
    if downloaded == 0 {
        0
    } else {
        ((u128::from(uploaded) * 100) / u128::from(downloaded)).min(u128::from(u32::MAX)) as u32
    }
}

fn build_torrent_summary_meta(
    info_hash: &str,
    seeding: bool,
    uploaded_bytes: u64,
    upload_bps: u64,
    downloaded_bytes: u64,
    peers: u32,
    seeds: u32,
    piece_count: u32,
    pieces_completed: u32,
    seeding_policy: SeedingPolicy,
    private_torrent: bool,
) -> TorrentSummaryMeta {
    TorrentSummaryMeta {
        info_hash: info_hash.to_string(),
        seeding,
        uploaded_bytes,
        upload_bps,
        ratio_percent: ratio_percent(uploaded_bytes, downloaded_bytes),
        peers,
        seeds,
        piece_count,
        pieces_completed,
        seeding_policy,
        private_torrent,
    }
}

async fn fail_torrent(
    mut rec: PersistedDownload,
    prev_state: DownloadState,
    err: &CoreError,
    db: &StateDb,
    telemetry: &ActiveTelemetry,
    events_tx: &broadcast::Sender<ServerEvent>,
) -> (DownloadSummary, DownloadState) {
    let info = err.to_error_info(1);
    rec.summary.state = DownloadState::Error;
    rec.summary.error = Some(info.clone());
    rec.summary.speed_bps = 0;
    rec.summary.active_connections = 0;
    telemetry.set_state(DownloadState::Error);
    telemetry.speed_bps.store(0, Ordering::Relaxed);
    telemetry.upload_bps.store(0, Ordering::Relaxed);
    telemetry.active_connections.store(0, Ordering::Relaxed);

    let _ = db
        .update_download_state_async(rec.summary.id, DownloadState::Error, Some(info), None)
        .await;
    emit_state_changed(events_tx, rec.summary.id, prev_state, &rec.summary);
    (rec.summary.clone(), prev_state)
}

/// Runs the BitTorrent download lifecycle for a single `SourceKind::Torrent` download.
pub async fn run_torrent_supervisor(
    mut rec: PersistedDownload,
    is_resume: bool,
    db: StateDb,
    telemetry: Arc<ActiveTelemetry>,
    events_tx: broadcast::Sender<ServerEvent>,
    cancel: CancellationToken,
    ctx: TorrentSupervisorContext,
) -> (DownloadSummary, DownloadState) {
    let id = rec.summary.id;
    let prev_state = rec.summary.state;

    telemetry.is_torrent.store(true, Ordering::Relaxed);
    rec.summary.state = DownloadState::Probing;
    rec.summary.error = None;
    telemetry.set_state(DownloadState::Probing);
    let _ = db
        .update_download_state_async(id, DownloadState::Probing, None, None)
        .await;
    emit_state_changed(&events_tx, id, prev_state, &rec.summary);

    let eff_proxy = rec.proxy.as_ref().or(ctx.default_proxy.as_ref());
    let eff_proxy_url = match resolve_torrent_socks5_proxy_url(eff_proxy) {
        Ok(u) => u,
        Err(err) => {
            return fail_torrent(rec, DownloadState::Probing, &err, &db, &telemetry, &events_tx)
                .await;
        }
    };
    if let Err(err) =
        crate::torrent::runtime::verify_runtime_proxy_matches(eff_proxy_url.as_deref(), &ctx.runtime)
    {
        return fail_torrent(rec, DownloadState::Probing, &err, &db, &telemetry, &events_tx).await;
    }

    let active_session = match ctx.runtime.session_for(rec.ephemeral_session).await {
        Ok(s) => s,
        Err(err) => {
            return fail_torrent(rec, DownloadState::Probing, &err, &db, &telemetry, &events_tx)
                .await;
        }
    };

    if cancel.is_cancelled() {
        return pause_before_start(rec, prev_state, &db, &telemetry, &events_tx).await;
    }

    let existing_meta = db.load_torrent_metadata_async(id).await.ok().flatten();
    let sel = ctx.pending_selection.as_ref();

    // 1. Acquire `.torrent` bytes from preview cache, inline base64, meta file, magnet, or HTTP URL.
    let (torrent_bytes, extra_trackers, magnet_uri) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            return pause_before_start(rec, prev_state, &db, &telemetry, &events_tx).await;
        }
        res = resolve_torrent_source(id, &rec, sel, existing_meta.as_ref(), &ctx) => match res {
            Ok(v) => v,
            Err(err) => return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await,
        },
    };

    if cancel.is_cancelled() {
        return pause_before_start(rec, prev_state, &db, &telemetry, &events_tx).await;
    }

    // 2. Parse and validate `.torrent` metadata + path safety.
    let parsed = match torrent_from_bytes(&torrent_bytes) {
        Ok(p) => p,
        Err(e) => {
            let err = CoreError::TorrentMetadata(format!("invalid .torrent metadata: {e:#}"));
            return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
        }
    };
    let real_info_hash = parsed.info_hash.as_string();
    let owned_info = parsed.info.data.clone_to_owned(Some(&torrent_bytes));
    let validated = match owned_info.validate() {
        Ok(v) => v,
        Err(e) => {
            let err = CoreError::TorrentMetadata(format!("invalid torrent info: {e:#}"));
            return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
        }
    };

    let lengths = validated.lengths();
    let piece_length = u64::from(lengths.default_piece_length());
    let piece_count = lengths.total_pieces();
    let private_torrent = validated.info().private;

    let mut raw_files = Vec::new();
    let mut rel_paths = Vec::new();
    for (idx, fd) in validated.iter_file_details().enumerate() {
        let rel = fd.filename.to_vec().join("/");
        rel_paths.push(rel.clone());
        raw_files.push((idx as u32, rel, fd.len));
    }

    let raw_name = validated
        .name()
        .map(|n| n.into_owned())
        .filter(|n| !n.trim().is_empty())
        .or_else(|| raw_files.first().map(|(_, p, _)| p.clone()))
        .unwrap_or_else(|| real_info_hash.clone());

    if let Err(err) = validate_torrent_manifest_paths(Some(&raw_name), &rel_paths) {
        return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
    }

    // Determine display filename (`<torrent_name>` for multi-file, or single filename) & category routing.
    let display_filename = if raw_files.len() >= 2 {
        match validate_torrent_name(&raw_name) {
            Ok(n) => n,
            Err(err) => {
                return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
            }
        }
    } else {
        sanitize_windows_filename(
            raw_files
                .first()
                .map(|(_, p, _)| p.as_str())
                .unwrap_or(&raw_name),
        )
    };
    if rec.summary.filename.is_empty()
        || is_magnet_uri(&rec.summary.url)
        || rec.summary.filename.to_ascii_lowercase().ends_with(".torrent")
    {
        rec.summary.filename = display_filename.clone();
    }

    if !is_resume
        && ctx.auto_route_categories
        && !rec.explicit_save_dir
        && let Ok(rules) = db.list_categories_async().await
    {
        if rec.explicit_category {
            if let Some(dir) = resolve_category_save_dir(&rules, rec.summary.category) {
                rec.summary.save_dir = dir;
            }
        } else {
            let inferred = infer_category(&rec.summary.filename, None);
            if let Some(matched) =
                match_category(&rules, &rec.summary.url, &rec.summary.filename, None)
            {
                rec.summary.category = matched.kind;
                if !matched.save_dir.is_empty() {
                    rec.summary.save_dir = matched.save_dir;
                }
            } else {
                rec.summary.category = inferred;
                if inferred != CategoryKind::General
                    && let Some(dir) = resolve_category_save_dir(&rules, inferred)
                {
                    rec.summary.save_dir = dir;
                }
            }
        }
    }

    let save_dir_path = PathBuf::from(&rec.summary.save_dir);
    let output_folder = match resolve_output_folder(&save_dir_path, &raw_name, raw_files.len()) {
        Ok(p) => p,
        Err(err) => return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await,
    };

    // Resolve selected file indices & seeding policy.
    let selected_set: HashSet<u32> = if let Some(ref em) = existing_meta {
        let s: HashSet<u32> = em
            .files
            .iter()
            .filter(|f| f.selected)
            .map(|f| f.file_index)
            .collect();
        if s.is_empty() {
            raw_files.iter().map(|(i, _, _)| *i).collect()
        } else {
            s
        }
    } else if let Some(indices) = sel.and_then(|s| s.selected_file_indices.as_ref()) {
        if indices.is_empty() {
            let err = CoreError::InvalidUrl("at least one torrent file must be selected".to_string());
            return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
        }
        for &idx in indices {
            if idx as usize >= raw_files.len() {
                let err = CoreError::TorrentMetadata(format!(
                    "selected file index {idx} out of range (count {})",
                    raw_files.len()
                ));
                return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
            }
        }
        indices.iter().copied().collect()
    } else {
        raw_files.iter().map(|(i, _, _)| *i).collect()
    };

    let selected_indices: Vec<usize> = raw_files
        .iter()
        .filter(|(i, _, _)| selected_set.contains(i))
        .map(|(i, _, _)| *i as usize)
        .collect();
    let selected_bytes: u64 = raw_files
        .iter()
        .filter(|(i, _, _)| selected_set.contains(i))
        .map(|(_, _, sz)| *sz)
        .sum();

    // Upfront free-space guard.
    let needed_bytes = selected_bytes.saturating_sub(rec.summary.downloaded_bytes);
    if needed_bytes > 0
        && let Some(free) = free_disk_space_bytes(&to_windows_extended_path(&save_dir_path))
        && free < needed_bytes
    {
        let err = CoreError::DiskFull {
            required_bytes: needed_bytes,
            available_bytes: free,
        };
        return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
    }

    // Verify disk path confinement for every file (and ensure output_folder doesn't escape via symlink).
    let mut confined_selected_paths = Vec::with_capacity(selected_indices.len());
    let mut confined_all_paths = Vec::with_capacity(raw_files.len());
    for (idx, rel, _) in &raw_files {
        let resolved = match resolve_confined_torrent_path(&output_folder, rel) {
            Ok(p) => p,
            Err(err) => {
                return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
            }
        };
        if selected_set.contains(idx) {
            confined_selected_paths.push(resolved.clone());
        }
        confined_all_paths.push(resolved);
    }

    let seeding_policy = existing_meta
        .as_ref()
        .map(|m| m.seeding_policy)
        .or_else(|| sel.and_then(|s| s.seeding_policy))
        .unwrap_or(ctx.default_seeding_policy);
    let sequential = existing_meta
        .as_ref()
        .map(|m| m.sequential)
        .unwrap_or_else(|| sel.map(|s| s.sequential).unwrap_or(ctx.sequential_default));
    let base_uploaded_bytes = existing_meta.as_ref().map(|m| m.uploaded_bytes).unwrap_or(0);
    let base_elapsed_ms = existing_meta
        .as_ref()
        .map(|m| m.seeding_elapsed_ms)
        .unwrap_or(0);

    let torrent_file_path = if rec.ephemeral_session {
        None
    } else {
        match ctx.runtime.save_torrent_meta_file(id, &torrent_bytes) {
            Ok(p) => Some(p.to_string_lossy().into_owned()),
            Err(err) => {
                return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
            }
        }
    };

    let persisted_files: Vec<PersistedTorrentFile> = raw_files
        .iter()
        .map(|(idx, rel, len)| {
            let prev_dl = existing_meta
                .as_ref()
                .and_then(|m| m.files.iter().find(|f| f.file_index == *idx))
                .map(|f| f.downloaded_bytes)
                .unwrap_or(0);
            PersistedTorrentFile {
                file_index: *idx,
                rel_path: rel.clone(),
                length_bytes: *len,
                downloaded_bytes: prev_dl,
                selected: selected_set.contains(idx),
                priority: 1,
            }
        })
        .collect();

    let persisted_torrent = PersistedTorrent {
        download_id: id,
        info_hash: real_info_hash.clone(),
        magnet_uri: magnet_uri.clone(),
        torrent_file_path,
        seeding_policy,
        seeding_active: false,
        uploaded_bytes: base_uploaded_bytes,
        seeding_elapsed_ms: base_elapsed_ms,
        selected_files_only: selected_set.len() < raw_files.len(),
        sequential,
        piece_count,
        piece_length,
        private_torrent,
        files: persisted_files.clone(),
    };

    rec.summary.total_bytes = Some(selected_bytes);
    rec.summary.resumable = true;
    let display_info_hash = if rec.ephemeral_session {
        "ephemeral".to_string()
    } else {
        real_info_hash.clone()
    };
    rec.summary.torrent = Some(build_torrent_summary_meta(
        &display_info_hash,
        false,
        base_uploaded_bytes,
        0,
        rec.summary.downloaded_bytes,
        0,
        0,
        piece_count,
        0,
        seeding_policy,
        private_torrent,
    ));

    if let Err(err) = db.upsert_download_async(rec.clone()).await {
        return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
    }
    if let Err(err) = db
        .upsert_torrent_metadata_async(id, persisted_torrent)
        .await
    {
        return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
    }

    // 3. Add/resume handle inside `librqbit::Session`.
    let (add_torrent_bytes, add_trackers) = if ctx.runtime.socks5_proxy_url().is_some() {
        match crate::torrent::runtime::sanitize_torrent_bytes_for_socks5_proxy(
            &torrent_bytes,
            &extra_trackers,
        ) {
            Ok((bytes, trackers)) => (bytes, Some(trackers)),
            Err(err) => {
                return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
            }
        }
    } else {
        (
            torrent_bytes,
            if extra_trackers.is_empty() {
                None
            } else {
                Some(extra_trackers)
            },
        )
    };

    let make_add_opts = |trackers: Option<Vec<String>>| AddTorrentOptions {
        paused: false,
        only_files: Some(selected_indices.clone()),
        overwrite: true,
        output_folder: Some(output_folder.to_string_lossy().into_owned()),
        peer_limit: Some(ctx.runtime.max_peers_per_torrent as usize),
        ratelimits: LimitsConfig {
            download_bps: rec
                .summary
                .speed_limit_bps
                .and_then(|v| std::num::NonZeroU32::new(v.min(u64::from(u32::MAX)) as u32)),
            upload_bps: None,
        },
        trackers,
        ..Default::default()
    };

    let handle = match active_session
        .add_torrent(
            AddTorrent::TorrentFileBytes(add_torrent_bytes.clone()),
            Some(make_add_opts(add_trackers.clone())),
        )
        .await
    {
        Ok(AddTorrentResponse::Added(_, h)) => h,
        Ok(AddTorrentResponse::AlreadyManaged(_, h)) => {
            if let Some(other_id) = ctx.runtime.find_other_download_using_handle(id, h.id()) {
                let err = CoreError::TorrentMetadata(format!(
                    "torrent info_hash is already active under download {other_id}"
                ));
                return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
            }
            let needs_socks5_readd = ctx.runtime.socks5_proxy_url().is_some()
                && handle_has_non_http_trackers(&h);
            if needs_socks5_readd {
                let _ = active_session.delete(TorrentIdOrHash::Id(h.id()), false).await;
                match active_session
                    .add_torrent(
                        AddTorrent::TorrentFileBytes(add_torrent_bytes),
                        Some(make_add_opts(add_trackers)),
                    )
                    .await
                {
                    Ok(AddTorrentResponse::Added(_, new_h)) => new_h,
                    Ok(AddTorrentResponse::AlreadyManaged(_, new_h)) => new_h,
                    Ok(AddTorrentResponse::ListOnly(_)) => {
                        let err = CoreError::Internal("unexpected list_only response".to_string());
                        return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx)
                            .await;
                    }
                    Err(e) => {
                        let err = CoreError::TorrentPeer(format!("failed to re-add sanitized torrent: {e:#}"));
                        return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx)
                            .await;
                    }
                }
            } else {
                let only_set: HashSet<usize> = selected_indices.iter().copied().collect();
                let _ = active_session.update_only_files(&h, &only_set).await;
                if h.is_paused()
                    && let Err(e) = active_session.unpause(&h).await
                {
                    let err = CoreError::TorrentPeer(format!("failed to unpause torrent: {e:#}"));
                    return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
                }
                h
            }
        }
        Ok(AddTorrentResponse::ListOnly(_)) => {
            let err = CoreError::Internal("unexpected list_only response".to_string());
            return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
        }
        Err(e) => {
            let err = CoreError::TorrentPeer(format!("failed to start torrent session: {e:#}"));
            return fail_torrent(rec, prev_state, &err, &db, &telemetry, &events_tx).await;
        }
    };

    ctx.runtime
        .register_handle(id, handle.clone(), rec.ephemeral_session);

    // 4. Transition -> Downloading and poll `handle.stats()`.
    rec.summary.state = DownloadState::Downloading;
    telemetry.set_total_bytes(Some(selected_bytes));
    telemetry.set_state(DownloadState::Downloading);
    let _ = db
        .update_download_state_async(id, DownloadState::Downloading, None, None)
        .await;
    emit_state_changed(&events_tx, id, DownloadState::Probing, &rec.summary);

    let mut last_checkpoint = Instant::now();
    let checkpoint_every = Duration::from_millis(ctx.checkpoint_interval_ms.max(250));

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let stats = handle.stats();
                let dl_bytes = stats.progress_bytes.min(selected_bytes);
                let total_uploaded = base_uploaded_bytes.saturating_add(stats.uploaded_bytes);
                let _ = active_session.pause(&handle).await;

                rec.summary.downloaded_bytes = dl_bytes;
                rec.summary.speed_bps = 0;
                rec.summary.active_connections = 0;
                rec.summary.state = DownloadState::Paused;
                if let Some(ref mut tm) = rec.summary.torrent {
                    tm.seeding = false;
                    tm.uploaded_bytes = total_uploaded;
                    tm.upload_bps = 0;
                    tm.peers = 0;
                    tm.seeds = 0;
                    tm.ratio_percent = ratio_percent(total_uploaded, dl_bytes);
                }

                telemetry.set_state(DownloadState::Paused);
                telemetry.set_downloaded_bytes(dl_bytes);
                telemetry.speed_bps.store(0, Ordering::Relaxed);
                telemetry.upload_bps.store(0, Ordering::Relaxed);
                telemetry.uploaded_bytes.store(total_uploaded, Ordering::Relaxed);
                telemetry.peers.store(0, Ordering::Relaxed);
                telemetry.seeds.store(0, Ordering::Relaxed);
                telemetry.seeding.store(false, Ordering::Relaxed);
                telemetry.active_connections.store(0, Ordering::Relaxed);

                let _ = db.update_downloaded_bytes_async(id, dl_bytes).await;
                let _ = db
                    .update_torrent_file_progress_async(id, stats.file_progress.clone())
                    .await;
                let _ = db
                    .update_torrent_seeding_state_async(
                        id,
                        false,
                        total_uploaded,
                        base_elapsed_ms,
                        None,
                    )
                    .await;
                let _ = db
                    .update_download_state_async(id, DownloadState::Paused, None, None)
                    .await;
                return (rec.summary.clone(), DownloadState::Downloading);
            }
            _ = tokio::time::sleep(TORRENT_POLL_INTERVAL) => {}
        }

        let stats = handle.stats();
        if let Some(ref err_msg) = stats.error {
            let err = CoreError::TorrentPeer(err_msg.clone());
            let _ = active_session.pause(&handle).await;
            return fail_torrent(rec, DownloadState::Downloading, &err, &db, &telemetry, &events_tx)
                .await;
        }

        let dl_bytes = stats.progress_bytes.min(selected_bytes);
        let eff_total = if stats.total_bytes > 0 {
            stats.total_bytes
        } else {
            selected_bytes
        };
        let total_uploaded = base_uploaded_bytes.saturating_add(stats.uploaded_bytes);

        let (dl_bps, up_bps, peers, seeds, eta_s, pieces_done) = if let Some(ref live) = stats.live
        {
            let ps = &live.snapshot.peer_stats;
            let eta = if live.download_speed.as_bytes() > 0 && eff_total > dl_bytes {
                Some((eff_total - dl_bytes) / live.download_speed.as_bytes())
            } else {
                None
            };
            (
                live.download_speed.as_bytes(),
                live.upload_speed.as_bytes(),
                ps.live,
                ps.live_seeders,
                eta,
                live.snapshot.downloaded_and_checked_pieces.min(u64::from(piece_count)) as u32,
            )
        } else {
            (0, 0, 0, 0, None, 0)
        };

        telemetry.set_total_bytes(Some(eff_total));
        telemetry.set_downloaded_bytes(dl_bytes);
        telemetry.speed_bps.store(dl_bps, Ordering::Relaxed);
        telemetry.upload_bps.store(up_bps, Ordering::Relaxed);
        telemetry.uploaded_bytes.store(total_uploaded, Ordering::Relaxed);
        telemetry.peers.store(peers, Ordering::Relaxed);
        telemetry.seeds.store(seeds, Ordering::Relaxed);
        telemetry.active_connections.store(peers, Ordering::Relaxed);
        telemetry.set_eta_seconds(eta_s);

        if last_checkpoint.elapsed() >= checkpoint_every {
            let _ = db.update_downloaded_bytes_async(id, dl_bytes).await;
            let _ = db
                .update_torrent_file_progress_async(id, stats.file_progress.clone())
                .await;
            let _ = db
                .update_torrent_seeding_state_async(
                    id,
                    false,
                    total_uploaded,
                    base_elapsed_ms,
                    None,
                )
                .await;
            last_checkpoint = Instant::now();
        }

        if stats.finished {
            rec.summary.downloaded_bytes = eff_total;
            rec.summary.total_bytes = Some(eff_total);

            // Optional post-download antivirus scan across selected files.
            if ctx.antivirus.enabled {
                rec.summary.state = DownloadState::Scanning;
                telemetry.set_state(DownloadState::Scanning);
                telemetry.speed_bps.store(0, Ordering::Relaxed);
                let _ = db
                    .update_download_state_async(id, DownloadState::Scanning, None, None)
                    .await;
                emit_state_changed(&events_tx, id, DownloadState::Downloading, &rec.summary);

                for file_path in &confined_selected_paths {
                    let ext_path = to_windows_extended_path(file_path);
                    if !ext_path.exists() {
                        continue;
                    }
                    match scan_file_cancellable(&ctx.antivirus, file_path, &cancel).await {
                        Ok(AntivirusScanOutcome::Clean | AntivirusScanOutcome::Skipped) => {}
                        Ok(AntivirusScanOutcome::ThreatDetected {
                            exit_code,
                            quarantined_path,
                            details,
                        }) => {
                            let _ = active_session.pause(&handle).await;
                            let err = CoreError::AntivirusThreat {
                                exit_code,
                                quarantined_path,
                                details,
                            };
                            return fail_torrent(
                                rec,
                                DownloadState::Scanning,
                                &err,
                                &db,
                                &telemetry,
                                &events_tx,
                            )
                            .await;
                        }
                        Ok(AntivirusScanOutcome::ScanError { exit_code, details }) => {
                            let _ = active_session.pause(&handle).await;
                            let err = CoreError::AntivirusScanError { exit_code, details };
                            return fail_torrent(
                                rec,
                                DownloadState::Scanning,
                                &err,
                                &db,
                                &telemetry,
                                &events_tx,
                            )
                            .await;
                        }
                        Err(CoreError::Cancelled) => {
                            let _ = active_session.pause(&handle).await;
                            rec.summary.state = DownloadState::Paused;
                            rec.summary.speed_bps = 0;
                            rec.summary.active_connections = 0;
                            telemetry.set_state(DownloadState::Paused);
                            telemetry.speed_bps.store(0, Ordering::Relaxed);
                            telemetry.active_connections.store(0, Ordering::Relaxed);
                            let _ = db
                                .update_download_state_async(id, DownloadState::Paused, None, None)
                                .await;
                            return (rec.summary.clone(), DownloadState::Scanning);
                        }
                        Err(err) => {
                            let _ = active_session.pause(&handle).await;
                            return fail_torrent(
                                rec,
                                DownloadState::Scanning,
                                &err,
                                &db,
                                &telemetry,
                                &events_tx,
                            )
                            .await;
                        }
                    }
                }
            }

            let motw_target = PathBuf::from(&rec.summary.save_dir).join(&rec.summary.filename);
            let motw_paths = confined_all_paths.clone();
            let motw_ephemeral = rec.ephemeral_session;
            let _ = tokio::task::spawn_blocking(move || {
                for file_path in &motw_paths {
                    crate::storage::file::write_mark_of_the_web(
                        file_path,
                        None,
                        None,
                        motw_ephemeral,
                    );
                }
                crate::storage::file::write_mark_of_the_web_tree(
                    &motw_target,
                    None,
                    None,
                    motw_ephemeral,
                );
            })
            .await;

            let completed_at = Utc::now().timestamp_millis();
            rec.summary.state = DownloadState::Completed;
            rec.summary.completed_at_ms = Some(completed_at);
            rec.summary.speed_bps = 0;
            rec.summary.eta_seconds = None;
            let _ = db
                .mark_download_completed_async(id, Some(eff_total), eff_total, completed_at)
                .await;
            let _ = db
                .update_torrent_file_progress_async(id, stats.file_progress.clone())
                .await;

            let stop_immediately = match seeding_policy.mode {
                SeedingMode::StopAt100 => true,
                SeedingMode::SeedUntilRatio => crate::torrent::runtime::should_stop_seeding(
                    &seeding_policy,
                    eff_total,
                    total_uploaded,
                    base_elapsed_ms,
                ),
                SeedingMode::SeedUntilTime => crate::torrent::runtime::should_stop_seeding(
                    &seeding_policy,
                    eff_total,
                    total_uploaded,
                    base_elapsed_ms,
                ),
                SeedingMode::Unlimited => false,
            };

            if stop_immediately {
                let _ = active_session.pause(&handle).await;
                let _ = db
                    .update_torrent_seeding_state_async(
                        id,
                        false,
                        total_uploaded,
                        base_elapsed_ms,
                        None,
                    )
                    .await;
                if rec.ephemeral_session {
                    let _ = ctx
                        .runtime
                        .forget_and_purge_torrent(id, Some(&real_info_hash), false)
                        .await;
                }
                rec.summary.active_connections = 0;
                rec.summary.torrent = Some(build_torrent_summary_meta(
                    &display_info_hash,
                    false,
                    total_uploaded,
                    0,
                    eff_total,
                    0,
                    0,
                    piece_count,
                    piece_count,
                    seeding_policy,
                    private_torrent,
                ));
            } else {
                let _ = db
                    .update_torrent_seeding_state_async(
                        id,
                        true,
                        total_uploaded,
                        base_elapsed_ms,
                        None,
                    )
                    .await;

                // Spawn seeding monitor telemetry entry (independent of `EngineInner::running`!).
                let seeder_tel = Arc::new(ActiveTelemetry::new(
                    id,
                    Some(eff_total),
                    eff_total,
                    DownloadState::Completed,
                ));
                seeder_tel.is_torrent.store(true, Ordering::Relaxed);
                seeder_tel.seeding.store(true, Ordering::Relaxed);
                seeder_tel.upload_bps.store(up_bps, Ordering::Relaxed);
                seeder_tel
                    .uploaded_bytes
                    .store(total_uploaded, Ordering::Relaxed);
                seeder_tel.peers.store(peers, Ordering::Relaxed);
                seeder_tel.seeds.store(seeds, Ordering::Relaxed);
                seeder_tel.active_connections.store(peers, Ordering::Relaxed);

                ctx.runtime.register_seeder(
                    ActiveSeederEntry {
                        download_id: id,
                        handle,
                        info_hash: real_info_hash.clone(),
                        queue_id: rec.summary.queue_id.clone(),
                        selected_bytes: eff_total,
                        policy: seeding_policy,
                        started_at: Instant::now(),
                        base_uploaded_bytes,
                        base_elapsed_ms,
                        ephemeral_session: rec.ephemeral_session,
                        telemetry: seeder_tel,
                    },
                    db.clone(),
                    ctx.active_telemetry.clone(),
                    events_tx.clone(),
                );

                rec.summary.active_connections = peers;
                rec.summary.torrent = Some(build_torrent_summary_meta(
                    &display_info_hash,
                    true,
                    total_uploaded,
                    up_bps,
                    eff_total,
                    peers,
                    seeds,
                    piece_count,
                    pieces_done.max(piece_count),
                    seeding_policy,
                    private_torrent,
                ));
            }

            return (rec.summary.clone(), DownloadState::Downloading);
        }
    }
}

async fn pause_before_start(
    mut rec: PersistedDownload,
    prev_state: DownloadState,
    db: &StateDb,
    telemetry: &ActiveTelemetry,
    events_tx: &broadcast::Sender<ServerEvent>,
) -> (DownloadSummary, DownloadState) {
    rec.summary.state = DownloadState::Paused;
    rec.summary.speed_bps = 0;
    rec.summary.active_connections = 0;
    telemetry.set_state(DownloadState::Paused);
    let _ = db
        .update_download_state_async(rec.summary.id, DownloadState::Paused, None, None)
        .await;
    emit_state_changed(events_tx, rec.summary.id, prev_state, &rec.summary);
    (rec.summary.clone(), prev_state)
}

async fn resolve_torrent_source(
    id: Uuid,
    rec: &PersistedDownload,
    sel: Option<&TorrentSelection>,
    existing_meta: Option<&PersistedTorrent>,
    ctx: &TorrentSupervisorContext,
) -> Result<(Bytes, Vec<String>, Option<String>), CoreError> {
    if let Some(token) = sel.and_then(|s| s.preview_token.as_deref())
        && let Some(cached) = ctx.preview_cache.get(token)
    {
        return Ok((cached.torrent_bytes, cached.trackers, cached.magnet_uri));
    }

    if let Some(b64) = sel.and_then(|s| s.torrent_base64.as_deref())
        && !b64.trim().is_empty()
    {
        let bytes = decode_torrent_base64(b64)?;
        return Ok((bytes, Vec::new(), None));
    }

    if let Some(bytes) = ctx.runtime.load_torrent_meta_file(id) {
        let magnet_uri = existing_meta.and_then(|m| m.magnet_uri.clone());
        return Ok((Bytes::from(bytes), Vec::new(), magnet_uri));
    }

    if let Some(ref path) = existing_meta.and_then(|m| m.torrent_file_path.clone())
        && let Ok(bytes) = std::fs::read(to_windows_extended_path(Path::new(path)))
    {
        let magnet_uri = existing_meta.and_then(|m| m.magnet_uri.clone());
        return Ok((Bytes::from(bytes), Vec::new(), magnet_uri));
    }

    let url = rec.summary.url.trim();
    if is_magnet_uri(url) {
        let (bytes, trackers) =
            resolve_magnet_bytes(&ctx.runtime, url, rec.ephemeral_session).await?;
        return Ok((bytes, trackers, Some(url.to_string())));
    }

    let eff_proxy = rec.proxy.as_ref().or(ctx.default_proxy.as_ref());
    let bytes = fetch_torrent_bytes_from_url(
        url,
        &rec.headers,
        &rec.cookies,
        eff_proxy,
        &ctx.shared_client,
        Some(&ctx.vault),
        &ctx.extra_ca_der,
    )
    .await?;
    Ok((bytes, Vec::new(), None))
}

fn handle_has_non_http_trackers(h: &librqbit::ManagedTorrent) -> bool {
    let trackers = &h.shared().trackers;
    trackers.is_empty()
        || trackers
            .iter()
            .any(|u| !matches!(u.scheme(), "http" | "https"))
}

/// Resumes/starts seeding an already-completed torrent handle on demand (`torrent.start_seeding`).
pub async fn start_seeding_existing_torrent(
    rec: &PersistedDownload,
    meta: &PersistedTorrent,
    runtime: &Arc<TorrentRuntime>,
    default_proxy: Option<&zing_ipc::ProxyConfig>,
    db: &StateDb,
    active_telemetry: &Arc<Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>>,
    events_tx: &broadcast::Sender<ServerEvent>,
    policy_override: Option<SeedingPolicy>,
) -> Result<(), CoreError> {
    let id = rec.summary.id;
    let effective_policy = policy_override.unwrap_or(meta.seeding_policy);
    if policy_override.is_some() {
        db.update_torrent_seeding_state_async(
            id,
            true,
            meta.uploaded_bytes,
            meta.seeding_elapsed_ms,
            Some(effective_policy),
        )
        .await?;
    }

    if runtime.is_seeding(id) {
        return Ok(());
    }

    let torrent_bytes = runtime
        .load_torrent_meta_file(id)
        .or_else(|| {
            meta.torrent_file_path
                .as_deref()
                .and_then(|p| std::fs::read(to_windows_extended_path(Path::new(p))).ok())
        })
        .ok_or_else(|| {
            CoreError::TorrentMetadata("torrent metadata file missing for seeding".to_string())
        })?;

    let torrent_bytes = Bytes::from(torrent_bytes);
    let parsed = torrent_from_bytes(&torrent_bytes)
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid .torrent metadata: {e:#}")))?;
    let owned_info = parsed
        .info
        .data
        .clone_to_owned(Some(&torrent_bytes))
        .validate()
        .map_err(|e| CoreError::TorrentMetadata(format!("invalid torrent info: {e:#}")))?;
    let raw_name = owned_info
        .name()
        .map(|n| n.into_owned())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| rec.summary.filename.clone());
    let output_folder = resolve_output_folder(
        Path::new(&rec.summary.save_dir),
        &raw_name,
        meta.files.len(),
    )?;

    let selected_indices: Vec<usize> = meta
        .files
        .iter()
        .filter(|f| f.selected)
        .map(|f| f.file_index as usize)
        .collect();
    let selected_bytes: u64 = meta
        .files
        .iter()
        .filter(|f| f.selected)
        .map(|f| f.length_bytes)
        .sum();

    let eff_proxy = rec.proxy.as_ref().or(default_proxy);
    let eff_proxy_url = resolve_torrent_socks5_proxy_url(eff_proxy)?;
    crate::torrent::runtime::verify_runtime_proxy_matches(eff_proxy_url.as_deref(), runtime)?;

    let active_session = runtime.session_for(rec.ephemeral_session).await?;
    let existing_handle = runtime.get_handle(id).or_else(|| {
        meta.info_hash
            .parse::<librqbit::dht::Id20>()
            .ok()
            .and_then(|hash| active_session.get(TorrentIdOrHash::Hash(hash)))
    });
    let existing_safe = if let Some(h) = existing_handle {
        if runtime.socks5_proxy_url().is_some() && handle_has_non_http_trackers(&h) {
            let _ = active_session.delete(TorrentIdOrHash::Id(h.id()), false).await;
            None
        } else {
            Some(h)
        }
    } else {
        None
    };
    let handle = if let Some(h) = existing_safe {
        if h.is_paused() {
            active_session
                .unpause(&h)
                .await
                .map_err(|e| CoreError::TorrentPeer(format!("failed to resume seeding: {e:#}")))?;
        }
        h
    } else {
        let (add_torrent_bytes, add_trackers) = if runtime.socks5_proxy_url().is_some() {
            let (bytes, trackers) = crate::torrent::runtime::sanitize_torrent_bytes_for_socks5_proxy(
                &torrent_bytes,
                &[],
            )?;
            (bytes, Some(trackers))
        } else {
            (Bytes::from(torrent_bytes), None)
        };
        let add_opts = AddTorrentOptions {
            paused: false,
            only_files: Some(selected_indices),
            overwrite: true,
            output_folder: Some(output_folder.to_string_lossy().into_owned()),
            peer_limit: Some(runtime.max_peers_per_torrent as usize),
            trackers: add_trackers,
            ..Default::default()
        };
        match active_session
            .add_torrent(AddTorrent::TorrentFileBytes(add_torrent_bytes), Some(add_opts))
            .await
            .map_err(|e| CoreError::TorrentPeer(format!("failed to start seeding: {e:#}")))?
        {
            AddTorrentResponse::Added(_, h) => h,
            AddTorrentResponse::AlreadyManaged(_, h) => {
                if h.is_paused() {
                    active_session.unpause(&h).await.map_err(|e| {
                        CoreError::TorrentPeer(format!("failed to resume seeding: {e:#}"))
                    })?;
                }
                h
            }
            AddTorrentResponse::ListOnly(_) => {
                return Err(CoreError::Internal("unexpected list_only response".to_string()));
            }
        }
    };

    runtime.register_handle(id, handle.clone(), rec.ephemeral_session);
    db.update_torrent_seeding_state_async(
        id,
        true,
        meta.uploaded_bytes,
        meta.seeding_elapsed_ms,
        None,
    )
    .await?;

    let tel = Arc::new(ActiveTelemetry::new(
        id,
        Some(selected_bytes),
        selected_bytes,
        DownloadState::Completed,
    ));
    tel.is_torrent.store(true, Ordering::Relaxed);
    tel.seeding.store(true, Ordering::Relaxed);
    tel.uploaded_bytes
        .store(meta.uploaded_bytes, Ordering::Relaxed);

    runtime.register_seeder(
        ActiveSeederEntry {
            download_id: id,
            handle,
            info_hash: meta.info_hash.clone(),
            queue_id: rec.summary.queue_id.clone(),
            selected_bytes,
            policy: effective_policy,
            started_at: Instant::now(),
            base_uploaded_bytes: meta.uploaded_bytes,
            base_elapsed_ms: meta.seeding_elapsed_ms,
            ephemeral_session: rec.ephemeral_session,
            telemetry: tel,
        },
        db.clone(),
        active_telemetry.clone(),
        events_tx.clone(),
    );

    if let Ok(Some(updated)) = db.load_download_async(id).await {
        emit_state_changed(events_tx, id, DownloadState::Completed, &updated.summary);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zing_ipc::{
        AntivirusConfig, CategoryKind, ConflictPolicy, DownloadSummary, FtpMode, SeedingPolicy,
        TorrentSettings,
    };

    #[tokio::test]
    async fn cancelling_during_magnet_metadata_resolution_exits_promptly() {
        let tmp = std::env::temp_dir().join(format!("zing_torrent_cancel_{}", Uuid::now_v7()));
        let save_dir = tmp.join("downloads");
        std::fs::create_dir_all(&save_dir).expect("mkdir");
        let db = StateDb::open_with_save_dir(&tmp.join("state.db"), &save_dir).expect("open db");
        let shutdown = CancellationToken::new();
        let runtime = TorrentRuntime::new(
            &tmp,
            save_dir.clone(),
            &TorrentSettings {
                enable_dht: false,
                enable_pex: false,
                enable_upnp: false,
                ..TorrentSettings::default()
            },
            None,
            None,
            shutdown.clone(),
        )
        .await
        .expect("init runtime");

        let stalled_tracker = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stalled tracker");
        let tracker_addr = stalled_tracker.local_addr().expect("tracker addr");
        let _accept_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = stalled_tracker.accept().await {
                held.push(sock);
            }
        });

        let id = Uuid::now_v7();
        let rec = PersistedDownload {
            summary: DownloadSummary {
                id,
                url: format!(
                    "magnet:?xt=urn:btih:0000000000000000000000000000000000000001&tr=http%3A%2F%2F127.0.0.1%3A{}%2Fannounce",
                    tracker_addr.port()
                ),
                source_page_url: None,
                filename: "dead.torrent".to_string(),
                save_dir: save_dir.to_string_lossy().into_owned(),
                category: CategoryKind::General,
                queue_id: "main".to_string(),
                state: DownloadState::Queued,
                total_bytes: None,
                downloaded_bytes: 0,
                resumable: true,
                max_connections: 1,
                active_connections: 0,
                speed_bps: 0,
                eta_seconds: None,
                speed_limit_bps: None,
                source_kind: zing_ipc::SourceKind::Torrent,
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

        let telemetry = Arc::new(ActiveTelemetry::new(id, None, 0, DownloadState::Queued));
        let (events_tx, _) = broadcast::channel(16);
        let cancel = CancellationToken::new();
        let ctx = TorrentSupervisorContext {
            runtime,
            preview_cache: Arc::new(PreviewCache::new()),
            active_telemetry: Arc::new(Mutex::new(HashMap::new())),
            shared_client: Client::new(),
            default_proxy: None,
            vault: db.vault().expect("vault"),
            extra_ca_der: Vec::new(),
            antivirus: AntivirusConfig::default(),
            default_seeding_policy: SeedingPolicy::default(),
            sequential_default: false,
            auto_route_categories: false,
            checkpoint_interval_ms: 1000,
            pending_selection: None,
        };

        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            cancel_trigger.cancel();
        });

        let started = Instant::now();
        let (summary, _) =
            run_torrent_supervisor(rec, false, db, telemetry, events_tx, cancel, ctx).await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancellation took too long: {:?}",
            started.elapsed()
        );
        assert_eq!(summary.state, DownloadState::Paused);

        shutdown.cancel();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
