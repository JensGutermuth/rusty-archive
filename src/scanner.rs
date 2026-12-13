use crate::file_check::{FileCheckResult, FileToCheck};
use crate::file_info::FileInfo;
use crate::stats::StatsCollector;
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

pub struct ScanOptions<'a> {
    pub base_path: &'a Path,
    pub num_threads: usize,
    pub read_all_files: bool,
    pub exclude_directory: &'a [Regex],
    pub exclude_file: &'a [Regex],
    pub exclude_path: &'a [Regex],
}

pub struct ScanResult {
    pub checked_files: Vec<FileCheckResult>,
    pub stats: StatsCollector,
    pub elapsed: Duration,
}

pub fn scan(
    options: ScanOptions<'_>,
    mut old_states_by_filename: HashMap<PathBuf, FileInfo>,
    on_file_checked: &(dyn Fn(&FileCheckResult) + Sync),
) -> Result<ScanResult> {
    let start = Instant::now();
    let stats = StatsCollector::new();
    let mut files_checked = 0_u64;

    let (check_files_sender, check_files_recv) = mpsc::channel();
    let mut checked_files = Vec::new();

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(options.num_threads)
        .build()
        .context("Failed to create worker thread pool")?;

    pool.in_place_scope_fifo(|s| -> Result<()> {
        let files = WalkDir::new(options.base_path)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                let file_name = e.file_name().to_string_lossy();
                if e.file_type().is_dir() {
                    options
                        .exclude_directory
                        .iter()
                        .all(|re| !re.is_match(&file_name))
                } else {
                    options
                        .exclude_file
                        .iter()
                        .all(|re| !re.is_match(&file_name))
                }
            })
            .filter(|e| match e {
                Ok(e) => e.file_type().is_file(),
                _ => true,
            });

        for file_result in files {
            let file = file_result.context("Listing files failed")?;
            let path_str = file.path().as_os_str().to_string_lossy();
            if options.exclude_path.iter().any(|re| re.is_match(&path_str)) {
                continue;
            }

            files_checked += 1;

            let rel_path = file
                .path()
                .strip_prefix(options.base_path)
                .with_context(|| {
                    format!(
                        "Failed to strip base path {:?} from {:?}",
                        options.base_path,
                        file.path()
                    )
                })?
                .to_path_buf();

            let handle = |file_to_check: FileToCheck| {
                let sender = check_files_sender.clone();
                let stats = stats.clone();
                s.spawn_fifo(move |_| {
                    let result = file_to_check.check(options.base_path);
                    if let Ok(check_result) = &result {
                        match check_result {
                            FileCheckResult::New(file_info) => {
                                stats.file_read_new(file_info);
                            }
                            FileCheckResult::Unmodified(file_info) => {
                                stats.file_read_unmodified(file_info);
                            }
                            FileCheckResult::Modified(file_infos) => {
                                stats.file_read_modified(&file_infos.current);
                            }
                            FileCheckResult::Missing(_) => {
                                stats.file_not_found();
                            }
                        }
                        on_file_checked(check_result);
                    }
                    let _ = sender.send(result);
                });
            };

            match old_states_by_filename.remove(&rel_path) {
                None => {
                    handle(FileToCheck::New {
                        full_path: file.into_path(),
                        rel_path,
                    });
                }
                Some(fi) => match fi.needs_reading(&file) {
                    Ok(needs_reading) if needs_reading || options.read_all_files => {
                        handle(FileToCheck::NeedsChecking(fi));
                    }
                    Ok(_) => {
                        stats.file_unchanged(&fi);

                        let mut new_fi = fi;
                        new_fi.last_seen = SystemTime::now();
                        checked_files.push(FileCheckResult::Unmodified(new_fi));
                    }
                    Err(err) => {
                        let _ = check_files_sender.send(Err(err).context(format!(
                            "Failed to check if file needs to be read: {:?}",
                            file.path()
                        )));
                    }
                },
            }
        }
        Ok(())
    })?;
    drop(check_files_sender);

    stats.files_checked(files_checked + old_states_by_filename.len() as u64);
    stats.files_not_found(old_states_by_filename.len() as u64);

    checked_files.extend(
        old_states_by_filename
            .into_values()
            .map(FileCheckResult::Missing),
    );
    checked_files.extend(
        check_files_recv
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?,
    );

    checked_files.sort_unstable_by(|a, b| a.rel_path().cmp(b.rel_path()));

    Ok(ScanResult {
        checked_files,
        stats,
        elapsed: start.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn scan_detects_new_unchanged_modified_missing_and_sorts_paths() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("b_keep.txt"), b"keep").unwrap();
        fs::write(dir.path().join("a_new.txt"), b"new").unwrap();
        fs::write(dir.path().join("c_mod.txt"), b"after-change").unwrap();

        let initial = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 2,
                read_all_files: false,
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            HashMap::new(),
            &|_| {},
        )
        .unwrap();
        assert_eq!(initial.checked_files.len(), 3);
        let paths: Vec<_> = initial
            .checked_files
            .iter()
            .map(|r| r.rel_path().to_path_buf())
            .collect();
        assert_eq!(
            paths,
            vec![
                PathBuf::from("a_new.txt"),
                PathBuf::from("b_keep.txt"),
                PathBuf::from("c_mod.txt"),
            ]
        );

        let mut old_states = HashMap::new();
        for res in initial.checked_files {
            if let FileCheckResult::New(mut fi) = res {
                if fi.rel_path == Path::new("c_mod.txt") {
                    fi.sha256_digest = [0xaa; 32];
                    fi.len = 3; // force metadata mismatch
                }
                old_states.insert(fi.rel_path.clone(), fi);
            }
        }
        old_states.insert(
            PathBuf::from("d_missing.txt"),
            FileInfo {
                rel_path: PathBuf::from("d_missing.txt"),
                sha256_digest: [0xbb; 32],
                mtime: SystemTime::UNIX_EPOCH,
                len: 5,
                last_seen: SystemTime::UNIX_EPOCH,
                fully_read: SystemTime::UNIX_EPOCH,
            },
        );
        fs::remove_file(dir.path().join("a_new.txt")).unwrap();
        old_states.remove(Path::new("a_new.txt"));
        fs::write(dir.path().join("a_new.txt"), b"fresh").unwrap();

        let second = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 1,
                read_all_files: false,
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            old_states,
            &|_| {},
        )
        .unwrap();

        assert!(matches!(second.checked_files[0], FileCheckResult::New(_)));
        assert!(matches!(
            second.checked_files[1],
            FileCheckResult::Unmodified(_)
        ));
        assert!(matches!(
            second.checked_files[2],
            FileCheckResult::Modified(_)
        ));
        assert!(matches!(
            second.checked_files[3],
            FileCheckResult::Missing(_)
        ));

        let stats = second.stats.get_results();
        assert_eq!(stats.files_checked, 4);
        assert_eq!(stats.files_unchanged, 1);
        assert_eq!(stats.files_new, 1);
        assert_eq!(stats.files_modified, 1);
        assert_eq!(stats.files_not_found, 1);
        assert_eq!(stats.files_read, 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scan_does_not_panic_on_non_utf8_paths_during_exclude_matching() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = TempDir::new().unwrap();
        let bad_name = OsStr::from_bytes(b"non_utf8_\xff.txt");
        fs::write(dir.path().join(bad_name), b"bytes").unwrap();

        let re = [Regex::new(r"non_utf8_").unwrap()];
        let res = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 1,
                read_all_files: false,
                exclude_directory: &[],
                exclude_file: &re,
                exclude_path: &[],
            },
            HashMap::new(),
            &|_| {},
        )
        .unwrap();
        assert!(res.checked_files.is_empty());
    }
}
