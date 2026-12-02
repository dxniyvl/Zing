use std::path::{Component, Path, PathBuf};

use crate::error::CoreError;
use crate::storage::file::to_windows_extended_path;
use crate::zip_preview::validate_zip_entry_path;

fn map_zip_err(err: CoreError) -> CoreError {
    match err {
        CoreError::ZipPreview(msg) => {
            CoreError::TorrentMetadata(msg.replace("ZIP entry", "torrent entry"))
        }
        other => other,
    }
}

/// Validates a torrent relative file path against traversal (`..`), drive prefixes (`C:`),
/// rooted/UNC paths (`/`, `\`, `\\server\share`), NTFS ADS colons, trailing dots/spaces,
/// control characters, NUL bytes, and Windows reserved device names (`CON`, `NUL`, etc.).
pub fn validate_torrent_rel_path(name: &str) -> Result<PathBuf, CoreError> {
    validate_zip_entry_path(name).map_err(map_zip_err)
}

/// Validates a single-segment torrent name (used as the subfolder for multi-file torrents).
pub fn validate_torrent_name(name: &str) -> Result<String, CoreError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(CoreError::TorrentMetadata(
            "torrent name cannot be empty".to_string(),
        ));
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err(CoreError::TorrentMetadata(format!(
            "torrent name contains path separator: '{name}'"
        )));
    }
    let rel = validate_torrent_rel_path(trimmed)?;
    let mut comps = rel.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(seg)), None) => Ok(seg.to_string_lossy().into_owned()),
        _ => Err(CoreError::TorrentMetadata(format!(
            "unsafe torrent name rejected: '{name}'"
        ))),
    }
}

/// Validates every file path (and the torrent root folder name when `file_count >= 2`)
/// before previewing or starting a torrent.
pub fn validate_torrent_manifest_paths(
    torrent_name: Option<&str>,
    rel_paths: &[String],
) -> Result<(), CoreError> {
    if rel_paths.is_empty() {
        return Err(CoreError::TorrentMetadata(
            "torrent contains no files".to_string(),
        ));
    }
    if rel_paths.len() >= 2
        && let Some(name) = torrent_name
        && !name.trim().is_empty()
    {
        let _ = validate_torrent_name(name)?;
    }
    for path in rel_paths {
        let _ = validate_torrent_rel_path(path)?;
    }
    Ok(())
}

/// Computes the `librqbit` `output_folder` inside `save_dir`:
/// - Single-file torrents write directly into `save_dir`
/// - Multi-file torrents write into `save_dir/<validated_torrent_name>`
pub fn resolve_output_folder(
    save_dir: &Path,
    torrent_name: &str,
    file_count: usize,
) -> Result<PathBuf, CoreError> {
    if file_count >= 2 {
        let safe_name = validate_torrent_name(torrent_name)?;
        Ok(save_dir.join(safe_name))
    } else {
        Ok(save_dir.to_path_buf())
    }
}

/// Resolves `entry_path` strictly confined inside `root_dir`, applying `to_windows_extended_path`
/// on all filesystem checks and rejecting symlinks or NTFS reparse points escaping `root_dir`.
pub fn resolve_confined_torrent_path(
    root_dir: &Path,
    entry_path: &str,
) -> Result<PathBuf, CoreError> {
    let rel = validate_torrent_rel_path(entry_path)?;
    let ext_root = to_windows_extended_path(root_dir);
    std::fs::create_dir_all(&ext_root)?;
    let canonical_root = std::fs::canonicalize(&ext_root)?;

    let mut current = root_dir.to_path_buf();
    let mut canonical_cur = canonical_root.clone();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                current.push(seg);
                canonical_cur.push(seg);
                let ext_cur = to_windows_extended_path(&current);
                if let Ok(meta) = std::fs::symlink_metadata(&ext_cur) {
                    if meta.file_type().is_symlink() {
                        return Err(CoreError::TorrentMetadata(format!(
                            "torrent entry '{entry_path}' traverses symlink component"
                        )));
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            return Err(CoreError::TorrentMetadata(format!(
                                "torrent entry '{entry_path}' traverses NTFS reparse point"
                            )));
                        }
                    }
                    let resolved = std::fs::canonicalize(&ext_cur)?;
                    if !resolved.starts_with(&canonical_root) {
                        return Err(CoreError::TorrentMetadata(format!(
                            "torrent entry '{entry_path}' escapes save directory via symlink"
                        )));
                    }
                    canonical_cur = resolved;
                }
            }
            _ => {
                return Err(CoreError::TorrentMetadata(format!(
                    "unsafe torrent entry path rejected: '{entry_path}'"
                )));
            }
        }
    }

    if !canonical_cur.starts_with(&canonical_root) {
        return Err(CoreError::TorrentMetadata(format!(
            "torrent entry '{entry_path}' escapes save directory"
        )));
    }

    Ok(current)
}
