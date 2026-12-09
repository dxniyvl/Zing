use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};

use chrono::{NaiveDate, TimeZone, Utc};
use flate2::read::DeflateDecoder;
use futures_util::StreamExt;
use http::{HeaderMap, HeaderValue};
use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{Client, Method, StatusCode};
use url::Url;
use zing_ipc::{
    CookieSpec, FtpMode, ProxyConfig, ZipArchivePreview, ZipEntryInfo, redact_url_userinfo,
    sanitize_error_text,
};

use crate::error::CoreError;
use crate::net::probe::{
    ParsedContentRange, apply_request_headers, parse_content_range, probe_url_with_context,
    send_http_with_auth,
};
use crate::storage::file::{finalize_part_file, part_path_for, to_windows_extended_path};
use crate::storage::vault::CredentialVault;

const EOCD_SIG: u32 = 0x0605_4B50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4B50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4B50;
const CD_ENTRY_SIG: u32 = 0x0201_4B50;
const LFH_SIG: u32 = 0x0403_4B50;

const EOCD_MIN_LEN: usize = 22;
const ZIP64_LOCATOR_LEN: usize = 20;
const ZIP64_EOCD_MIN_LEN: usize = 56;
/// Max tail window covering a max-length 65,535-byte comment, 22-byte EOCD, AND the preceding
/// 20-byte ZIP64 EOCD Locator.
const MAX_EOCD_TAIL: u64 = (EOCD_MIN_LEN + ZIP64_LOCATOR_LEN + 65_535) as u64;
/// Hard safety cap on a remote ZIP Central Directory buffer (64 MiB).
const MAX_REMOTE_CD_BYTES: u64 = 64 * 1024 * 1024;
/// Hard safety cap on entries parsed from a remote ZIP Central Directory.
const MAX_REMOTE_ZIP_ENTRIES: usize = 250_000;
const DECOMPRESS_BUF_BYTES: usize = 64 * 1024;

/// Validates a ZIP entry path against Zip-Slip traversal (`..`), drive prefixes (`C:`),
/// rooted/UNC paths (`/`, `\`, `\\server\share`), NTFS ADS colons, and null bytes.
/// Returns a normalized relative `PathBuf` composed strictly of `Component::Normal` segments.
pub fn validate_zip_entry_path(name: &str) -> Result<PathBuf, CoreError> {
    if name.is_empty() {
        return Err(CoreError::ZipPreview("empty ZIP entry path".to_string()));
    }
    if name.contains('\0') {
        return Err(CoreError::ZipPreview(
            "ZIP entry path contains forbidden NUL byte".to_string(),
        ));
    }
    if name.chars().any(|c| {
        matches!(
            c,
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
        )
    }) {
        return Err(CoreError::ZipPreview(
            "ZIP entry path contains forbidden Unicode BiDi control character".to_string(),
        ));
    }
    if name.starts_with('/') || name.starts_with('\\') {
        return Err(CoreError::ZipPreview(format!(
            "ZIP entry path must be relative (rejected rooted/UNC path '{name}')"
        )));
    }

    // Check platform-native Path components for any drive prefix or root dir.
    for comp in Path::new(name).components() {
        match comp {
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                return Err(CoreError::ZipPreview(format!(
                    "unsafe ZIP entry path rejected: '{name}'"
                )));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }

    let trimmed = name.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return Err(CoreError::ZipPreview(format!(
            "ZIP entry path has no filename component: '{name}'"
        )));
    }

    let mut rel = PathBuf::new();
    for segment in trimmed.split(['/', '\\']) {
        if segment.is_empty() {
            continue;
        }
        if segment == "." || segment == ".." {
            return Err(CoreError::ZipPreview(format!(
                "ZIP entry path contains forbidden traversal segment '{segment}': '{name}'"
            )));
        }
        if segment.contains(':') {
            return Err(CoreError::ZipPreview(format!(
                "ZIP entry path contains forbidden drive/stream colon: '{name}'"
            )));
        }
        if segment.chars().any(char::is_control) {
            return Err(CoreError::ZipPreview(format!(
                "ZIP entry path contains control character: '{name}'"
            )));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(CoreError::ZipPreview(format!(
                "ZIP entry path contains forbidden trailing dot/space: '{name}'"
            )));
        }
        let stem = segment
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "COM1"
                | "COM2"
                | "COM3"
                | "COM4"
                | "COM5"
                | "COM6"
                | "COM7"
                | "COM8"
                | "COM9"
                | "LPT1"
                | "LPT2"
                | "LPT3"
                | "LPT4"
                | "LPT5"
                | "LPT6"
                | "LPT7"
                | "LPT8"
                | "LPT9"
        ) {
            return Err(CoreError::ZipPreview(format!(
                "ZIP entry path contains reserved Windows device name '{segment}': '{name}'"
            )));
        }
        rel.push(segment);
    }

    if rel.as_os_str().is_empty() {
        return Err(CoreError::ZipPreview(format!(
            "ZIP entry path resolved empty: '{name}'"
        )));
    }

    Ok(rel)
}

/// Resolves `entry_name` strictly confined inside `root_dir`, rejecting Zip-Slip traversal
/// and any existing symlink component that escapes `root_dir`.
pub fn resolve_confined_zip_path(root_dir: &Path, entry_name: &str) -> Result<PathBuf, CoreError> {
    let rel = validate_zip_entry_path(entry_name)?;
    let ext_root = to_windows_extended_path(root_dir);
    std::fs::create_dir_all(&ext_root)?;
    let canonical_root = std::fs::canonicalize(&ext_root)?;

    let mut current = canonical_root.clone();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                current.push(seg);
                // Use `symlink_metadata` so even dangling symlinks / NTFS junctions are caught.
                let ext_current = to_windows_extended_path(&current);
                if let Ok(meta) = std::fs::symlink_metadata(&ext_current) {
                    if meta.file_type().is_symlink() {
                        return Err(CoreError::ZipPreview(format!(
                            "ZIP entry '{entry_name}' traverses symlink component"
                        )));
                    }
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
                        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                            return Err(CoreError::ZipPreview(format!(
                                "ZIP entry '{entry_name}' traverses NTFS reparse point"
                            )));
                        }
                    }
                    let canonical_cur = std::fs::canonicalize(&ext_current)?;
                    if !canonical_cur.starts_with(&canonical_root) {
                        return Err(CoreError::ZipPreview(format!(
                            "ZIP entry '{entry_name}' escapes extraction root via symlink"
                        )));
                    }
                }
            }
            _ => {
                return Err(CoreError::ZipPreview(format!(
                    "unsafe ZIP entry path rejected: '{entry_name}'"
                )));
            }
        }
    }

    if !current.starts_with(&canonical_root) {
        return Err(CoreError::ZipPreview(format!(
            "ZIP entry '{entry_name}' escapes extraction root"
        )));
    }

    Ok(current)
}

