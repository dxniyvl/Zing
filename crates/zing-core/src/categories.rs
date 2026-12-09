use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use url::Url;
use zing_ipc::{CategoryKind, CategoryRule, ConflictPolicy};

use crate::error::CoreError;
use crate::storage::file::{part_path_for, to_windows_extended_path, unique_target_path};

/// Returns the default IDM-compatible category rules rooted under `base_save_dir`.
pub fn default_categories(base_save_dir: &Path) -> Vec<CategoryRule> {
    let sub = |folder: &str| base_save_dir.join(folder).to_string_lossy().into_owned();
    let s = |list: &[&str]| list.iter().map(|v| (*v).to_string()).collect::<Vec<_>>();

    vec![
        CategoryRule {
            id: "compressed".to_string(),
            name: "Compressed".to_string(),
            kind: CategoryKind::Compressed,
            save_dir: sub("Compressed"),
            extensions: s(&[
                "zip", "rar", "7z", "tar", "gz", "tgz", "xz", "bz2", "zst", "iso", "cab", "ace",
                "arj", "lzh", "r00", "r01",
            ]),
            mime_patterns: s(&[
                "application/zip",
                "application/x-7z-compressed",
                "application/x-rar-compressed",
                "application/gzip",
                "application/x-tar",
            ]),
            domain_patterns: Vec::new(),
            priority: 10,
            builtin: true,
        },
        CategoryRule {
            id: "documents".to_string(),
            name: "Documents".to_string(),
            kind: CategoryKind::Documents,
            save_dir: sub("Documents"),
            extensions: s(&[
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "csv", "rtf",
                "odt", "ods", "odp", "epub",
            ]),
            mime_patterns: s(&[
                "application/pdf",
                "text/*",
                "application/msword",
                "application/vnd.openxmlformats-officedocument.*",
            ]),
            domain_patterns: Vec::new(),
            priority: 10,
            builtin: true,
        },
        CategoryRule {
            id: "music".to_string(),
            name: "Music".to_string(),
            kind: CategoryKind::Music,
            save_dir: sub("Music"),
            extensions: s(&[
                "mp3", "flac", "wav", "aac", "ogg", "opus", "m4a", "wma", "mid", "mpa", "ra",
                "ram",
            ]),
            mime_patterns: s(&["audio/*"]),
            domain_patterns: Vec::new(),
            priority: 10,
            builtin: true,
        },
        CategoryRule {
            id: "programs".to_string(),
            name: "Programs".to_string(),
            kind: CategoryKind::Programs,
            save_dir: sub("Programs"),
            extensions: s(&[
                "exe", "msi", "msix", "appx", "bat", "cmd", "ps1", "dmg", "deb", "rpm", "apk",
                "appimage",
            ]),
            mime_patterns: s(&[
                "application/x-msdownload",
                "application/vnd.microsoft.portable-executable",
                "application/x-msi",
            ]),
            domain_patterns: Vec::new(),
            priority: 10,
            builtin: true,
        },
        CategoryRule {
            id: "video".to_string(),
            name: "Video".to_string(),
            kind: CategoryKind::Video,
            save_dir: sub("Video"),
            extensions: s(&[
                "mp4", "mkv", "webm", "avi", "mov", "wmv", "flv", "m4v", "mpg", "mpeg", "ts",
                "3gp", "asf", "qt",
            ]),
            mime_patterns: s(&["video/*"]),
            domain_patterns: Vec::new(),
            priority: 10,
            builtin: true,
        },
        CategoryRule {
            id: "general".to_string(),
            name: "General".to_string(),
            kind: CategoryKind::General,
            save_dir: base_save_dir.to_string_lossy().into_owned(),
            extensions: Vec::new(),
            mime_patterns: Vec::new(),
            domain_patterns: Vec::new(),
            priority: -100,
            builtin: true,
        },
    ]
}

