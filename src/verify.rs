use crate::file_check::FileCheckResult;
use crate::file_info::FileInfo;
use crate::stats::StatsCollector;
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct VerifyOptions {
    pub ignore_missing: bool,
    pub only_presence: bool,
    pub delete_found: bool,
}

fn unarchived_rel_path<'a>(
    result: &'a FileCheckResult,
    archive_sha256_digests: &HashSet<[u8; 32]>,
) -> Option<&'a Path> {
    match result {
        FileCheckResult::New(fi) => {
            (!archive_sha256_digests.contains(&fi.sha256_digest)).then_some(fi.rel_path.as_path())
        }
        FileCheckResult::Modified(fi_mod) => (!archive_sha256_digests
            .contains(&fi_mod.current.sha256_digest))
        .then_some(fi_mod.current.rel_path.as_path()),
        FileCheckResult::Unmodifed(_) | FileCheckResult::Missing(_) => None,
    }
}

/// Returns the checked files on disk confirmed to exist in the archive.
fn files_found_in_archive<'a>(
    checked_files: &'a [FileCheckResult],
    archive_sha256_digests: &HashSet<[u8; 32]>,
    only_presence: bool,
) -> Vec<&'a FileInfo> {
    checked_files
        .iter()
        .filter_map(|result| match result {
            FileCheckResult::Unmodifed(fi) => Some(fi),
            FileCheckResult::New(fi) if only_presence => archive_sha256_digests
                .contains(&fi.sha256_digest)
                .then_some(fi),
            FileCheckResult::Modified(fi_mod) if only_presence => archive_sha256_digests
                .contains(&fi_mod.current.sha256_digest)
                .then_some(&fi_mod.current),
            FileCheckResult::New(_)
            | FileCheckResult::Modified(_)
            | FileCheckResult::Missing(_) => None,
        })
        .collect()
}

/// Deletes a verified regular file after re-checking it has not changed since hashing.
fn delete_verified_file(base_path: &Path, fi: &FileInfo) -> Result<()> {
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
    println!("DELETED: {:}", fi.rel_path.to_string_lossy());
    Ok(())
}

fn delete_found_files(base_path: &Path, found_files: &[&FileInfo]) -> Result<usize> {
    for fi in found_files {
        delete_verified_file(base_path, fi)?;
    }
    Ok(found_files.len())
}