/// Inspects a remote HTTP/HTTPS `.zip` (including ZIP64) by fetching ONLY the End of Central
/// Directory (EOCD) and Central Directory via HTTP `Range` requests (`206 Partial Content`).
pub async fn zip_preview(
    client: &Client,
    raw_url: &str,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
) -> Result<ZipArchivePreview, CoreError> {
    let probe = probe_url_with_context(
        client,
        raw_url,
        headers,
        cookies,
        FtpMode::Passive,
        proxy,
        vault,
    )
    .await?;
    if !probe.resumable {
        return Err(CoreError::ZipPreview(
            "remote server does not support HTTP Range requests required for ZIP preview"
                .to_string(),
        ));
    }
    let total_size = probe.total_bytes.ok_or_else(|| {
        CoreError::ZipPreview("remote server omitted Content-Length".to_string())
    })?;
    if total_size < EOCD_MIN_LEN as u64 {
        return Err(CoreError::ZipPreview(
            "remote file is too small to be a valid ZIP archive".to_string(),
        ));
    }

    let url = Url::parse(&probe.final_url)
        .map_err(|e| CoreError::InvalidUrl(sanitize_error_text(&e.to_string())))?;

    let mut effective_headers;
    let range_headers: &HashMap<String, String> = if let Ok(orig) = Url::parse(raw_url)
        && !orig.username().is_empty()
        && orig.origin() == url.origin()
        && !headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("authorization"))
    {
        effective_headers = headers.clone();
        let user = crate::net::probe::percent_decode(orig.username());
        let pass = orig
            .password()
            .map(crate::net::probe::percent_decode)
            .unwrap_or_default();
        effective_headers.insert(
            "Authorization".to_string(),
            crate::net::auth::build_basic_header(&user, &pass),
        );
        &effective_headers
    } else {
        headers
    };
    let mut bytes_fetched = 0u64;

    // 1. Fetch tail window to locate EOCD (+ optional ZIP64 locator/EOCD).
    let tail_len = total_size.min(MAX_EOCD_TAIL);
    let tail_start = total_size
        .checked_sub(tail_len)
        .ok_or_else(|| CoreError::ZipPreview("ZIP tail range underflow".to_string()))?;
    let tail_end = total_size
        .checked_sub(1)
        .ok_or_else(|| CoreError::ZipPreview("ZIP archive is empty".to_string()))?;
    let (tail, _) = fetch_range(
        client,
        &url,
        range_headers,
        cookies,
        proxy,
        vault,
        tail_start,
        tail_end,
        Some(total_size),
    )
    .await?;
    bytes_fetched = bytes_fetched.saturating_add(tail.len() as u64);

    let eocd_rel = find_eocd(&tail).ok_or_else(|| {
        CoreError::ZipPreview("End of Central Directory (EOCD) not found".to_string())
    })?;
    let eocd = &tail[eocd_rel..];

    let total_entries_16 = read_u16_le(eocd, 10)?;
    let cd_size_32 = read_u32_le(eocd, 12)?;
    let cd_offset_32 = read_u32_le(eocd, 16)?;
    let comment_len = read_u16_le(eocd, 20)? as usize;
    let comment_end = EOCD_MIN_LEN
        .checked_add(comment_len)
        .ok_or_else(|| CoreError::ZipPreview("EOCD comment length overflow".to_string()))?
        .min(eocd.len());
    let comment = String::from_utf8_lossy(&eocd[EOCD_MIN_LEN..comment_end]).into_owned();

    let mut is_zip64 = false;
    let mut cd_size = u64::from(cd_size_32);
    let mut cd_offset = u64::from(cd_offset_32);
    let mut expected_entries = u64::from(total_entries_16);

    // 2. Check for ZIP64 EOCD Locator immediately preceding EOCD.
    if let Some(loc_rel) = eocd_rel.checked_sub(ZIP64_LOCATOR_LEN)
        && read_u32_le(&tail[loc_rel..], 0).ok() == Some(ZIP64_LOCATOR_SIG)
    {
        is_zip64 = true;
        let z64_eocd_offset = read_u64_le(&tail[loc_rel..], 8)?;
        let z64_eocd_end_excl = z64_eocd_offset
            .checked_add(ZIP64_EOCD_MIN_LEN as u64)
            .ok_or_else(|| CoreError::ZipPreview("ZIP64 EOCD offset overflow".to_string()))?;
        if z64_eocd_end_excl > total_size {
            return Err(CoreError::ZipPreview(
                "ZIP64 End of Central Directory exceeds archive size".to_string(),
            ));
        }

        let z64_buf: Cow<'_, [u8]> = if let Some(rel_u64) = z64_eocd_offset.checked_sub(tail_start)
            && let Ok(rel) = usize::try_from(rel_u64)
            && let Some(rel_end) = rel.checked_add(ZIP64_EOCD_MIN_LEN)
            && rel_end <= tail.len()
        {
            Cow::Borrowed(&tail[rel..rel_end])
        } else {
            let z64_end_incl = z64_eocd_end_excl
                .checked_sub(1)
                .ok_or_else(|| CoreError::ZipPreview("ZIP64 EOCD range underflow".to_string()))?;
            let (fetched, _) = fetch_range(
                client,
                &url,
                range_headers,
                cookies,
                proxy,
                vault,
                z64_eocd_offset,
                z64_end_incl,
                Some(total_size),
            )
            .await?;
            bytes_fetched = bytes_fetched.saturating_add(fetched.len() as u64);
            Cow::Owned(fetched)
        };

        if z64_buf.len() < ZIP64_EOCD_MIN_LEN || read_u32_le(&z64_buf, 0)? != ZIP64_EOCD_SIG {
            return Err(CoreError::ZipPreview(
                "invalid ZIP64 End of Central Directory record".to_string(),
            ));
        }
        expected_entries = read_u64_le(&z64_buf, 32)?;
        cd_size = read_u64_le(&z64_buf, 40)?;
        cd_offset = read_u64_le(&z64_buf, 48)?;
    } else if total_entries_16 == u16::MAX || cd_size_32 == u32::MAX || cd_offset_32 == u32::MAX {
        return Err(CoreError::ZipPreview(
            "ZIP64 EOCD sentinel present without valid ZIP64 EOCD Locator".to_string(),
        ));
    }

    if cd_size > MAX_REMOTE_CD_BYTES {
        return Err(CoreError::ZipPreview(format!(
            "Central Directory size ({cd_size} bytes) exceeds {} MiB safety limit",
            MAX_REMOTE_CD_BYTES / (1024 * 1024)
        )));
    }
    let cd_end_excl = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| CoreError::ZipPreview("Central Directory offset/size overflow".to_string()))?;
    if cd_end_excl > total_size {
        return Err(CoreError::ZipPreview(
            "Central Directory bounds exceed archive size".to_string(),
        ));
    }

    // 3. Fetch ONLY the Central Directory bytes (borrow already-fetched tail slice when it fits!).
    let cd_bytes: Cow<'_, [u8]> = if cd_size == 0 {
        Cow::Borrowed(&[])
    } else if let Some(rel_u64) = cd_offset.checked_sub(tail_start)
        && let Ok(rel) = usize::try_from(rel_u64)
        && let Ok(cd_size_usize) = usize::try_from(cd_size)
        && let Some(rel_end) = rel.checked_add(cd_size_usize)
        && rel_end <= tail.len()
    {
        Cow::Borrowed(&tail[rel..rel_end])
    } else {
        let cd_end_incl = cd_end_excl
            .checked_sub(1)
            .ok_or_else(|| CoreError::ZipPreview("Central Directory range underflow".to_string()))?;
        let (fetched, _) = fetch_range(
            client,
            &url,
            range_headers,
            cookies,
            proxy,
            vault,
            cd_offset,
            cd_end_incl,
            Some(total_size),
        )
        .await?;
        bytes_fetched = bytes_fetched.saturating_add(fetched.len() as u64);
        Cow::Owned(fetched)
    };

    let entries = parse_central_directory(&cd_bytes, expected_entries, total_size)?;

    Ok(ZipArchivePreview {
        url: redact_url_userinfo(&probe.final_url),
        total_archive_bytes: total_size,
        bytes_fetched,
        is_zip64,
        comment,
        entries,
        preview_token: None,
    })
}

