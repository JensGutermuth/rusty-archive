use crate::file_check::FileCheckResult;
use crate::file_info::FileInfo;
use crate::stats::StatsCollector;
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct VerifyOptions {
    pub ignore_missing: bool,
    pub only_presence: bool,
    pub delete_found: bool,
    pub dry_run: bool,
    pub quiet: bool,
}

pub struct VerifyReport<'a> {
    pub found_in_archive: Vec<&'a FileInfo>,
    pub modified: Vec<&'a Path>,
    pub missing: Vec<&'a Path>,
    pub not_in_archive: Vec<&'a Path>,
    pub error_message: Option<&'static str>,
}

fn unarchived_rel_path<'a>(
    result: &'a FileCheckResult,
    archive_sha256_digests: &HashSet<[u8; 32]>,
) -> Option<&'a Path> {
    match result {
        FileCheckResult::New(fi) => {
            (!archive_sha256_digests.contains(&fi.sha256_digest)).then_some(fi.rel_path.as_path())
        }
        FileCheckResult::NewUnhashed(rel_path) => Some(rel_path.as_path()),
        FileCheckResult::Modified(fi_mod) => (!archive_sha256_digests
            .contains(&fi_mod.current.sha256_digest))
        .then_some(fi_mod.current.rel_path.as_path()),
        FileCheckResult::ModifiedUnhashed(fi) => Some(fi.rel_path.as_path()),
        FileCheckResult::Unmodified(_) | FileCheckResult::Missing(_) => None,
    }
}

/// Returns the checked files on disk confirmed to exist in the archive.
fn files_found_in_archive<'a>(
    checked_files: &'a [FileCheckResult],
    archive_sha256_digests: Option<&HashSet<[u8; 32]>>,
) -> Vec<&'a FileInfo> {
    checked_files
        .iter()
        .filter_map(|result| match result {
            FileCheckResult::Unmodified(fi) => Some(fi),
            FileCheckResult::New(fi) => archive_sha256_digests
                .is_some_and(|digests| digests.contains(&fi.sha256_digest))
                .then_some(fi),
            FileCheckResult::Modified(fi_mod) => archive_sha256_digests
                .is_some_and(|digests| digests.contains(&fi_mod.current.sha256_digest))
                .then_some(&fi_mod.current),
            FileCheckResult::NewUnhashed(_)
            | FileCheckResult::ModifiedUnhashed(_)
            | FileCheckResult::Missing(_) => None,
        })
        .collect()
}