/// Evaluates `rules` against `(url, filename, content_type)` and returns the highest-priority match.
///
/// Scoring priority:
/// 1. Explicit rule `priority` (custom user categories typically use `priority >= 100`).
/// 2. Non-builtin rules outrank built-in rules at equal priority.
/// 3. Specificity: Domain/URL wildcard (+300) > Extension (+200) > MIME pattern (+100).
/// 4. Falls back to `"general"` catch-all if no rule matches.
pub fn match_category(
    rules: &[CategoryRule],
    url: &str,
    filename: &str,
    content_type: Option<&str>,
) -> Option<CategoryRule> {
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let mime = content_type
        .map(|ct| ct.split(';').next().unwrap_or(ct).trim().to_ascii_lowercase())
        .unwrap_or_default();
    let host = Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();
    let url_lower = url.to_ascii_lowercase();

    let mut best: Option<(i64, &CategoryRule)> = None;
    let mut fallback: Option<&CategoryRule> = None;

    for rule in rules {
        if rule.extensions.is_empty()
            && rule.mime_patterns.is_empty()
            && rule.domain_patterns.is_empty()
        {
            if rule.kind == CategoryKind::General || rule.id == "general" {
                fallback = Some(rule);
            }
            continue;
        }

        let mut specificity = 0i64;

        if !rule.domain_patterns.is_empty()
            && rule.domain_patterns.iter().any(|pat| {
                let p = pat.trim().to_ascii_lowercase();
                if p.is_empty() {
                    return false;
                }
                if p.contains('/') || p.contains("://") {
                    wildcard_match(&p, &url_lower)
                } else {
                    wildcard_match(&p, &host)
                }
            })
        {
            specificity = specificity.max(300);
        }

        if !ext.is_empty()
            && rule
                .extensions
                .iter()
                .any(|e| e.trim().trim_start_matches('.').eq_ignore_ascii_case(&ext))
        {
            specificity = specificity.max(200);
        }

        if !mime.is_empty()
            && rule.mime_patterns.iter().any(|pat| {
                let p = pat.trim().to_ascii_lowercase();
                !p.is_empty() && wildcard_match(&p, &mime)
            })
        {
            specificity = specificity.max(100);
        }

        if specificity > 0 {
            let builtin_bonus = if rule.builtin { 0i64 } else { 500i64 };
            let score = i64::from(rule.priority) * 10_000 + builtin_bonus + specificity;
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, rule));
            }
        }
    }

    best.map(|(_, r)| r.clone())
        .or_else(|| fallback.cloned())
        .or_else(|| rules.first().cloned())
}

/// Resolves the configured destination folder for an explicit `CategoryKind` override.
/// Prefers the matching built-in category ID (e.g. `"programs"`, `"music"`), falling back to
/// the highest-priority rule sharing `kind`.
pub fn resolve_category_save_dir(rules: &[CategoryRule], kind: CategoryKind) -> Option<String> {
    let builtin_id = match kind {
        CategoryKind::Compressed => "compressed",
        CategoryKind::Documents => "documents",
        CategoryKind::Music => "music",
        CategoryKind::Programs => "programs",
        CategoryKind::Video => "video",
        CategoryKind::General => "general",
    };
    rules
        .iter()
        .find(|r| r.id == builtin_id && !r.save_dir.is_empty())
        .or_else(|| rules.iter().find(|r| r.kind == kind && !r.save_dir.is_empty()))
        .map(|r| r.save_dir.clone())
}