/// Validates a batch of remote ZIP entries against multi-entry / overlapping-LFH ZIP bombs.
pub fn validate_zip_extract_batch(entries: &[ZipEntryInfo]) -> Result<(), CoreError> {
    const MAX_ZIP_BATCH_EXTRACT_BYTES: u64 = 16 * 1024 * 1024 * 1024;
    const AGGREGATE_RATIO_MIN_BYTES: u64 = 10 * 1024 * 1024;
    const MAX_DECOMPRESSION_RATIO: u64 = 100;

    let mut total_uncompressed: u64 = 0;
    let mut total_compressed: u64 = 0;
    let mut spans: Vec<(u64, u64)> = Vec::with_capacity(entries.len());

    for entry in entries {
        if entry.is_dir {
            continue;
        }
        total_uncompressed = total_uncompressed
            .checked_add(entry.uncompressed_size)
            .ok_or_else(|| {
                CoreError::ZipPreview("ZIP batch total uncompressed size overflows u64".to_string())
            })?;
        if total_uncompressed > MAX_ZIP_BATCH_EXTRACT_BYTES {
            return Err(CoreError::ZipPreview(format!(
                "ZIP batch exceeds maximum extractable size ({MAX_ZIP_BATCH_EXTRACT_BYTES} bytes)"
            )));
        }
        total_compressed = total_compressed.saturating_add(entry.compressed_size);
        if entry.compressed_size > 0 {
            let start = entry.local_header_offset;
            let end = start
                .checked_add(30)
                .and_then(|v| v.checked_add(entry.compressed_size))
                .ok_or_else(|| {
                    CoreError::ZipPreview(format!(
                        "ZIP entry '{}' offset/size overflows u64",
                        entry.name
                    ))
                })?;
            spans.push((start, end));
        }
    }

    if total_uncompressed > AGGREGATE_RATIO_MIN_BYTES
        && (total_compressed == 0 || total_uncompressed / total_compressed > MAX_DECOMPRESSION_RATIO)
    {
        return Err(CoreError::ZipPreview(format!(
            "ZIP batch rejected: suspicious aggregate decompression ratio ({total_compressed} -> {total_uncompressed} bytes)"
        )));
    }

    spans.sort_unstable_by_key(|&(start, end)| (start, end));
    for pair in spans.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(CoreError::ZipPreview(
                "ZIP batch rejected: overlapping local file header payload spans detected"
                    .to_string(),
            ));
        }
    }

    Ok(())
}

/// Selectively downloads and extracts a single entry from a remote ZIP archive into `root_dir`,
/// enforcing strict root confinement against Zip-Slip traversal and symlinks.
#[allow(clippy::too_many_arguments)]
pub async fn extract_zip_entry_to_root(
    client: &Client,
    raw_url: &str,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    entry: &ZipEntryInfo,
    root_dir: &Path,
) -> Result<PathBuf, CoreError> {
    let dest_path = resolve_confined_zip_path(root_dir, &entry.name)?;
    extract_zip_entry(
        client,
        raw_url,
        headers,
        cookies,
        proxy,
        vault,
        entry,
        &dest_path,
    )
    .await?;
    Ok(dest_path)
}