pub fn evaluate_verify<'a>(
    checked_files: &'a [FileCheckResult],
    options: VerifyOptions,
) -> VerifyReport<'a> {
    // Only allocate and populate the full digest set when --only-presence needs content lookup.
    let archive_sha256_digests = options.only_presence.then(|| {
        checked_files
            .iter()
            .filter_map(|f| match f {
                FileCheckResult::Unmodified(fi)
                | FileCheckResult::Missing(fi)
                | FileCheckResult::ModifiedUnhashed(fi) => Some(fi.sha256_digest),
                FileCheckResult::Modified(fi_mod) => Some(fi_mod.previous.sha256_digest),
                FileCheckResult::New(_) | FileCheckResult::NewUnhashed(_) => None,
            })
            .collect::<HashSet<_>>()
    });

    let found_in_archive = if options.delete_found {
        files_found_in_archive(checked_files, archive_sha256_digests.as_ref())
    } else {
        Vec::new()
    };

    match (options.ignore_missing, options.only_presence) {
        (true, true) => {
            let digests = archive_sha256_digests
                .as_ref()
                .expect("digests built when only_presence is true");
            let not_in_archive: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| unarchived_rel_path(f, digests))
                .collect();
            let error_message =
                (!not_in_archive.is_empty()).then_some("not all files were found in the archive");
            VerifyReport {
                found_in_archive,
                modified: Vec::new(),
                missing: Vec::new(),
                not_in_archive,
                error_message,
            }
        }
        (true, false) => {
            let modified: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| match f {
                    FileCheckResult::Modified(fi_mod) => Some(fi_mod.current.rel_path.as_path()),
                    FileCheckResult::ModifiedUnhashed(fi) => Some(fi.rel_path.as_path()),
                    _ => None,
                })
                .collect();
            let not_in_archive: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| match f {
                    FileCheckResult::New(fi) => Some(fi.rel_path.as_path()),
                    FileCheckResult::NewUnhashed(rel) => Some(rel.as_path()),
                    _ => None,
                })
                .collect();
            let error_message = (!modified.is_empty() || !not_in_archive.is_empty())
                .then_some("files modified or files not found in archive");
            VerifyReport {
                found_in_archive,
                modified,
                missing: Vec::new(),
                not_in_archive,
                error_message,
            }
        }
        (false, true) => {
            let digests = archive_sha256_digests.expect("digests built when only_presence is true");
            let not_in_archive: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| unarchived_rel_path(f, &digests))
                .collect();
            let mut missing_sha256 = digests;
            for file in checked_files {
                match file {
                    FileCheckResult::New(fi) | FileCheckResult::Unmodified(fi) => {
                        missing_sha256.remove(&fi.sha256_digest);
                    }
                    FileCheckResult::Modified(fi_mod) => {
                        missing_sha256.remove(&fi_mod.current.sha256_digest);
                    }
                    FileCheckResult::NewUnhashed(_)
                    | FileCheckResult::ModifiedUnhashed(_)
                    | FileCheckResult::Missing(_) => {}
                }
            }
            let mut missing: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| match f {
                    FileCheckResult::Missing(fi) | FileCheckResult::ModifiedUnhashed(fi)
                        if missing_sha256.contains(&fi.sha256_digest) =>
                    {
                        Some(fi.rel_path.as_path())
                    }
                    FileCheckResult::Modified(fi_mod)
                        if missing_sha256.contains(&fi_mod.previous.sha256_digest) =>
                    {
                        Some(fi_mod.previous.rel_path.as_path())
                    }
                    _ => None,
                })
                .collect();
            missing.sort_unstable();
            let error_message = (!not_in_archive.is_empty() || !missing.is_empty())
                .then_some("files not found in archive and / or files in archive not found");
            VerifyReport {
                found_in_archive,
                modified: Vec::new(),
                missing,
                not_in_archive,
                error_message,
            }
        }
        (false, false) => {
            let modified: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| match f {
                    FileCheckResult::Modified(fi_mod) => Some(fi_mod.current.rel_path.as_path()),
                    FileCheckResult::ModifiedUnhashed(fi) => Some(fi.rel_path.as_path()),
                    _ => None,
                })
                .collect();
            let missing: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| match f {
                    FileCheckResult::Missing(fi) => Some(fi.rel_path.as_path()),
                    _ => None,
                })
                .collect();
            let not_in_archive: Vec<&Path> = checked_files
                .iter()
                .filter_map(|f| match f {
                    FileCheckResult::New(fi) => Some(fi.rel_path.as_path()),
                    FileCheckResult::NewUnhashed(rel) => Some(rel.as_path()),
                    _ => None,
                })
                .collect();
            let error_message =
                (!modified.is_empty() || !missing.is_empty() || !not_in_archive.is_empty())
                    .then_some("files missing, modified and / or not found in archive");
            VerifyReport {
                found_in_archive,
                modified,
                missing,
                not_in_archive,
                error_message,
            }
        }
    }
}

/// Deletes a verified regular file after re-checking it has not changed since hashing.
fn delete_verified_file(base_path: &Path, fi: &FileInfo, out: &mut impl Write) -> Result<()> {
    let full_path = base_path.join(&fi.rel_path);
    let metadata = fs::symlink_metadata(&full_path)
        .with_context(|| format!("Failed to read metadata before deleting {:?}", full_path))?;
    if !metadata.is_file() {
        bail!(
            "Refusing to delete {:?}: path is no longer a regular file",
            full_path
        );
    }
    let current_mtime = metadata.modified().with_context(|| {
        format!(
            "Failed to read modification time before deleting {:?}",
            full_path
        )
    })?;
    if metadata.len() != fi.len || current_mtime != fi.mtime {
        bail!(
            "Refusing to delete {:?}: file changed after verification",
            full_path
        );
    }

    fs::remove_file(&full_path)
        .with_context(|| format!("Failed to delete file {:?}", full_path))?;
    writeln!(out, "DELETED: {}", fi.rel_path.display())?;
    Ok(())
}

fn delete_found_files(
    base_path: &Path,
    found_files: &[&FileInfo],
    out: &mut impl Write,
) -> Result<usize> {
    for fi in found_files {
        delete_verified_file(base_path, fi, out)?;
    }
    Ok(found_files.len())
}