/// Case-sensitive glob matcher supporting `*` (0+ chars) and `?` (single char).
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s) = star_idx {
            pi = s + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Resolution outcome for a target file path under a `ConflictPolicy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub final_path: PathBuf,
    pub part_path: PathBuf,
    pub resume_existing_part: bool,
}

/// Atomically claimed `.zingpart` target handle and resolved paths under a `ConflictPolicy`.
#[derive(Debug)]
pub struct ClaimedTarget {
    pub final_path: PathBuf,
    pub part_path: PathBuf,
    pub file: File,
    pub resume_existing_part: bool,
    pub existing_part_len: u64,
}

/// Atomically claims a `.zingpart` file on disk according to `ConflictPolicy`, eliminating
/// TOCTOU filename collision races across concurrent downloads.
pub fn claim_target_path(
    dir: &Path,
    filename: &str,
    policy: ConflictPolicy,
) -> Result<ClaimedTarget, CoreError> {
    let eff_dir = to_windows_extended_path(dir);
    std::fs::create_dir_all(&eff_dir)?;
    let desired = dir.join(filename);
    let desired_part = part_path_for(&desired);
    let desired_fs = to_windows_extended_path(&desired);
    let desired_part_fs = to_windows_extended_path(&desired_part);

    match policy {
        ConflictPolicy::AutoRename => {
            let path = Path::new(filename);
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("download");
            let ext = path.extension().and_then(|s| s.to_str());

            for n in 0..10_000usize {
                let candidate_final = if n == 0 {
                    desired.clone()
                } else {
                    let next_name = match ext {
                        Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
                        _ => format!("{stem} ({n})"),
                    };
                    dir.join(next_name)
                };
                let candidate_final_fs = to_windows_extended_path(&candidate_final);

                if candidate_final_fs.exists() {
                    continue;
                }
                let candidate_part = part_path_for(&candidate_final);
                let candidate_part_fs = to_windows_extended_path(&candidate_part);
                let mut opts = OpenOptions::new();
                opts.read(true).write(true).create_new(true);
                crate::storage::file::apply_windows_overlapped_flag(&mut opts);
                match opts.open(&candidate_part_fs)
                {
                    Ok(file) => {
                        // Re-check final path after claiming `.zingpart` in case a concurrent
                        // download finalized into `candidate_final` right before `create_new`.
                        if candidate_final_fs.exists() {
                            drop(file);
                            let _ = std::fs::remove_file(&candidate_part_fs);
                            continue;
                        }
                        return Ok(ClaimedTarget {
                            final_path: candidate_final,
                            part_path: candidate_part,
                            file,
                            resume_existing_part: false,
                            existing_part_len: 0,
                        });
                    }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(CoreError::Io(e)),
                }
            }

            let fallback_final = dir.join(format!("{}_{filename}", uuid::Uuid::now_v7()));
            let fallback_part = part_path_for(&fallback_final);
            let fallback_part_fs = to_windows_extended_path(&fallback_part);
            let mut fallback_opts = OpenOptions::new();
            fallback_opts.read(true).write(true).create_new(true);
            crate::storage::file::apply_windows_overlapped_flag(&mut fallback_opts);
            let file = fallback_opts.open(&fallback_part_fs)?;
            Ok(ClaimedTarget {
                final_path: fallback_final,
                part_path: fallback_part,
                file,
                resume_existing_part: false,
                existing_part_len: 0,
            })
        }
        ConflictPolicy::Overwrite => {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create(true).truncate(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // Exclusive writer lock (`FILE_SHARE_READ`) prevents a concurrent download from
                // truncating or writing into an actively running `.zingpart`.
                opts.share_mode(0x0000_0001);
            }
            crate::storage::file::apply_windows_overlapped_flag(&mut opts);
            let file = opts.open(&desired_part_fs).map_err(|e| {
                if e.raw_os_error() == Some(32) {
                    CoreError::FileConflict {
                        path: desired.to_string_lossy().into_owned(),
                    }
                } else {
                    CoreError::Io(e)
                }
            })?;
            Ok(ClaimedTarget {
                final_path: desired,
                part_path: desired_part,
                file,
                resume_existing_part: false,
                existing_part_len: 0,
            })
        }
        ConflictPolicy::Prompt => {
            if desired_fs.exists() {
                return Err(CoreError::FileConflict {
                    path: desired.to_string_lossy().into_owned(),
                });
            }
            let mut prompt_opts = OpenOptions::new();
            prompt_opts.read(true).write(true).create_new(true);
            crate::storage::file::apply_windows_overlapped_flag(&mut prompt_opts);
            match prompt_opts.open(&desired_part_fs)
            {
                Ok(file) => {
                    if desired_fs.exists() {
                        drop(file);
                        let _ = std::fs::remove_file(&desired_part_fs);
                        return Err(CoreError::FileConflict {
                            path: desired.to_string_lossy().into_owned(),
                        });
                    }
                    Ok(ClaimedTarget {
                        final_path: desired,
                        part_path: desired_part,
                        file,
                        resume_existing_part: false,
                        existing_part_len: 0,
                    })
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => Err(CoreError::FileConflict {
                    path: desired.to_string_lossy().into_owned(),
                }),
                Err(e) => Err(CoreError::Io(e)),
            }
        }
        ConflictPolicy::ResumeExisting => {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                opts.share_mode(0x0000_0001);
            }
            crate::storage::file::apply_windows_overlapped_flag(&mut opts);
            match opts.open(&desired_part_fs) {
                Ok(file) => {
                    let existing_part_len = file.metadata()?.len();
                    Ok(ClaimedTarget {
                        final_path: desired,
                        part_path: desired_part,
                        file,
                        resume_existing_part: true,
                        existing_part_len,
                    })
                }
                Err(e) if e.raw_os_error() == Some(32) => Err(CoreError::FileConflict {
                    path: desired.to_string_lossy().into_owned(),
                }),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if desired_fs.exists() {
                        return Err(CoreError::FileConflict {
                            path: desired.to_string_lossy().into_owned(),
                        });
                    }
                    let mut resume_opts = OpenOptions::new();
                    resume_opts.read(true).write(true).create_new(true);
                    crate::storage::file::apply_windows_overlapped_flag(&mut resume_opts);
                    match resume_opts.open(&desired_part_fs)
                    {
                        Ok(file) => {
                            if desired_fs.exists() {
                                drop(file);
                                let _ = std::fs::remove_file(&desired_part_fs);
                                return Err(CoreError::FileConflict {
                                    path: desired.to_string_lossy().into_owned(),
                                });
                            }
                            Ok(ClaimedTarget {
                                final_path: desired,
                                part_path: desired_part,
                                file,
                                resume_existing_part: false,
                                existing_part_len: 0,
                            })
                        }
                        Err(e2) if e2.kind() == ErrorKind::AlreadyExists => {
                            Err(CoreError::FileConflict {
                                path: desired.to_string_lossy().into_owned(),
                            })
                        }
                        Err(e2) => Err(CoreError::Io(e2)),
                    }
                }
                Err(e) => Err(CoreError::Io(e)),
            }
        }
    }
}

/// Resolves destination filename collisions cleanly according to `ConflictPolicy`.
pub fn resolve_target_path(
    dir: &Path,
    filename: &str,
    policy: ConflictPolicy,
) -> Result<ResolvedTarget, CoreError> {
    let desired = dir.join(filename);
    let desired_part = part_path_for(&desired);

    match policy {
        ConflictPolicy::AutoRename => {
            let final_path = unique_target_path(dir, filename);
            let part_path = part_path_for(&final_path);
            Ok(ResolvedTarget {
                final_path,
                part_path,
                resume_existing_part: false,
            })
        }
        ConflictPolicy::Overwrite => Ok(ResolvedTarget {
            final_path: desired,
            part_path: desired_part,
            resume_existing_part: false,
        }),
        ConflictPolicy::Prompt => {
            if to_windows_extended_path(&desired).exists()
                || to_windows_extended_path(&desired_part).exists()
            {
                return Err(CoreError::FileConflict {
                    path: desired.to_string_lossy().into_owned(),
                });
            }
            Ok(ResolvedTarget {
                final_path: desired,
                part_path: desired_part,
                resume_existing_part: false,
            })
        }
        ConflictPolicy::ResumeExisting => {
            if to_windows_extended_path(&desired_part).exists() {
                Ok(ResolvedTarget {
                    final_path: desired,
                    part_path: desired_part,
                    resume_existing_part: true,
                })
            } else if to_windows_extended_path(&desired).exists() {
                Err(CoreError::FileConflict {
                    path: desired.to_string_lossy().into_owned(),
                })
            } else {
                Ok(ResolvedTarget {
                    final_path: desired,
                    part_path: desired_part,
                    resume_existing_part: false,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn category_matching_respects_custom_priority_and_wildcards() {
        let mut rules = default_categories(Path::new(r"C:\Downloads"));
        rules.push(CategoryRule {
            id: "github-releases".to_string(),
            name: "GitHub Releases".to_string(),
            kind: CategoryKind::Programs,
            save_dir: r"C:\Downloads\GitHub".to_string(),
            extensions: Vec::new(),
            mime_patterns: Vec::new(),
            domain_patterns: vec!["*.github.com".to_string()],
            priority: 100,
            builtin: false,
        });

        // Custom domain wildcard overrides built-in `.zip` Compressed category.
        let m1 = match_category(
            &rules,
            "https://objects.github.com/releases/zing-v1.zip",
            "zing-v1.zip",
            Some("application/zip"),
        )
        .expect("matched");
        assert_eq!(m1.id, "github-releases");

        // Built-in extension match works on regular domains.
        let m2 = match_category(
            &rules,
            "https://cdn.example.com/archive.7z",
            "archive.7z",
            None,
        )
        .expect("matched");
        assert_eq!(m2.id, "compressed");

        // MIME match works when extension is generic `.bin`.
        let m3 = match_category(
            &rules,
            "https://media.example.com/stream.bin",
            "stream.bin",
            Some("video/mp4; codecs=avc1"),
        )
        .expect("matched");
        assert_eq!(m3.id, "video");
    }

    #[test]
    fn conflict_policies_rename_overwrite_and_prompt() {
        let tmp = TempDir::new().expect("tmp");
        std::fs::write(tmp.path().join("report.pdf"), b"v1").expect("write");

        let renamed = resolve_target_path(tmp.path(), "report.pdf", ConflictPolicy::AutoRename)
            .expect("auto rename");
        assert_eq!(
            renamed.final_path.file_name().and_then(|s| s.to_str()),
            Some("report (1).pdf")
        );

        let overwrite = resolve_target_path(tmp.path(), "report.pdf", ConflictPolicy::Overwrite)
            .expect("overwrite");
        assert_eq!(overwrite.final_path, tmp.path().join("report.pdf"));

        let prompt_err = resolve_target_path(tmp.path(), "report.pdf", ConflictPolicy::Prompt);
        assert!(matches!(prompt_err, Err(CoreError::FileConflict { .. })));
    }
}