/// Selectively downloads and extracts a single entry from a remote ZIP archive using HTTP `Range`,
/// streaming Deflate decompression directly to disk with a strict `Take` cap equal to
/// `entry.uncompressed_size` and verifying CRC-32 before atomically renaming into `dest_path`.
#[allow(clippy::too_many_arguments)]
pub async fn extract_zip_entry(
    client: &Client,
    raw_url: &str,
    headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    entry: &ZipEntryInfo,
    dest_path: &Path,
) -> Result<u64, CoreError> {
    // Always validate the entry path against Zip-Slip even when called directly.
    let _ = validate_zip_entry_path(&entry.name)?;

    // Reject traversal segments or NUL bytes in caller-provided `dest_path`.
    let dest_str = dest_path.to_string_lossy();
    if dest_str.contains('\0')
        || dest_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(CoreError::ZipPreview(format!(
            "unsafe destination path rejected: '{dest_str}'"
        )));
    }

    if entry.is_dir {
        std::fs::create_dir_all(to_windows_extended_path(dest_path))?;
        return Ok(0);
    }

    // Zip-bomb safety caps: enforce hard per-entry max size (4 GiB) and suspicious expansion ratio
    // (> 100:1 for entries larger than 1 MiB).
    const MAX_ZIP_EXTRACT_ENTRY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
    const RATIO_CHECK_MIN_BYTES: u64 = 1024 * 1024;
    const MAX_DECOMPRESSION_RATIO: u64 = 100;
    if entry.uncompressed_size > MAX_ZIP_EXTRACT_ENTRY_BYTES {
        return Err(CoreError::ZipPreview(format!(
            "ZIP entry '{}' exceeds maximum extractable size ({} bytes)",
            entry.name, entry.uncompressed_size
        )));
    }
    if entry.uncompressed_size > RATIO_CHECK_MIN_BYTES
        && (entry.compressed_size == 0
            || entry.uncompressed_size / entry.compressed_size > MAX_DECOMPRESSION_RATIO)
    {
        return Err(CoreError::ZipPreview(format!(
            "ZIP entry '{}' rejected: suspicious decompression ratio ({} -> {} bytes)",
            entry.name, entry.compressed_size, entry.uncompressed_size
        )));
    }

    let url = Url::parse(raw_url)
        .map_err(|e| CoreError::InvalidUrl(sanitize_error_text(&e.to_string())))?;

    // 1. Read the 30-byte Local File Header to locate exact compressed payload offset.
    let lfh_end_incl = entry
        .local_header_offset
        .checked_add(29)
        .ok_or_else(|| CoreError::ZipPreview("Local File Header offset overflow".to_string()))?;
    let (lfh, lfh_cr) = fetch_range(
        client,
        &url,
        headers,
        cookies,
        proxy,
        vault,
        entry.local_header_offset,
        lfh_end_incl,
        None,
    )
    .await?;
    if lfh.len() < 30 || read_u32_le(&lfh, 0)? != LFH_SIG {
        return Err(CoreError::ZipPreview(format!(
            "invalid Local File Header at offset {}",
            entry.local_header_offset
        )));
    }
    let lfh_name_len = u64::from(read_u16_le(&lfh, 26)?);
    let lfh_extra_len = u64::from(read_u16_le(&lfh, 28)?);
    let data_offset = entry
        .local_header_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(lfh_name_len))
        .and_then(|v| v.checked_add(lfh_extra_len))
        .ok_or_else(|| CoreError::ZipPreview("ZIP payload offset overflow".to_string()))?;
    let data_end_excl = data_offset
        .checked_add(entry.compressed_size)
        .ok_or_else(|| CoreError::ZipPreview("ZIP payload range overflow".to_string()))?;

    if let Some(archive_total) = lfh_cr.total
        && data_end_excl > archive_total
    {
        return Err(CoreError::ZipPreview(
            "ZIP entry compressed payload exceeds archive size".to_string(),
        ));
    }

    // Validate compression method up-front before streaming payload bytes over the network.
    if entry.compression_method != 0 && entry.compression_method != 8 {
        return Err(CoreError::ZipPreview(format!(
            "unsupported ZIP compression method {} for '{}'",
            entry.compression_method, entry.name
        )));
    }
    if entry.compression_method == 0 && entry.compressed_size != entry.uncompressed_size {
        return Err(CoreError::ZipPreview(format!(
            "stored ZIP entry size mismatch: declared {}, got {}",
            entry.uncompressed_size, entry.compressed_size
        )));
    }

    // 2. Stream ONLY this entry's compressed payload (validated 206 Partial Content) directly
    //    into a `spawn_blocking` streaming decoder + `BufWriter` + incremental CRC-32 hasher
    //    (constant ~512 KiB RAM even for multi-GB ZIP64 entries; prevents ZIP-bomb OOM).
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(to_windows_extended_path(parent)).await?;
    }
    let part_path = part_path_for(dest_path);

    let (tx, rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(8);
    let part_path_c = part_path.clone();
    let method = entry.compression_method;
    let max_bytes = entry.uncompressed_size;
    let expected_compressed = entry.compressed_size;

    let decode_handle = tokio::task::spawn_blocking(move || -> Result<(u64, u32), CoreError> {
        let out_file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(to_windows_extended_path(&part_path_c))?;
        let mut writer = BufWriter::with_capacity(DECOMPRESS_BUF_BYTES, out_file);
        let mut hasher = crc32fast::Hasher::new();
        let mut chan_reader = ChannelReader::new(rx);

        match method {
            0 => {
                let mut buf = vec![0u8; DECOMPRESS_BUF_BYTES];
                let mut total_written = 0u64;
                loop {
                    let n = chan_reader.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    let next_total = total_written.checked_add(n as u64).ok_or_else(|| {
                        CoreError::ZipPreview("stored entry size overflow".to_string())
                    })?;
                    if next_total > max_bytes {
                        return Err(CoreError::ZipPreview(format!(
                            "stored ZIP entry size mismatch: declared {max_bytes}, exceeded"
                        )));
                    }
                    hasher.update(&buf[..n]);
                    writer.write_all(&buf[..n])?;
                    total_written = next_total;
                }
                if total_written != max_bytes {
                    return Err(CoreError::ZipPreview(format!(
                        "stored ZIP entry size mismatch: declared {max_bytes}, got {total_written}"
                    )));
                }
                writer.flush()?;
                writer.into_inner().map_err(|e| e.into_error())?.sync_data()?;
                Ok((total_written, hasher.finalize()))
            }
            8 => {
                let decoder = DeflateDecoder::new(chan_reader);
                // Read at most `max_bytes + 1` so we detect if the stream tries to emit even 1
                // byte past `entry.uncompressed_size` without decompressing an unbounded bomb.
                let mut limited = decoder.take(max_bytes.saturating_add(1));
                let mut buf = vec![0u8; DECOMPRESS_BUF_BYTES];
                let mut total_written = 0u64;

                loop {
                    let n = limited
                        .read(&mut buf)
                        .map_err(|e| CoreError::ZipPreview(format!("deflate decode failed: {e}")))?;
                    if n == 0 {
                        break;
                    }
                    let next_total = total_written.checked_add(n as u64).ok_or_else(|| {
                        CoreError::ZipPreview("decompressed size overflow".to_string())
                    })?;
                    if next_total > max_bytes {
                        return Err(CoreError::ZipPreview(format!(
                            "ZIP bomb guard triggered: decompressed output exceeded declared uncompressed_size ({max_bytes} bytes)"
                        )));
                    }
                    hasher.update(&buf[..n]);
                    writer.write_all(&buf[..n])?;
                    total_written = next_total;
                }

                if total_written != max_bytes {
                    return Err(CoreError::ZipPreview(format!(
                        "deflated ZIP entry size mismatch: declared {max_bytes}, got {total_written}"
                    )));
                }
                writer.flush()?;
                writer.into_inner().map_err(|e| e.into_error())?.sync_data()?;
                Ok((total_written, hasher.finalize()))
            }
            other => Err(CoreError::ZipPreview(format!(
                "unsupported ZIP compression method {other}"
            ))),
        }
    });

    let stream_res: Result<(), CoreError> = if expected_compressed == 0 {
        drop(tx);
        Ok(())
    } else {
        let data_end_incl = data_end_excl
            .checked_sub(1)
            .ok_or_else(|| CoreError::ZipPreview("ZIP payload range underflow".to_string()))?;
        let open_res = open_range_stream(
            client,
            &url,
            headers,
            cookies,
            proxy,
            vault,
            data_offset,
            data_end_incl,
            lfh_cr.total,
        )
        .await;
        match open_res {
            Err(e) => {
                drop(tx);
                Err(e)
            }
            Ok((resp, cr, expected_len)) => {
                let allow_overrun = cr.end_inclusive > data_end_incl;
                let mut stream = resp.bytes_stream();
                let mut received = 0u64;
                let mut err: Option<CoreError> = None;
                let mut decoder_closed_early = false;
                while let Some(chunk_res) = stream.next().await {
                    let chunk = match chunk_res {
                        Ok(c) => c,
                        Err(e) => {
                            err = Some(CoreError::Network(sanitize_error_text(&e.to_string())));
                            break;
                        }
                    };
                    if allow_overrun {
                        let remaining = (expected_len - received) as usize;
                        let take = chunk.len().min(remaining);
                        received += take as u64;
                        if take > 0 && tx.send(chunk.slice(..take)).await.is_err() {
                            // Decoder terminated early (e.g. ZIP bomb guard or corrupt deflate stream).
                            decoder_closed_early = true;
                            break;
                        }
                        if received >= expected_len {
                            break;
                        }
                    } else {
                        let Some(new_len) = received.checked_add(chunk.len() as u64) else {
                            err = Some(CoreError::ZipPreview(
                                "range response length overflow".to_string(),
                            ));
                            break;
                        };
                        if new_len > expected_len {
                            err = Some(CoreError::ZipPreview(format!(
                                "range response exceeded requested length ({expected_len} bytes)"
                            )));
                            break;
                        }
                        received = new_len;
                        if tx.send(chunk).await.is_err() {
                            // Decoder terminated early (e.g. ZIP bomb guard or corrupt deflate stream).
                            decoder_closed_early = true;
                            break;
                        }
                    }
                }
                drop(tx);
                if let Some(e) = err {
                    Err(e)
                } else if !decoder_closed_early && received != expected_len {
                    Err(CoreError::ZipPreview(format!(
                        "truncated range response: expected {expected_len} bytes, got {received}"
                    )))
                } else {
                    Ok(())
                }
            }
        }
    };

    let decode_res = decode_handle
        .await
        .map_err(|e| CoreError::Internal(format!("ZIP extract task panicked: {e}")))?;

    let (written_bytes, actual_crc) = match (decode_res, stream_res) {
        // Surface decoder errors (e.g. ZIP bomb guard) first when decoder aborted early.
        (Err(dec_err), _) => {
            let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
            return Err(dec_err);
        }
        (Ok(_), Err(st_err)) => {
            let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
            return Err(st_err);
        }
        (Ok(res), Ok(())) => res,
    };

    // 4. Verify CRC-32 integrity before exposing destination path.
    if actual_crc != entry.crc32 {
        let _ = tokio::fs::remove_file(to_windows_extended_path(&part_path)).await;
        return Err(CoreError::ChecksumMismatch {
            expected: format!("{:08x}", entry.crc32),
            actual: format!("{actual_crc:08x}"),
        });
    }

    let part_c = part_path.clone();
    let dest_c = dest_path.to_path_buf();
    tokio::task::spawn_blocking(move || finalize_part_file(&part_c, &dest_c))
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))??;
    Ok(written_bytes)
}