/// Evaluates verification results, optionally deletes archived files, and prints the summary.
pub fn run_verify(
    checked_files: &[FileCheckResult],
    base_path: &Path,
    options: VerifyOptions,
    stats: &StatsCollector,
    elapsed: Duration,
) -> Result<()> {
    let archive_sha256_digests = checked_files
        .iter()
        .filter_map(|f| match &f {
            FileCheckResult::Unmodifed(fi) | FileCheckResult::Missing(fi) => Some(fi.sha256_digest),
            FileCheckResult::Modified(fi_mod) => Some(fi_mod.previous.sha256_digest),
            FileCheckResult::New(_) => None,
        })
        .collect::<HashSet<_>>();

    let deleted = if options.delete_found {
        let found_files = files_found_in_archive(
            checked_files,
            &archive_sha256_digests,
            options.only_presence,
        );
        Some(delete_found_files(base_path, &found_files)?)
    } else {
        None
    };

    let verify_error = match (options.ignore_missing, options.only_presence) {
        (true, true) => {
            // ensure all files found are present in the archive
            let not_present = checked_files
                .iter()
                .filter(|f| {
                    if let Some(rel_path) = unarchived_rel_path(f, &archive_sha256_digests) {
                        println!("NOT IN ARCHIVE: {:}", rel_path.to_string_lossy());
                        return true;
                    }
                    false
                })
                .count();
            stats.print_results_for_verify(elapsed);
            println!("└ {} files not found in archive", not_present);
            (not_present > 0).then_some("not all files were found in the archive")
        }
        (true, false) => {
            // ensure the files found match the ones in the archive at that path
            let missing_or_modified = checked_files
                .iter()
                .filter(|f| {
                    if let FileCheckResult::Modified(fi_mod) = f {
                        println!("MODIFIED: {:}", fi_mod.current.rel_path.to_string_lossy());
                        return true;
                    }
                    false
                })
                .count();
            let new = checked_files
                .iter()
                .filter(|f| matches!(f, FileCheckResult::New(_)))
                .count();
            stats.print_results_for_verify(elapsed);
            println!("└ {} files modified", missing_or_modified);
            println!("└ {} files not found in archive", new);
            (missing_or_modified > 0 || new > 0)
                .then_some("files modified or files not found in archive")
        }
        (false, true) => {
            // ensure all files in the archive are found somewhere
            let not_present = checked_files
                .iter()
                .filter(|f| unarchived_rel_path(f, &archive_sha256_digests).is_some())
                .count();
            let mut missing_sha256 = archive_sha256_digests;
            for file in checked_files {
                match file {
                    FileCheckResult::New(fi) | FileCheckResult::Unmodifed(fi) => {
                        missing_sha256.remove(&fi.sha256_digest);
                    }
                    FileCheckResult::Modified(fi_mod) => {
                        missing_sha256.remove(&fi_mod.current.sha256_digest);
                    }
                    FileCheckResult::Missing(_) => {}
                }
            }
            stats.print_results_for_verify(elapsed);
            println!("└ {} files not found in archive", not_present);
            println!("└ {} files in archive not found", missing_sha256.len());
            (not_present > 0 || !missing_sha256.is_empty())
                .then_some("files not found in archive and / or files in archive not found")
        }
        (false, false) => {
            // ensure all files in the archive are found at their path
            let missing_or_modified = checked_files
                .iter()
                .filter(|f| {
                    matches!(
                        f,
                        FileCheckResult::Missing(_) | FileCheckResult::Modified(_)
                    )
                })
                .count();
            let new = checked_files
                .iter()
                .filter(|f| matches!(f, FileCheckResult::New(_)))
                .count();
            stats.print_results_for_verify(elapsed);
            println!("└ {} files missing or modified", missing_or_modified);
            println!("└ {} files not found in archive", new);
            (missing_or_modified > 0 || new > 0)
                .then_some("files missing, modified and / or not found in archive")
        }
    };

    if let Some(deleted) = deleted {
        println!("└ {} files deleted", deleted);
    }

    if let Some(err_msg) = verify_error {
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rusty-archive-verify-{}-{}-{}",
                prefix,
                std::process::id(),
                id
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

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
        let dir = TempDir::new("only-presence-partial");
        let same_path = create_file_info(&dir.path, "sub/same.txt", b"archived-1");
        let moved = create_file_info(&dir.path, "sub/moved.txt", b"archived-2");
        let unarchived = create_file_info(&dir.path, "sub/keep.txt", b"not-in-archive");
        let missing = dummy_file_info("other/location.txt", b"archived-2");

        let checked_files = vec![
            FileCheckResult::Missing(missing),
            FileCheckResult::New(moved),
            FileCheckResult::New(unarchived),
            FileCheckResult::Unmodifed(same_path),
        ];

        let err = run_verify(
            &checked_files,
            &dir.path,
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "not all files were found in the archive");

        assert!(!dir.path.join("sub/same.txt").exists());
        assert!(!dir.path.join("sub/moved.txt").exists());
        assert!(dir.path.join("sub/keep.txt").is_file());
        assert!(dir.path.join("sub").is_dir());
    }

    #[test]
    fn delete_found_ignore_missing_only_presence_succeeds_when_all_found() {
        let dir = TempDir::new("only-presence-all");
        let unmodified = create_file_info(&dir.path, "a.txt", b"alpha");
        let current_modified = create_file_info(&dir.path, "b.txt", b"alpha");
        let prev_modified = dummy_file_info("b.txt", b"beta");
        let moved = create_file_info(&dir.path, "nested/c.txt", b"beta");

        let checked_files = vec![
            FileCheckResult::Unmodifed(unmodified),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: prev_modified,
                current: current_modified,
            }),
            FileCheckResult::New(moved),
        ];

        run_verify(
            &checked_files,
            &dir.path,
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap();

        assert!(!dir.path.join("a.txt").exists());
        assert!(!dir.path.join("b.txt").exists());
        assert!(!dir.path.join("nested/c.txt").exists());
        assert!(dir.path.join("nested").is_dir());
    }

    #[test]
    fn delete_found_only_presence_keeps_modified_unarchived_and_ignores_missing() {
        let dir = TempDir::new("only-presence-modified-unarchived");
        let current_modified = create_file_info(&dir.path, "changed.txt", b"brand-new-content");
        let prev_modified = dummy_file_info("changed.txt", b"old-content");
        let excluded_or_missing = create_file_info(&dir.path, "excluded.txt", b"keep-me");

        let checked_files = vec![
            FileCheckResult::Modified(FileCheckResultModified {
                previous: prev_modified,
                current: current_modified,
            }),
            FileCheckResult::Missing(excluded_or_missing),
        ];

        let err = run_verify(
            &checked_files,
            &dir.path,
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "not all files were found in the archive");

        assert!(dir.path.join("changed.txt").is_file());
        assert!(dir.path.join("excluded.txt").is_file());
    }

    #[test]
    fn delete_found_strict_paths_deletes_only_unmodified() {
        let dir = TempDir::new("strict-paths");
        let unmodified = create_file_info(&dir.path, "exact.txt", b"exact-data");
        let current_modified = create_file_info(&dir.path, "reused.txt", b"exact-data");
        let prev_modified = dummy_file_info("reused.txt", b"old-data");
        let moved = create_file_info(&dir.path, "moved.txt", b"old-data");

        let checked_files = vec![
            FileCheckResult::Unmodifed(unmodified),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: prev_modified,
                current: current_modified,
            }),
            FileCheckResult::New(moved),
        ];

        let err = run_verify(
            &checked_files,
            &dir.path,
            VerifyOptions {
                ignore_missing: true,
                only_presence: false,
                delete_found: true,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "files modified or files not found in archive"
        );

        assert!(!dir.path.join("exact.txt").exists());
        assert!(dir.path.join("reused.txt").is_file());
        assert!(dir.path.join("moved.txt").is_file());
    }

    #[test]
    fn without_delete_found_keeps_all_files() {
        let dir = TempDir::new("no-delete");
        let unmodified = create_file_info(&dir.path, "keep.txt", b"archive-data");

        let checked_files = vec![FileCheckResult::Unmodifed(unmodified)];

        run_verify(
            &checked_files,
            &dir.path,
            VerifyOptions {
                ignore_missing: false,
                only_presence: false,
                delete_found: false,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap();

        assert!(dir.path.join("keep.txt").is_file());
    }

    #[test]
    fn delete_found_with_require_all_archive_files() {
        let dir_strict = TempDir::new("require-all-strict");
        let present = create_file_info(&dir_strict.path, "present.txt", b"here");
        let missing = dummy_file_info("absent.txt", b"gone");

        let err = run_verify(
            &[
                FileCheckResult::Unmodifed(present),
                FileCheckResult::Missing(missing),
            ],
            &dir_strict.path,
            VerifyOptions {
                ignore_missing: false,
                only_presence: false,
                delete_found: true,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "files missing, modified and / or not found in archive"
        );
        assert!(!dir_strict.path.join("present.txt").exists());

        let dir_presence = TempDir::new("require-all-presence");
        let moved = create_file_info(&dir_presence.path, "new/path.txt", b"payload");
        let missing_at_old_path = dummy_file_info("old/path.txt", b"payload");

        run_verify(
            &[
                FileCheckResult::New(moved),
                FileCheckResult::Missing(missing_at_old_path),
            ],
            &dir_presence.path,
            VerifyOptions {
                ignore_missing: false,
                only_presence: true,
                delete_found: true,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap();
        assert!(!dir_presence.path.join("new/path.txt").exists());
    }

    #[test]
    fn delete_refuses_if_file_changed_after_hashing() {
        let dir = TempDir::new("toctou");
        let fi = create_file_info(&dir.path, "race.txt", b"initial");
        let full_path = dir.path.join("race.txt");
        fs::write(&full_path, b"modified-after-hash").unwrap();

        let err = run_verify(
            &[FileCheckResult::Unmodifed(fi)],
            &dir.path,
            VerifyOptions {
                ignore_missing: true,
                only_presence: true,
                delete_found: true,
            },
            &StatsCollector::new(),
            Duration::from_millis(10),
        )
        .unwrap_err();
        assert!(err.to_string().contains("file changed after verification"));
        assert_eq!(fs::read(&full_path).unwrap(), b"modified-after-hash");
    }
}
