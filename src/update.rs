use crate::file_check::FileCheckResult;
use crate::scanner::ScanResult;
use crate::state::write_state;
use anyhow::Result;
use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::time::Duration;
use time::UtcOffset;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateReport {
    pub files_checked: u64,
    pub files_read: u64,
    pub bytes_read: u64,
    pub files_new: u64,
    pub files_modified: u64,
    pub files_unchanged: u64,
    pub files_unchanged_size: u64,
    pub files_moved_or_deduped: u64,
    pub files_missing: u64,
    pub files_not_found: u64,
    pub elapsed: Duration,
}

pub struct UpdateDeduplication {
    pub checked_files: Vec<FileCheckResult>,
    pub duplicates_removed: u64,
    pub files_new: u64,
    pub files_modified: u64,
    pub files_unchanged: u64,
    pub files_unchanged_size: u64,
    pub files_missing: u64,
}

pub fn deduplicate_checked_files(checked_files: Vec<FileCheckResult>) -> UpdateDeduplication {
    let present_sha256_digests = checked_files
        .iter()
        .filter_map(|f| match f {
            FileCheckResult::New(fi) | FileCheckResult::Unmodified(fi) => Some(fi.sha256_digest),
            FileCheckResult::Modified(fi_mod) => Some(fi_mod.current.sha256_digest),
            FileCheckResult::Missing(_)
            | FileCheckResult::NewUnhashed(_)
            | FileCheckResult::ModifiedUnhashed(_) => None,
        })
        .collect::<HashSet<_>>();

    let mut duplicates_removed = 0_u64;
    let checked_files_deduped = checked_files
        .into_iter()
        .filter_map(|f| match f {
            FileCheckResult::Missing(fi) => {
                if present_sha256_digests.contains(&fi.sha256_digest) {
                    duplicates_removed += 1;
                    None
                } else {
                    Some(FileCheckResult::Missing(fi))
                }
            }
            FileCheckResult::Modified(mod_fi) => {
                if present_sha256_digests.contains(&mod_fi.previous.sha256_digest) {
                    duplicates_removed += 1;
                    // Previous version was a duplicate, consider this to be new
                    Some(FileCheckResult::New(mod_fi.current))
                } else {
                    Some(FileCheckResult::Modified(mod_fi))
                }
            }
            other => Some(other),
        })
        .collect::<Vec<_>>();

    let mut files_new = 0_u64;
    let mut files_modified = 0_u64;
    let mut files_unchanged = 0_u64;
    let mut files_unchanged_size = 0_u64;
    let mut files_missing = 0_u64;

    for item in &checked_files_deduped {
        match item {
            FileCheckResult::New(_) => files_new += 1,
            FileCheckResult::Modified(_) => files_modified += 1,
            FileCheckResult::Unmodified(fi) => {
                files_unchanged += 1;
                files_unchanged_size += fi.len;
            }
            FileCheckResult::Missing(_) => files_missing += 1,
            FileCheckResult::NewUnhashed(_) | FileCheckResult::ModifiedUnhashed(_) => {}
        }
    }

    UpdateDeduplication {
        checked_files: checked_files_deduped,
        duplicates_removed,
        files_new,
        files_modified,
        files_unchanged,
        files_unchanged_size,
        files_missing,
    }
}