/// Blocking `std::io::Read` adapter fed by a bounded Tokio `mpsc::Receiver<bytes::Bytes>`.
struct ChannelReader {
    rx: tokio::sync::mpsc::Receiver<bytes::Bytes>,
    cur: bytes::Bytes,
    offset: usize,
}

impl ChannelReader {
    fn new(rx: tokio::sync::mpsc::Receiver<bytes::Bytes>) -> Self {
        Self {
            rx,
            cur: bytes::Bytes::new(),
            offset: 0,
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.offset >= self.cur.len() {
            match self.rx.blocking_recv() {
                Some(chunk) => {
                    self.cur = chunk;
                    self.offset = 0;
                }
                None => return Ok(0),
            }
        }
        let avail = &self.cur[self.offset..];
        let n = avail.len().min(buf.len());
        buf[..n].copy_from_slice(&avail[..n]);
        self.offset += n;
        Ok(n)
    }
}

#[allow(clippy::too_many_arguments)]
async fn open_range_stream(
    client: &Client,
    url: &Url,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    start: u64,
    end_inclusive: u64,
    expected_total: Option<u64>,
) -> Result<(reqwest::Response, ParsedContentRange, u64), CoreError> {
    if start > end_inclusive {
        return Err(CoreError::ZipPreview(format!(
            "invalid ZIP byte range {start}-{end_inclusive}"
        )));
    }
    let expected_len = end_inclusive
        .checked_sub(start)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| CoreError::ZipPreview("ZIP byte range length overflow".to_string()))?;