/// Evaluates verification results, optionally deletes archived files, and writes status/summary output.
#[allow(clippy::too_many_arguments)]
pub fn run_verify(
    checked_files: &[FileCheckResult],
    base_path: &Path,
    options: VerifyOptions,
    archive_file_count: u64,
    target_file_count: u64,
    stats: &StatsCollector,
    elapsed: Duration,
) -> Result<()> {
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    run_verify_with_io(
        checked_files,
        base_path,
        options,
        archive_file_count,
        target_file_count,
        stats,
        elapsed,
        &mut stdout,
        &mut stderr,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_verify_with_io(
    checked_files: &[FileCheckResult],
    base_path: &Path,
    options: VerifyOptions,
    archive_file_count: u64,
    target_file_count: u64,
    stats: &StatsCollector,
    elapsed: Duration,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<()> {
    if options.dry_run && !options.delete_found {
        bail!("--dry-run requires --delete-found");
    }

    let report = evaluate_verify(checked_files, options);

    let deletion_outcome = if options.delete_found {
        if options.dry_run {
            for fi in &report.found_in_archive {
                writeln!(stdout, "WOULD DELETE: {}", fi.rel_path.display())?;
            }
            Some((report.found_in_archive.len(), true))
        } else {
            let count = delete_found_files(base_path, &report.found_in_archive, stdout)?;
            Some((count, false))
        }
    } else {
        None
    };

    for rel_path in &report.modified {
        writeln!(stdout, "MODIFIED: {}", rel_path.display())?;
    }
    for rel_path in &report.missing {
        writeln!(stdout, "MISSING: {}", rel_path.display())?;
    }
    for rel_path in &report.not_in_archive {
        writeln!(stdout, "NOT IN ARCHIVE: {}", rel_path.display())?;
    }

    if !options.quiet {
        stats.write_results_for_verify(stderr, archive_file_count, target_file_count, elapsed)?;
        match (options.ignore_missing, options.only_presence) {
            (true, true) => {
                writeln!(
                    stderr,
                    "└ {} files not found in archive",
                    report.not_in_archive.len()
                )?;
            }
            (true, false) => {
                writeln!(stderr, "└ {} files modified", report.modified.len())?;
                writeln!(
                    stderr,
                    "└ {} files not found in archive",
                    report.not_in_archive.len()
                )?;
            }
            (false, true) => {
                writeln!(
                    stderr,
                    "└ {} files not found in archive",
                    report.not_in_archive.len()
                )?;
                writeln!(
                    stderr,
                    "└ {} files in archive not found",
                    report.missing.len()
                )?;
            }
            (false, false) => {
                writeln!(stderr, "└ {} files missing", report.missing.len())?;
                writeln!(stderr, "└ {} files modified", report.modified.len())?;
                writeln!(
                    stderr,
                    "└ {} files not found in archive",
                    report.not_in_archive.len()
                )?;
            }
        }
        if let Some((count, is_dry_run)) = deletion_outcome {
            if is_dry_run {
                writeln!(stderr, "└ {} files would be deleted (dry run)", count)?;
            } else {
                writeln!(stderr, "└ {} files deleted", count)?;
            }
        }
    }

    if let Some(err_msg) = report.error_message {
        bail!(err_msg);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_check::FileCheckResultModified;
    use sha2::{Digest, Sha256};
    use std::path::PathBuf;
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn create_file_info(base_path: &Path, rel_path: &str, content: &[u8]) -> FileInfo {
        let full_path = base_path.join(rel_path);
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&full_path, content).unwrap();
        let metadata = fs::metadata(&full_path).unwrap();
        let digest: [u8; 32] = Sha256::digest(content).into();
        FileInfo {
            rel_path: PathBuf::from(rel_path),
            sha256_digest: digest,
            mtime: metadata.modified().unwrap(),
            len: metadata.len(),
            last_seen: SystemTime::now(),
            fully_read: SystemTime::now(),
        }
    }

    fn dummy_file_info(rel_path: &str, content: &[u8]) -> FileInfo {
        let digest: [u8; 32] = Sha256::digest(content).into();
        FileInfo {
            rel_path: PathBuf::from(rel_path),
            sha256_digest: digest,
            mtime: SystemTime::UNIX_EPOCH,
            len: content.len() as u64,
            last_seen: SystemTime::UNIX_EPOCH,
            fully_read: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn delete_found_ignore_missing_only_presence_keeps_unarchived_and_dirs() {
        let dir = TempDir::new().unwrap();
        let same_path = create_file_info(dir.path(), "sub/same.txt", b"archived-1");
        let moved = create_file_info(dir.path(), "sub/moved.txt", b"archived-2");
        let unarchived = create_file_info(dir.path(), "sub/keep.txt", b"not-in-archive");
        let missing = dummy_file_info("other/location.txt", b"archived-2");

        let checked_files = vec![
            FileCheckResult::Missing(missing),
            FileCheckResult::New(moved),
            FileCheckResult::New(unarchived),
            FileCheckResult::Unmodified(same_path),
        ];

        let err = run_verify(
            &checked_files,
            dir.path(),
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
            2,
            3,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "not all files were found in the archive");

        assert!(!dir.path().join("sub/same.txt").exists());
        assert!(!dir.path().join("sub/moved.txt").exists());
        assert!(dir.path().join("sub/keep.txt").is_file());
        assert!(dir.path().join("sub").is_dir());
    }

    #[test]
    fn delete_found_dry_run_preserves_all_files() {
        let dir = TempDir::new().unwrap();
        let same_path = create_file_info(dir.path(), "same.txt", b"archived");

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        run_verify_with_io(
            &[FileCheckResult::Unmodified(same_path)],
            dir.path(),
            VerifyOptions {
                ignore_missing: false,
                only_presence: false,
                delete_found: true,
                dry_run: true,
                quiet: false,
            },
            1,
            1,
            &StatsCollector::new(),
            Duration::from_millis(10),
            &mut stdout,
            &mut stderr,
        )
        .unwrap();

        assert!(dir.path().join("same.txt").is_file());
        assert_eq!(
            String::from_utf8(stdout).unwrap(),
            "WOULD DELETE: same.txt\n"
        );
        assert!(
            String::from_utf8(stderr)
                .unwrap()
                .contains("1 files would be deleted (dry run)")
        );
    }

    #[test]
    fn dry_run_without_delete_found_errors() {
        let dir = TempDir::new().unwrap();
        let err = run_verify(
            &[],
            dir.path(),
            VerifyOptions {
                ignore_missing: false,
                only_presence: false,
                delete_found: false,
                dry_run: true,
                quiet: true,
            },
            0,
            0,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("--dry-run requires --delete-found")
        );
    }

    #[test]
    fn delete_found_ignore_missing_only_presence_succeeds_when_all_found() {
        let dir = TempDir::new().unwrap();
        let unmodified = create_file_info(dir.path(), "a.txt", b"alpha");
        let current_modified = create_file_info(dir.path(), "b.txt", b"alpha");
        let prev_modified = dummy_file_info("b.txt", b"beta");
        let moved = create_file_info(dir.path(), "nested/c.txt", b"beta");

        let checked_files = vec![
            FileCheckResult::Unmodified(unmodified),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: prev_modified,
                current: current_modified,
            }),
            FileCheckResult::New(moved),
        ];

        run_verify(
            &checked_files,
            dir.path(),
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
            2,
            3,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap();

        assert!(!dir.path().join("a.txt").exists());
        assert!(!dir.path().join("b.txt").exists());
        assert!(!dir.path().join("nested/c.txt").exists());
        assert!(dir.path().join("nested").is_dir());
    }

    #[test]
    fn delete_found_only_presence_keeps_modified_unarchived_and_ignores_missing() {
        let dir = TempDir::new().unwrap();
        let current_modified = create_file_info(dir.path(), "changed.txt", b"brand-new-content");
        let prev_modified = dummy_file_info("changed.txt", b"old-content");
        let excluded_or_missing = create_file_info(dir.path(), "excluded.txt", b"keep-me");

        let checked_files = vec![
            FileCheckResult::Modified(FileCheckResultModified {
                previous: prev_modified,
                current: current_modified,
            }),
            FileCheckResult::Missing(excluded_or_missing),
        ];

        let err = run_verify(
            &checked_files,
            dir.path(),
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
            2,
            1,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "not all files were found in the archive");

        assert!(dir.path().join("changed.txt").is_file());
        assert!(dir.path().join("excluded.txt").is_file());
    }

    #[test]
    fn delete_found_strict_paths_deletes_only_unmodified() {
        let dir = TempDir::new().unwrap();
        let unmodified = create_file_info(dir.path(), "exact.txt", b"exact-data");
        let current_modified = create_file_info(dir.path(), "reused.txt", b"exact-data");
        let prev_modified = dummy_file_info("reused.txt", b"old-data");
        let moved = create_file_info(dir.path(), "moved.txt", b"old-data");

        let checked_files = vec![
            FileCheckResult::Unmodified(unmodified),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: prev_modified,
                current: current_modified,
            }),
            FileCheckResult::New(moved),
        ];

        let err = run_verify(
            &checked_files,
            dir.path(),
            VerifyOptions {
                ignore_missing: true,
                only_presence: false,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
            2,
            3,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "files modified or files not found in archive"
        );

        assert!(!dir.path().join("exact.txt").exists());
        assert!(dir.path().join("reused.txt").is_file());
        assert!(dir.path().join("moved.txt").is_file());
    }

    #[test]
    fn without_delete_found_keeps_all_files() {
        let dir = TempDir::new().unwrap();
        let unmodified = create_file_info(dir.path(), "keep.txt", b"archive-data");

        let checked_files = vec![FileCheckResult::Unmodified(unmodified)];

        run_verify(
            &checked_files,
            dir.path(),
            VerifyOptions {
                ignore_missing: false,
                only_presence: false,
                delete_found: false,
                dry_run: false,
                quiet: true,
            },
            1,
            1,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap();

        assert!(dir.path().join("keep.txt").is_file());
    }

    #[test]
    fn delete_found_with_require_all_archive_files() {
        let dir_strict = TempDir::new().unwrap();
        let present = create_file_info(dir_strict.path(), "present.txt", b"here");
        let missing = dummy_file_info("absent.txt", b"gone");

        let err = run_verify(
            &[
                FileCheckResult::Unmodified(present),
                FileCheckResult::Missing(missing),
            ],
            dir_strict.path(),
            VerifyOptions {
                ignore_missing: false,
                only_presence: false,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
            2,
            1,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "files missing, modified and / or not found in archive"
        );
        assert!(!dir_strict.path().join("present.txt").exists());

        let dir_presence = TempDir::new().unwrap();
        let moved = create_file_info(dir_presence.path(), "new/path.txt", b"payload");
        let missing_at_old_path = dummy_file_info("old/path.txt", b"payload");

        run_verify(
            &[
                FileCheckResult::New(moved),
                FileCheckResult::Missing(missing_at_old_path),
            ],
            dir_presence.path(),
            VerifyOptions {
                ignore_missing: false,
                only_presence: true,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
            1,
            1,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap();
        assert!(!dir_presence.path().join("new/path.txt").exists());
    }

    #[test]
    fn delete_refuses_if_file_changed_after_hashing() {
        let dir = TempDir::new().unwrap();
        let fi = create_file_info(dir.path(), "race.txt", b"initial");
        let full_path = dir.path().join("race.txt");
        fs::write(&full_path, b"modified-after-hash").unwrap();

        let err = run_verify(
            &[FileCheckResult::Unmodified(fi)],
            dir.path(),
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
            1,
            1,
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(err.to_string().contains("file changed after verification"));
        assert_eq!(fs::read(&full_path).unwrap(), b"modified-after-hash");
    }

    #[test]
    fn evaluate_verify_lists_mismatches_across_all_four_modes() {
        let archive_fi = dummy_file_info("size_diff.txt", b"old-bytes");
        let missing_fi = dummy_file_info("gone.txt", b"missing-bytes");
        let checked = vec![
            FileCheckResult::Missing(missing_fi),
            FileCheckResult::ModifiedUnhashed(archive_fi),
            FileCheckResult::NewUnhashed(PathBuf::from("extra.txt")),
        ];

        let strict_all = evaluate_verify(
            &checked,
            VerifyOptions {
                ignore_missing: false,
                only_presence: false,
                delete_found: true,
                dry_run: false,
                quiet: true,
            },
        );
        assert!(strict_all.found_in_archive.is_empty());
        assert_eq!(strict_all.missing, vec![Path::new("gone.txt")]);
        assert_eq!(strict_all.modified, vec![Path::new("size_diff.txt")]);
        assert_eq!(strict_all.not_in_archive, vec![Path::new("extra.txt")]);

        let strict_ignore = evaluate_verify(
            &checked,
            VerifyOptions {
                ignore_missing: true,
                only_presence: false,
                delete_found: false,
                dry_run: false,
                quiet: true,
            },
        );
        assert!(strict_ignore.missing.is_empty());
        assert_eq!(strict_ignore.modified, vec![Path::new("size_diff.txt")]);
        assert_eq!(strict_ignore.not_in_archive, vec![Path::new("extra.txt")]);

        let presence_all = evaluate_verify(
            &checked,
            VerifyOptions {
                ignore_missing: false,
                only_presence: true,
                delete_found: false,
                dry_run: false,
                quiet: true,
            },
        );
        assert_eq!(
            presence_all.missing,
            vec![Path::new("gone.txt"), Path::new("size_diff.txt")]
        );
        assert_eq!(
            presence_all.not_in_archive,
            vec![Path::new("size_diff.txt"), Path::new("extra.txt")]
        );
    }
}