pub fn run_update(
    state_dir: &Path,
    scan: ScanResult,
    utc_offset: UtcOffset,
    quiet: bool,
) -> Result<UpdateReport> {
    let dedup = deduplicate_checked_files(scan.checked_files);
    scan.stats.duplicates_removed(dedup.duplicates_removed);

    write_state(state_dir, dedup.checked_files.iter(), utc_offset)?;

    let raw = scan.stats.get_results();
    let report = UpdateReport {
        files_checked: raw.files_checked,
        files_read: raw.files_read,
        bytes_read: raw.bytes_read,
        files_new: dedup.files_new,
        files_modified: dedup.files_modified,
        files_unchanged: dedup.files_unchanged,
        files_unchanged_size: dedup.files_unchanged_size,
        files_moved_or_deduped: dedup.duplicates_removed,
        files_missing: dedup.files_missing,
        files_not_found: dedup.duplicates_removed + dedup.files_missing,
        elapsed: scan.elapsed,
    };

    if !quiet {
        scan.stats
            .write_results_for_update(&mut io::stderr(), &report)?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_check::FileCheckResultModified;
    use crate::file_info::FileInfo;
    use crate::scanner::{ScanMode, ScanOptions, scan};
    use crate::state::read_state;
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use tempfile::TempDir;

    fn make_fi(path: &str, digest_seed: u8) -> FileInfo {
        FileInfo {
            rel_path: PathBuf::from(path),
            sha256_digest: [digest_seed; 32],
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            len: 10,
            last_seen: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            fully_read: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        }
    }

    #[test]
    fn deduplicate_removes_moved_missing_and_reclassifies_modified_with_duplicate() {
        let checked = vec![
            FileCheckResult::New(make_fi("moved.txt", 1)),
            FileCheckResult::Missing(make_fi("old_path.txt", 1)),
            FileCheckResult::Missing(make_fi("truly_gone.txt", 9)),
            FileCheckResult::Unmodified(make_fi("dup_elsewhere.txt", 2)),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: make_fi("reused.txt", 2),
                current: make_fi("reused.txt", 3),
            }),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: make_fi("really_mod.txt", 4),
                current: make_fi("really_mod.txt", 5),
            }),
        ];

        let dedup = deduplicate_checked_files(checked);
        assert_eq!(dedup.duplicates_removed, 2);
        // Modified files are no longer double-counted under files_missing.
        assert_eq!(dedup.files_missing, 1);
        assert_eq!(dedup.files_modified, 1);
        assert_eq!(dedup.files_new, 2);
        assert_eq!(dedup.files_unchanged, 1);
        assert_eq!(dedup.checked_files.len(), 5);
        assert!(matches!(
            dedup
                .checked_files
                .iter()
                .find(|r| r.rel_path() == Path::new("reused.txt")),
            Some(FileCheckResult::New(_))
        ));
    }

    #[test]
    fn run_update_reports_consistent_not_found_and_modified_counts() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let archive_dir = tmp.path().join("archive");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(archive_dir.join("mod.txt"), b"original-1").unwrap();
        fs::write(archive_dir.join("move_src.txt"), b"movable").unwrap();
        fs::write(archive_dir.join("gone.txt"), b"deleted").unwrap();

        let scan1 = scan(
            ScanOptions {
                base_path: &archive_dir,
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: false,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            HashMap::new(),
            &|_| {},
        )
        .unwrap();
        run_update(&state_dir, scan1, UtcOffset::UTC, true).unwrap();

        let loaded1 = read_state(&state_dir).unwrap().unwrap();
        fs::write(archive_dir.join("mod.txt"), b"modified-content-longer").unwrap();
        fs::rename(
            archive_dir.join("move_src.txt"),
            archive_dir.join("move_dst.txt"),
        )
        .unwrap();
        fs::remove_file(archive_dir.join("gone.txt")).unwrap();

        let scan2 = scan(
            ScanOptions {
                base_path: &archive_dir,
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: false,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            loaded1.files,
            &|_| {},
        )
        .unwrap();
        let report = run_update(&state_dir, scan2, UtcOffset::UTC, true).unwrap();

        assert_eq!(report.files_modified, 1);
        assert_eq!(report.files_new, 1);
        assert_eq!(report.files_moved_or_deduped, 1);
        assert_eq!(report.files_missing, 1);
        assert_eq!(
            report.files_not_found,
            report.files_moved_or_deduped + report.files_missing
        );
    }

    #[test]
    fn run_update_initial_incremental_and_read_all_files_lifecycle() {
        let tmp = TempDir::new().unwrap();
        let state_dir = tmp.path().join("state");
        let archive_dir = tmp.path().join("archive");
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(archive_dir.join("one.txt"), b"alpha").unwrap();
        fs::write(archive_dir.join("two.txt"), b"beta").unwrap();

        let scan1 = scan(
            ScanOptions {
                base_path: &archive_dir,
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: false,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            HashMap::new(),
            &|_| {},
        )
        .unwrap();
        run_update(&state_dir, scan1, UtcOffset::UTC, true).unwrap();

        let loaded1 = read_state(&state_dir).unwrap().unwrap();
        assert_eq!(loaded1.files.len(), 2);

        // Second run: unchanged skipped (0 files read)
        let scan2 = scan(
            ScanOptions {
                base_path: &archive_dir,
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: false,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            loaded1.files,
            &|_| {},
        )
        .unwrap();
        assert_eq!(scan2.stats.get_results().files_read, 0);
        let rep2 = run_update(&state_dir, scan2, UtcOffset::UTC, true).unwrap();
        assert_eq!(rep2.files_unchanged, 2);

        // Third run: --read-all-files hashes everything again
        let loaded2 = read_state(&state_dir).unwrap().unwrap();
        let scan3 = scan(
            ScanOptions {
                base_path: &archive_dir,
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: true,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            loaded2.files,
            &|_| {},
        )
        .unwrap();
        assert_eq!(scan3.stats.get_results().files_read, 2);
        let rep3 = run_update(&state_dir, scan3, UtcOffset::UTC, true).unwrap();
        assert_eq!(rep3.files_unchanged, 2);
        assert_eq!(rep3.files_read, 2);
    }
}