    let mut headers = apply_request_headers(HeaderMap::new(), custom_headers, cookies, url);
    let val = HeaderValue::from_str(&format!("bytes={start}-{end_inclusive}"))
        .map_err(|e| CoreError::Internal(e.to_string()))?;
    headers.insert(RANGE, val);

    let resp = send_http_with_auth(client, Method::GET, url, headers, proxy, vault).await?;
    let status = resp.status();
    if status == StatusCode::OK {
        drop(resp);
        return Err(CoreError::ZipPreview(
            "remote server returned 200 OK instead of 206 Partial Content for range request"
                .to_string(),
        ));
    }
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(CoreError::HttpStatus {
            status: status.as_u16(),
            message: status
                .canonical_reason()
                .unwrap_or("HTTP error")
                .to_string(),
        });
    }

    let cr_raw = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| {
            CoreError::ZipPreview("206 Partial Content response missing Content-Range".to_string())
        })?;
    let cr = parse_content_range(cr_raw).ok_or_else(|| {
        CoreError::ZipPreview(format!("malformed Content-Range header: '{cr_raw}'"))
    })?;
    if cr.start != start || cr.end_inclusive < end_inclusive {
        return Err(CoreError::ZipPreview(format!(
            "unexpected Content-Range bytes {}-{} (requested {start}-{end_inclusive})",
            cr.start, cr.end_inclusive
        )));
    }
    if let Some(exp_t) = expected_total
        && cr.end_inclusive >= exp_t
    {
        return Err(CoreError::ZipPreview(format!(
            "unexpected Content-Range end {} for archive size {exp_t}",
            cr.end_inclusive
        )));
    }
    if let (Some(exp_t), Some(act_t)) = (expected_total, cr.total)
        && exp_t != act_t
    {
        return Err(CoreError::ZipPreview(format!(
            "remote archive size changed during ZIP preview (expected {exp_t}, got {act_t})"
        )));
    }

    Ok((resp, cr, expected_len))
}

#[allow(clippy::too_many_arguments)]
async fn fetch_range(
    client: &Client,
    url: &Url,
    custom_headers: &HashMap<String, String>,
    cookies: &[CookieSpec],
    proxy: Option<&ProxyConfig>,
    vault: Option<&CredentialVault>,
    start: u64,
    end_inclusive: u64,
    expected_total: Option<u64>,
) -> Result<(Vec<u8>, ParsedContentRange), CoreError> {
    let (resp, cr, expected_len) = open_range_stream(
        client,
        url,
        custom_headers,
        cookies,
        proxy,
        vault,
        start,
        end_inclusive,
        expected_total,
    )
    .await?;

    let allow_overrun = cr.end_inclusive > end_inclusive;

    // Stream chunks up to `expected_len` so a misbehaving server cannot force OOM.
    let expected_usize = usize::try_from(expected_len)
        .map_err(|_| CoreError::ZipPreview("requested ZIP range exceeds addressable memory".to_string()))?;
    let mut out = Vec::with_capacity(expected_usize.min(1024 * 1024));
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| CoreError::Network(sanitize_error_text(&e.to_string())))?;
        if allow_overrun {
            let remaining = (expected_len - out.len() as u64) as usize;
            let take = chunk.len().min(remaining);
            out.extend_from_slice(&chunk[..take]);
            if out.len() as u64 >= expected_len {
                break;
            }
        } else {
            let new_len = (out.len() as u64)
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| CoreError::ZipPreview("range response length overflow".to_string()))?;
            if new_len > expected_len {
                return Err(CoreError::ZipPreview(format!(
                    "range response exceeded requested length ({expected_len} bytes)"
                )));
            }
            out.extend_from_slice(&chunk);
        }
    }

    if out.len() as u64 != expected_len {
        return Err(CoreError::ZipPreview(format!(
            "truncated range response: expected {expected_len} bytes, got {}",
            out.len()
        )));
    }

    Ok((out, cr))
}

fn find_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < EOCD_MIN_LEN {
        return None;
    }
    for pos in (0..=tail.len() - EOCD_MIN_LEN).rev() {
        if read_u32_le(tail, pos).ok() == Some(EOCD_SIG) {
            let comment_len = read_u16_le(tail, pos + 20).ok()? as usize;
            if pos
                .checked_add(EOCD_MIN_LEN)
                .and_then(|v| v.checked_add(comment_len))
                == Some(tail.len())
            {
                return Some(pos);
            }
        }
    }
    None
}

