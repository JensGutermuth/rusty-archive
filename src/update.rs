use crate::file_check::FileCheckResult;
use crate::scanner::ScanResult;
use crate::state::write_state;
use anyhow::Result;
use std::collections::HashSet;
use std::path::Path;
use time::UtcOffset;

pub struct UpdateDeduplication {
    pub checked_files: Vec<FileCheckResult>,
    pub duplicates_removed: u64,
    pub newly_missing: u64,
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

    let newly_missing = checked_files_deduped
        .iter()
        .filter(|f| {
            matches!(
                f,
                FileCheckResult::Missing(_) | FileCheckResult::Modified(_)
            )
        })
        .count() as u64;

    UpdateDeduplication {
        checked_files: checked_files_deduped,
        duplicates_removed,
        newly_missing,
    }
}

pub fn run_update(state_dir: &Path, scan: ScanResult, utc_offset: UtcOffset) -> Result<()> {
    let dedup = deduplicate_checked_files(scan.checked_files);
    scan.stats.duplicates_removed(dedup.duplicates_removed);

    write_state(state_dir, dedup.checked_files.iter(), utc_offset)?;
    scan.stats
        .print_results_for_update(scan.elapsed, dedup.newly_missing);
    Ok(())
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
    use std::time::{Duration, SystemTime};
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
        assert_eq!(dedup.newly_missing, 2);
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
        run_update(&state_dir, scan1, UtcOffset::UTC).unwrap();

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
        run_update(&state_dir, scan2, UtcOffset::UTC).unwrap();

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
        run_update(&state_dir, scan3, UtcOffset::UTC).unwrap();
    }
}