fn parse_central_directory(
    cd: &[u8],
    expected_entries: u64,
    total_size: u64,
) -> Result<Vec<ZipEntryInfo>, CoreError> {
    let mut entries = Vec::with_capacity(expected_entries.min(100_000) as usize);
    let mut pos = 0usize;
    let mut idx = 0usize;

    while let Some(header_end) = pos.checked_add(46)
        && header_end <= cd.len()
    {
        if idx >= MAX_REMOTE_ZIP_ENTRIES {
            return Err(CoreError::ZipPreview(format!(
                "Central Directory exceeds maximum allowed {MAX_REMOTE_ZIP_ENTRIES} entries"
            )));
        }
        if read_u32_le(cd, pos)? != CD_ENTRY_SIG {
            return Err(CoreError::ZipPreview(format!(
                "corrupt Central Directory signature at offset {pos}"
            )));
        }

        let compression_method = read_u16_le(cd, pos + 10)?;
        let mod_time = read_u16_le(cd, pos + 12)?;
        let mod_date = read_u16_le(cd, pos + 14)?;
        let crc32 = read_u32_le(cd, pos + 16)?;
        let comp_32 = read_u32_le(cd, pos + 20)?;
        let uncomp_32 = read_u32_le(cd, pos + 24)?;
        let name_len = read_u16_le(cd, pos + 28)? as usize;
        let extra_len = read_u16_le(cd, pos + 30)? as usize;
        let comment_len = read_u16_le(cd, pos + 32)? as usize;
        let lfh_off_32 = read_u32_le(cd, pos + 42)?;

        let name_start = header_end;
        let extra_start = name_start
            .checked_add(name_len)
            .ok_or_else(|| CoreError::ZipPreview("Central Directory name length overflow".to_string()))?;
        let extra_end = extra_start
            .checked_add(extra_len)
            .ok_or_else(|| CoreError::ZipPreview("Central Directory extra length overflow".to_string()))?;
        let next_pos = extra_end
            .checked_add(comment_len)
            .ok_or_else(|| CoreError::ZipPreview("Central Directory comment length overflow".to_string()))?;
        if next_pos > cd.len() {
            return Err(CoreError::ZipPreview(
                "truncated Central Directory entry".to_string(),
            ));
        }

        let name = String::from_utf8_lossy(&cd[name_start..extra_start]).into_owned();
        let _ = validate_zip_entry_path(&name)?;
        let is_dir = name.ends_with('/') || name.ends_with('\\');

        let mut uncompressed_size = u64::from(uncomp_32);
        let mut compressed_size = u64::from(comp_32);
        let mut local_header_offset = u64::from(lfh_off_32);

        if uncomp_32 == u32::MAX || comp_32 == u32::MAX || lfh_off_32 == u32::MAX {
            parse_zip64_extra(
                &cd[extra_start..extra_end],
                uncomp_32 == u32::MAX,
                comp_32 == u32::MAX,
                lfh_off_32 == u32::MAX,
                &mut uncompressed_size,
                &mut compressed_size,
                &mut local_header_offset,
            )?;
        }

        // Bounds-check local header + compressed payload against archive `total_size`.
        let min_entry_end = local_header_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(compressed_size))
            .ok_or_else(|| CoreError::ZipPreview("ZIP entry offset/size overflow".to_string()))?;
        if min_entry_end > total_size {
            return Err(CoreError::ZipPreview(format!(
                "ZIP entry '{name}' offset/size exceeds archive size ({total_size} bytes)"
            )));
        }

        entries.push(ZipEntryInfo {
            index: idx,
            name,
            is_dir,
            compression_method,
            compressed_size,
            uncompressed_size,
            crc32,
            modified_timestamp_ms: decode_dos_datetime_ms(mod_date, mod_time),
            local_header_offset,
        });

        idx += 1;
        pos = next_pos;
    }

    Ok(entries)
}

fn parse_zip64_extra(
    extra: &[u8],
    need_uncomp: bool,
    need_comp: bool,
    need_lfh_off: bool,
    uncomp_out: &mut u64,
    comp_out: &mut u64,
    lfh_out: &mut u64,
) -> Result<(), CoreError> {
    let mut pos = 0usize;
    while let Some(data_start) = pos.checked_add(4)
        && data_start <= extra.len()
    {
        let header_id = read_u16_le(extra, pos)?;
        let data_size = read_u16_le(extra, pos + 2)? as usize;
        let data_end = data_start
            .checked_add(data_size)
            .ok_or_else(|| CoreError::ZipPreview("ZIP64 extra field length overflow".to_string()))?;
        if data_end > extra.len() {
            return Err(CoreError::ZipPreview(
                "truncated ZIP extra field header".to_string(),
            ));
        }
        if header_id == 0x0001 {
            let field = &extra[data_start..data_end];
            let mut fpos = 0usize;
            if need_uncomp {
                *uncomp_out = read_u64_le(field, fpos)?;
                fpos = fpos.checked_add(8).ok_or_else(|| {
                    CoreError::ZipPreview("ZIP64 extra field offset overflow".to_string())
                })?;
            }
            if need_comp {
                *comp_out = read_u64_le(field, fpos)?;
                fpos = fpos.checked_add(8).ok_or_else(|| {
                    CoreError::ZipPreview("ZIP64 extra field offset overflow".to_string())
                })?;
            }
            if need_lfh_off {
                *lfh_out = read_u64_le(field, fpos)?;
            }
            return Ok(());
        }
        pos = data_end;
    }

    Err(CoreError::ZipPreview(
        "ZIP64 u32::MAX sentinel present without required 0x0001 ZIP64 extra field".to_string(),
    ))
}

fn decode_dos_datetime_ms(dos_date: u16, dos_time: u16) -> Option<i64> {
    if dos_date == 0 {
        return None;
    }
    let year = i32::from((dos_date >> 9) & 0x7F) + 1980;
    let month = u32::from((dos_date >> 5) & 0x0F);
    let day = u32::from(dos_date & 0x1F);
    let hour = u32::from((dos_time >> 11) & 0x1F);
    let min = u32::from((dos_time >> 5) & 0x3F);
    let sec = u32::from((dos_time & 0x1F) * 2).min(59);

    let nd = NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, min, sec)?;
    Some(Utc.from_utc_datetime(&nd).timestamp_millis())
}

fn read_u16_le(buf: &[u8], offset: usize) -> Result<u16, CoreError> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| CoreError::ZipPreview("offset overflow reading u16".to_string()))?;
    let bytes: [u8; 2] = buf
        .get(offset..end)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| CoreError::ZipPreview("unexpected EOF reading u16".to_string()))?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], offset: usize) -> Result<u32, CoreError> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| CoreError::ZipPreview("offset overflow reading u32".to_string()))?;
    let bytes: [u8; 4] = buf
        .get(offset..end)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| CoreError::ZipPreview("unexpected EOF reading u32".to_string()))?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(buf: &[u8], offset: usize) -> Result<u64, CoreError> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| CoreError::ZipPreview("offset overflow reading u64".to_string()))?;
    let bytes: [u8; 8] = buf
        .get(offset..end)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| CoreError::ZipPreview("unexpected EOF reading u64".to_string()))?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zip_slip_paths() {
        for bad in [
            "../evil.txt",
            "a/../../evil.txt",
            "a\\..\\..\\evil.txt",
            "/etc/passwd",
            "\\Windows\\System32\\cmd.exe",
            "\\\\server\\share\\file.bin",
            "C:\\Users\\evil.exe",
            "C:/Users/evil.exe",
            "file.txt:ads",
            "dir/file\0.txt",
        ] {
            assert!(
                validate_zip_entry_path(bad).is_err(),
                "expected Zip-Slip path '{bad}' to be rejected"
            );
        }

        let ok = validate_zip_entry_path("docs/readme.txt").expect("valid relative path");
        assert_eq!(ok, PathBuf::from("docs").join("readme.txt"));
    }

    #[tokio::test]
    async fn zip_preview_preserves_embedded_basic_auth_across_range_requests() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut zip_buf = Vec::new();
        {
            let cur = std::io::Cursor::new(&mut zip_buf);
            let mut zw = MinimalZipWriter::new(cur);
            zw.add_stored_file("hello.txt", b"hello-zip");
            zw.finish();
        }
        let zip_arc = std::sync::Arc::new(zip_buf);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let expected_auth = format!(
            "authorization: {}",
            crate::net::auth::build_basic_header("alice", "s3cr3t").to_ascii_lowercase()
        );

        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let zip_data = zip_arc.clone();
                let exp_auth = expected_auth.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let req_lower = req.to_ascii_lowercase();
                    if !req_lower.contains(&exp_auth) {
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"zip\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let total = zip_data.len();
                    if req.starts_with("HEAD ") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        return;
                    }
                    let mut start = 0usize;
                    let mut end = total - 1;
                    for line in req.lines() {
                        if let Some(rest) = line.to_ascii_lowercase().strip_prefix("range: bytes=")
                            && let Some((a, b)) = rest.trim().split_once('-')
                        {
                            start = a.parse().unwrap_or(0);
                            end = b.parse().unwrap_or(total - 1).min(total - 1);
                        }
                    }
                    let slice = &zip_data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(slice).await;
                });
            }
        });

        let client = Client::builder().no_proxy().build().expect("client");
        let url = format!("http://alice:s3cr3t@{addr}/archive.zip");
        let preview = zip_preview(&client, &url, &HashMap::new(), &[], None, None)
            .await
            .expect("basic auth zip preview");
        assert!(!preview.url.contains("alice"));
        assert!(!preview.url.contains("s3cr3t"));
        assert_eq!(preview.entries.len(), 1);
        assert_eq!(preview.entries[0].name, "hello.txt");
        server.abort();
    }

    struct MinimalZipWriter<W: Write> {
        inner: W,
        offset: u32,
        entries: Vec<(String, u32, u32, u32)>,
    }

    impl<W: Write> MinimalZipWriter<W> {
        fn new(inner: W) -> Self {
            Self {
                inner,
                offset: 0,
                entries: Vec::new(),
            }
        }

        fn add_stored_file(&mut self, name: &str, data: &[u8]) {
            let crc = crc32fast::hash(data);
            let len = data.len() as u32;
            let name_b = name.as_bytes();
            let lfh_off = self.offset;
            let mut lfh = Vec::with_capacity(30 + name_b.len());
            lfh.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            lfh.extend_from_slice(&20u16.to_le_bytes());
            lfh.extend_from_slice(&0u16.to_le_bytes());
            lfh.extend_from_slice(&0u16.to_le_bytes());
            lfh.extend_from_slice(&0u16.to_le_bytes());
            lfh.extend_from_slice(&0u16.to_le_bytes());
            lfh.extend_from_slice(&crc.to_le_bytes());
            lfh.extend_from_slice(&len.to_le_bytes());
            lfh.extend_from_slice(&len.to_le_bytes());
            lfh.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
            lfh.extend_from_slice(&0u16.to_le_bytes());
            lfh.extend_from_slice(name_b);
            self.inner.write_all(&lfh).unwrap();
            self.inner.write_all(data).unwrap();
            self.offset += lfh.len() as u32 + len;
            self.entries.push((name.to_string(), crc, len, lfh_off));
        }

        fn finish(mut self) {
            let cd_start = self.offset;
            let mut cd_size = 0u32;
            for (name, crc, len, lfh_off) in &self.entries {
                let name_b = name.as_bytes();
                let mut cdh = Vec::with_capacity(46 + name_b.len());
                cdh.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
                cdh.extend_from_slice(&20u16.to_le_bytes());
                cdh.extend_from_slice(&20u16.to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&crc.to_le_bytes());
                cdh.extend_from_slice(&len.to_le_bytes());
                cdh.extend_from_slice(&len.to_le_bytes());
                cdh.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&0u16.to_le_bytes());
                cdh.extend_from_slice(&0u32.to_le_bytes());
                cdh.extend_from_slice(&lfh_off.to_le_bytes());
                cdh.extend_from_slice(name_b);
                self.inner.write_all(&cdh).unwrap();
                cd_size += cdh.len() as u32;
            }
            let count = self.entries.len() as u16;
            let mut eocd = Vec::with_capacity(22);
            eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
            eocd.extend_from_slice(&0u16.to_le_bytes());
            eocd.extend_from_slice(&0u16.to_le_bytes());
            eocd.extend_from_slice(&count.to_le_bytes());
            eocd.extend_from_slice(&count.to_le_bytes());
            eocd.extend_from_slice(&cd_size.to_le_bytes());
            eocd.extend_from_slice(&cd_start.to_le_bytes());
            eocd.extend_from_slice(&0u16.to_le_bytes());
            self.inner.write_all(&eocd).unwrap();
        }
    }

    #[test]
    fn rejects_unicode_bidi_control_chars_in_zip_entry_paths() {
        assert!(validate_zip_entry_path("safe\u{202E}exe.txt").is_err());
        assert!(validate_zip_entry_path("dir/\u{2066}hidden.pdf").is_err());
    }

    #[test]
    fn validate_zip_extract_batch_rejects_overlapping_lfh_zip_bombs() {
        let mk = |index: usize, name: &str, offset: u64, comp: u64, uncomp: u64| ZipEntryInfo {
            index,
            name: name.to_string(),
            compressed_size: comp,
            uncompressed_size: uncomp,
            compression_method: 8,
            crc32: 0,
            local_header_offset: offset,
            is_dir: false,
            modified_timestamp_ms: None,
        };
        // Non-overlapping normal entries succeed
        assert!(
            validate_zip_extract_batch(&[
                mk(0, "a.bin", 0, 1000, 2000),
                mk(1, "b.bin", 2000, 1000, 2000),
            ])
            .is_ok()
        );
        // Overlapping LFH payloads rejected
        assert!(
            validate_zip_extract_batch(&[
                mk(0, "a.bin", 0, 1000, 5_000_000),
                mk(1, "b.bin", 0, 1000, 5_000_000),
            ])
            .is_err()
        );
    }
}
