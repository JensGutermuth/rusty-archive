use crate::file_check::{FileCheckResult, FileToCheck, READ_BUF_SIZE, result_from_hashed};
use crate::file_info::FileInfo;
use crate::stats::StatsCollector;
use anyhow::{Context, Result};
use regex::{Regex, RegexSet};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};
use walkdir::{DirEntry, WalkDir};

#[derive(Debug, Clone, Copy)]
pub enum ScanMode {
    Update { read_all_files: bool },
    Verify { only_presence: bool },
}

pub struct ScanOptions<'a> {
    pub base_path: &'a Path,
    pub num_threads: usize,
    pub mode: ScanMode,
    pub exclude_directory: &'a [Regex],
    pub exclude_file: &'a [Regex],
    pub exclude_path: &'a [Regex],
}

pub struct ScanResult {
    pub checked_files: Vec<FileCheckResult>,
    pub stats: StatsCollector,
    pub archive_file_count: u64,
    pub files_in_target: u64,
    pub elapsed: Duration,
}

struct ExcludeFilters {
    directories: Option<RegexSet>,
    files: Option<RegexSet>,
    paths: Option<RegexSet>,
}

impl ExcludeFilters {
    fn compile(
        exclude_directory: &[Regex],
        exclude_file: &[Regex],
        exclude_path: &[Regex],
    ) -> Result<Self> {
        let compile_set = |patterns: &[Regex]| -> Result<Option<RegexSet>> {
            if patterns.is_empty() {
                Ok(None)
            } else {
                Ok(Some(
                    RegexSet::new(patterns.iter().map(Regex::as_str))
                        .context("Failed to compile exclude regex set")?,
                ))
            }
        };
        Ok(Self {
            directories: compile_set(exclude_directory)?,
            files: compile_set(exclude_file)?,
            paths: compile_set(exclude_path)?,
        })
    }

    fn allows_entry(&self, entry: &DirEntry) -> bool {
        // Never exclude the root directory itself (e.g. `--exclude-directory '^\.'` on `.`).
        if entry.depth() == 0 {
            return true;
        }
        if self.is_path_excluded(entry.path()) {
            return false;
        }
        let file_name = entry.file_name().to_string_lossy();
        if entry.file_type().is_dir() {
            self.directories
                .as_ref()
                .is_none_or(|set| !set.is_match(&file_name))
        } else {
            self.files
                .as_ref()
                .is_none_or(|set| !set.is_match(&file_name))
        }
    }

    fn is_path_excluded(&self, path: &Path) -> bool {
        self.paths
            .as_ref()
            .is_some_and(|set| set.is_match(&path.as_os_str().to_string_lossy()))
    }
}

enum FileAction {
    Hash(FileToCheck),
    Immediate(FileCheckResult, bool),
}

enum FileChunk {
    Data(Vec<u8>, usize),
    Eof { mtime: SystemTime },
}

fn record_error(
    cancelled: &AtomicBool,
    first_error: &Mutex<Option<anyhow::Error>>,
    err: anyhow::Error,
) {
    cancelled.store(true, Ordering::Relaxed);
    let mut guard = first_error.lock().unwrap();
    if guard.is_none() {
        *guard = Some(err);
    }
}

fn record_checked_result(
    res: &FileCheckResult,
    stats: &StatsCollector,
    on_file_checked: &(dyn Fn(&FileCheckResult) + Sync),
) {
    match res {
        FileCheckResult::New(file_info) => stats.file_read_new(file_info),
        FileCheckResult::Unmodified(file_info) => stats.file_read_unmodified(file_info),
        FileCheckResult::Modified(file_infos) => stats.file_read_modified(&file_infos.current),
        FileCheckResult::Missing(_) => stats.file_not_found(),
        FileCheckResult::NewUnhashed(_) | FileCheckResult::ModifiedUnhashed(_) => {}
    }
    on_file_checked(res);
}

fn classify_entry(
    file: DirEntry,
    rel_path: PathBuf,
    mode: ScanMode,
    old_states: &mut HashMap<PathBuf, FileInfo>,
    archive_file_sizes: Option<&HashSet<u64>>,
    stats: &StatsCollector,
) -> Result<FileAction> {
    match mode {
        ScanMode::Update { read_all_files } => match old_states.remove(&rel_path) {
            None => Ok(FileAction::Hash(FileToCheck::New {
                full_path: file.into_path(),
                rel_path,
            })),
            Some(fi) => {
                // Check read_all_files before calling needs_reading() to avoid redundant stat().
                if read_all_files
                    || fi.needs_reading(&file).with_context(|| {
                        format!(
                            "Failed to check if file needs to be read: {:?}",
                            file.path()
                        )
                    })?
                {
                    Ok(FileAction::Hash(FileToCheck::NeedsChecking(fi)))
                } else {
                    stats.file_unchanged(&fi);
                    let mut new_fi = fi;
                    new_fi.last_seen = SystemTime::now();
                    Ok(FileAction::Immediate(
                        FileCheckResult::Unmodified(new_fi),
                        false,
                    ))
                }
            }
        },
        ScanMode::Verify {
            only_presence: false,
        } => match old_states.remove(&rel_path) {
            None => Ok(FileAction::Immediate(
                FileCheckResult::NewUnhashed(rel_path),
                false,
            )),
            Some(fi) => {
                let len = file
                    .metadata()
                    .with_context(|| format!("Unable to get metadata for '{:?}'", file.path()))?
                    .len();
                if len != fi.len {
                    Ok(FileAction::Immediate(
                        FileCheckResult::ModifiedUnhashed(fi),
                        true,
                    ))
                } else {
                    Ok(FileAction::Hash(FileToCheck::NeedsChecking(fi)))
                }
            }
        },
        ScanMode::Verify {
            only_presence: true,
        } => {
            let prev = old_states.remove(&rel_path);
            let len = file
                .metadata()
                .with_context(|| format!("Unable to get metadata for '{:?}'", file.path()))?
                .len();
            let size_in_archive = archive_file_sizes.is_some_and(|sizes| sizes.contains(&len));
            if !size_in_archive {
                let res = match prev {
                    Some(fi) => FileCheckResult::ModifiedUnhashed(fi),
                    None => FileCheckResult::NewUnhashed(rel_path),
                };
                return Ok(FileAction::Immediate(res, false));
            }
            let to_check = match prev {
                Some(fi) => FileToCheck::NeedsChecking(fi),
                None => FileToCheck::New {
                    full_path: file.into_path(),
                    rel_path,
                },
            };
            Ok(FileAction::Hash(to_check))
        }
    }
}

fn read_chunk_or_eof(file: &mut File, buf: &mut [u8]) -> io::Result<(usize, bool)> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => return Ok((filled, true)),
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok((filled, false))
}

#[allow(clippy::too_many_arguments)]
fn scan_pipelined_single_io(
    options: &ScanOptions<'_>,
    filters: &ExcludeFilters,
    old_states: &mut HashMap<PathBuf, FileInfo>,
    archive_file_sizes: Option<&HashSet<u64>>,
    stats: &StatsCollector,
    on_file_checked: &(dyn Fn(&FileCheckResult) + Sync),
    checked_files: &mut Vec<FileCheckResult>,
    files_checked: &mut u64,
    cancelled: &Arc<AtomicBool>,
    first_error: &Arc<Mutex<Option<anyhow::Error>>>,
) -> Result<()> {
    let hash_threads = std::thread::available_parallelism()
        .map_or(2, usize::from)
        .clamp(1, 8);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(hash_threads)
        .build()
        .context("Failed to create CPU hashing thread pool")?;

    let pool_size = (hash_threads * 4).max(8);
    let (free_buf_tx, free_buf_rx) = mpsc::sync_channel::<Vec<u8>>(pool_size);
    for _ in 0..pool_size {
        free_buf_tx
            .send(vec![0_u8; READ_BUF_SIZE])
            .expect("pre-allocated buffer fits bounded pool");
    }

    let (result_tx, result_rx) = mpsc::channel::<FileCheckResult>();

    pool.in_place_scope(|s| {
        let files = WalkDir::new(options.base_path)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| filters.allows_entry(e))
            .filter(|e| match e {
                Ok(e) => e.file_type().is_file(),
                _ => true,
            });

        for file_result in files {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            let file = match file_result.context("Listing files failed") {
                Ok(f) => f,
                Err(err) => {
                    record_error(cancelled, first_error, err);
                    break;
                }
            };

            *files_checked += 1;

            let rel_path = match file
                .path()
                .strip_prefix(options.base_path)
                .with_context(|| {
                    format!(
                        "Failed to strip base path {:?} from {:?}",
                        options.base_path,
                        file.path()
                    )
                }) {
                Ok(rel) => rel.to_path_buf(),
                Err(err) => {
                    record_error(cancelled, first_error, err);
                    break;
                }
            };

            let to_check = match classify_entry(
                file,
                rel_path,
                options.mode,
                old_states,
                archive_file_sizes,
                stats,
            ) {
                Ok(FileAction::Immediate(res, notify)) => {
                    if notify {
                        on_file_checked(&res);
                    }
                    checked_files.push(res);
                    continue;
                }
                Ok(FileAction::Hash(tc)) => tc,
                Err(err) => {
                    record_error(cancelled, first_error, err);
                    break;
                }
            };

            let (full_path, rel_path_owned, err_label) = match &to_check {
                FileToCheck::New {
                    full_path,
                    rel_path,
                } => (full_path.clone(), rel_path.clone(), "new"),
                FileToCheck::NeedsChecking(fi) => (
                    options.base_path.join(&fi.rel_path),
                    fi.rel_path.clone(),
                    "potentially modified",
                ),
            };

            let mut f = match File::open(&full_path)
                .with_context(|| format!("Failed to read {err_label} file {:?}", full_path))
            {
                Ok(f) => f,
                Err(err) => {
                    record_error(cancelled, first_error, err);
                    break;
                }
            };

            let Ok(mut first_buf) = free_buf_rx.recv() else {
                break;
            };
            let (first_len, first_eof) = match read_chunk_or_eof(&mut f, &mut first_buf)
                .with_context(|| format!("Failed to read {err_label} file {:?}", full_path))
            {
                Ok(res) => res,
                Err(err) => {
                    let _ = free_buf_tx.send(first_buf);
                    record_error(cancelled, first_error, err);
                    break;
                }
            };

            if first_eof {
                let mtime = match f
                    .metadata()
                    .and_then(|m| m.modified())
                    .with_context(|| format!("Failed to read {err_label} file {:?}", full_path))
                {
                    Ok(m) => m,
                    Err(err) => {
                        let _ = free_buf_tx.send(first_buf);
                        record_error(cancelled, first_error, err);
                        break;
                    }
                };
                let free_tx = free_buf_tx.clone();
                let res_tx = result_tx.clone();
                let stats = stats.clone();
                let cancelled = Arc::clone(cancelled);
                s.spawn(move |_| {
                    if !cancelled.load(Ordering::Relaxed) {
                        let mut hasher = Sha256::new();
                        hasher.update(&first_buf[..first_len]);
                        let now = SystemTime::now();
                        let fi = FileInfo {
                            rel_path: rel_path_owned,
                            sha256_digest: hasher.finalize().into(),
                            mtime,
                            len: first_len as u64,
                            last_seen: now,
                            fully_read: now,
                        };
                        let res = result_from_hashed(to_check, fi);
                        record_checked_result(&res, &stats, on_file_checked);
                        let _ = res_tx.send(res);
                    }
                    let _ = free_tx.send(first_buf);
                });
                continue;
            }

            let (chunk_tx, chunk_rx) = mpsc::channel::<FileChunk>();
            let _ = chunk_tx.send(FileChunk::Data(first_buf, first_len));

            let free_tx = free_buf_tx.clone();
            let res_tx = result_tx.clone();
            let stats = stats.clone();
            let cancelled_worker = Arc::clone(cancelled);
            s.spawn(move |_| {
                let mut hasher = Sha256::new();
                let mut total_bytes_read = 0_u64;
                while let Ok(chunk) = chunk_rx.recv() {
                    match chunk {
                        FileChunk::Data(buf, len) => {
                            if !cancelled_worker.load(Ordering::Relaxed) {
                                hasher.update(&buf[..len]);
                                total_bytes_read += len as u64;
                            }
                            let _ = free_tx.send(buf);
                        }
                        FileChunk::Eof { mtime } => {
                            if !cancelled_worker.load(Ordering::Relaxed) {
                                let now = SystemTime::now();
                                let fi = FileInfo {
                                    rel_path: rel_path_owned,
                                    sha256_digest: hasher.finalize().into(),
                                    mtime,
                                    len: total_bytes_read,
                                    last_seen: now,
                                    fully_read: now,
                                };
                                let res = result_from_hashed(to_check, fi);
                                record_checked_result(&res, &stats, on_file_checked);
                                let _ = res_tx.send(res);
                            }
                            return;
                        }
                    }
                }
            });

            loop {
                if cancelled.load(Ordering::Relaxed) {
                    drop(chunk_tx);
                    break;
                }
                let Ok(mut buf) = free_buf_rx.recv() else {
                    drop(chunk_tx);
                    break;
                };
                match read_chunk_or_eof(&mut f, &mut buf)
                    .with_context(|| format!("Failed to read {err_label} file {:?}", full_path))
                {
                    Ok((len, false)) => {
                        if chunk_tx.send(FileChunk::Data(buf, len)).is_err() {
                            break;
                        }
                    }
                    Ok((len, true)) => {
                        if len > 0 {
                            let _ = chunk_tx.send(FileChunk::Data(buf, len));
                        } else {
                            let _ = free_buf_tx.send(buf);
                        }
                        match f.metadata().and_then(|m| m.modified()).with_context(|| {
                            format!("Failed to read {err_label} file {:?}", full_path)
                        }) {
                            Ok(mtime) => {
                                let _ = chunk_tx.send(FileChunk::Eof { mtime });
                            }
                            Err(err) => {
                                record_error(cancelled, first_error, err);
                            }
                        }
                        break;
                    }
                    Err(err) => {
                        let _ = free_buf_tx.send(buf);
                        drop(chunk_tx);
                        record_error(cancelled, first_error, err);
                        break;
                    }
                }
            }
        }
    });

    drop(free_buf_rx);
    drop(free_buf_tx);
    drop(result_tx);

    if let Some(err) = first_error.lock().unwrap().take() {
        return Err(err);
    }
    checked_files.extend(result_rx);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_parallel(
    options: &ScanOptions<'_>,
    filters: &ExcludeFilters,
    old_states: &mut HashMap<PathBuf, FileInfo>,
    archive_file_sizes: Option<&HashSet<u64>>,
    stats: &StatsCollector,
    on_file_checked: &(dyn Fn(&FileCheckResult) + Sync),
    checked_files: &mut Vec<FileCheckResult>,
    files_checked: &mut u64,
    cancelled: &Arc<AtomicBool>,
    first_error: &Arc<Mutex<Option<anyhow::Error>>>,
) -> Result<()> {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(options.num_threads)
        .build()
        .context("Failed to create worker thread pool")?;

    let (check_files_sender, check_files_recv) = mpsc::channel();

    pool.in_place_scope_fifo(|s| {
        let files = WalkDir::new(options.base_path)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| filters.allows_entry(e))
            .filter(|e| match e {
                Ok(e) => e.file_type().is_file(),
                _ => true,
            });

        for file_result in files {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            let file = match file_result.context("Listing files failed") {
                Ok(f) => f,
                Err(err) => {
                    record_error(cancelled, first_error, err);
                    break;
                }
            };

            *files_checked += 1;

            let rel_path = match file
                .path()
                .strip_prefix(options.base_path)
                .with_context(|| {
                    format!(
                        "Failed to strip base path {:?} from {:?}",
                        options.base_path,
                        file.path()
                    )
                }) {
                Ok(rel) => rel.to_path_buf(),
                Err(err) => {
                    record_error(cancelled, first_error, err);
                    break;
                }
            };

            match classify_entry(
                file,
                rel_path,
                options.mode,
                old_states,
                archive_file_sizes,
                stats,
            ) {
                Ok(FileAction::Immediate(res, notify)) => {
                    if notify {
                        on_file_checked(&res);
                    }
                    checked_files.push(res);
                }
                Ok(FileAction::Hash(file_to_check)) => {
                    let sender = check_files_sender.clone();
                    let stats = stats.clone();
                    let cancelled = Arc::clone(cancelled);
                    let first_error = Arc::clone(first_error);
                    s.spawn_fifo(move |_| {
                        if cancelled.load(Ordering::Relaxed) {
                            return;
                        }
                        match file_to_check.check_with_cancel(options.base_path, &cancelled) {
                            Ok(Some(check_result)) => {
                                record_checked_result(&check_result, &stats, on_file_checked);
                                let _ = sender.send(check_result);
                            }
                            Ok(None) => {}
                            Err(err) => {
                                record_error(&cancelled, &first_error, err);
                            }
                        }
                    });
                }
                Err(err) => {
                    record_error(cancelled, first_error, err);
                    break;
                }
            }
        }
    });
    drop(check_files_sender);

    if let Some(err) = first_error.lock().unwrap().take() {
        return Err(err);
    }
    checked_files.extend(check_files_recv);
    Ok(())
}

pub fn scan(
    options: ScanOptions<'_>,
    mut old_states_by_filename: HashMap<PathBuf, FileInfo>,
    on_file_checked: &(dyn Fn(&FileCheckResult) + Sync),
) -> Result<ScanResult> {
    let start = Instant::now();
    let stats = StatsCollector::new();
    let filters = ExcludeFilters::compile(
        options.exclude_directory,
        options.exclude_file,
        options.exclude_path,
    )?;

    let archive_file_count = old_states_by_filename.len() as u64;
    let archive_file_sizes = match options.mode {
        ScanMode::Verify {
            only_presence: true,
        } => Some(
            old_states_by_filename
                .values()
                .map(|fi| fi.len)
                .collect::<HashSet<u64>>(),
        ),
        _ => None,
    };

    let mut files_checked = 0_u64;
    let mut checked_files = Vec::new();
    let cancelled = Arc::new(AtomicBool::new(false));
    let first_error = Arc::new(Mutex::new(None));

    if options.num_threads <= 1 {
        scan_pipelined_single_io(
            &options,
            &filters,
            &mut old_states_by_filename,
            archive_file_sizes.as_ref(),
            &stats,
            on_file_checked,
            &mut checked_files,
            &mut files_checked,
            &cancelled,
            &first_error,
        )?;
    } else {
        scan_parallel(
            &options,
            &filters,
            &mut old_states_by_filename,
            archive_file_sizes.as_ref(),
            &stats,
            on_file_checked,
            &mut checked_files,
            &mut files_checked,
            &cancelled,
            &first_error,
        )?;
    }

    stats.files_checked(files_checked + old_states_by_filename.len() as u64);
    stats.files_not_found(old_states_by_filename.len() as u64);

    checked_files.extend(
        old_states_by_filename
            .into_values()
            .map(FileCheckResult::Missing),
    );

    checked_files.sort_unstable_by(|a, b| a.rel_path().cmp(b.rel_path()));

    Ok(ScanResult {
        checked_files,
        stats,
        archive_file_count,
        files_in_target: files_checked,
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
                mode: ScanMode::Update {
                    read_all_files: false,
                },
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

    #[test]
    fn verify_strict_skips_hashing_new_and_size_mismatched_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("same_size_mod.txt"), b"abcd").unwrap();
        fs::write(dir.path().join("diff_size_mod.txt"), b"longer-data").unwrap();
        fs::write(dir.path().join("unarchived.txt"), b"brand-new").unwrap();

        let mut old_states = HashMap::new();
        old_states.insert(
            PathBuf::from("same_size_mod.txt"),
            FileInfo {
                rel_path: PathBuf::from("same_size_mod.txt"),
                sha256_digest: [0x11; 32],
                mtime: SystemTime::UNIX_EPOCH,
                len: 4,
                last_seen: SystemTime::UNIX_EPOCH,
                fully_read: SystemTime::UNIX_EPOCH,
            },
        );
        old_states.insert(
            PathBuf::from("diff_size_mod.txt"),
            FileInfo {
                rel_path: PathBuf::from("diff_size_mod.txt"),
                sha256_digest: [0x22; 32],
                mtime: SystemTime::UNIX_EPOCH,
                len: 5,
                last_seen: SystemTime::UNIX_EPOCH,
                fully_read: SystemTime::UNIX_EPOCH,
            },
        );

        let res = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 1,
                mode: ScanMode::Verify {
                    only_presence: false,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            old_states,
            &|_| {},
        )
        .unwrap();

        assert_eq!(res.stats.get_results().files_read, 1);
        assert_eq!(res.stats.get_results().bytes_read, 4);
        assert!(matches!(
            res.checked_files[0],
            FileCheckResult::ModifiedUnhashed(_)
        ));
        assert!(matches!(res.checked_files[1], FileCheckResult::Modified(_)));
        assert!(matches!(
            res.checked_files[2],
            FileCheckResult::NewUnhashed(_)
        ));
    }

    #[test]
    fn verify_only_presence_skips_hashing_when_size_not_in_archive() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("unique_size.txt"), b"1234567").unwrap();
        fs::write(dir.path().join("moved_match.txt"), b"12345").unwrap();

        let mut old_states = HashMap::new();
        old_states.insert(
            PathBuf::from("archived.txt"),
            FileInfo {
                rel_path: PathBuf::from("archived.txt"),
                sha256_digest: Sha256::digest(b"12345").into(),
                mtime: SystemTime::UNIX_EPOCH,
                len: 5,
                last_seen: SystemTime::UNIX_EPOCH,
                fully_read: SystemTime::UNIX_EPOCH,
            },
        );

        let res = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 1,
                mode: ScanMode::Verify {
                    only_presence: true,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            old_states,
            &|_| {},
        )
        .unwrap();

        assert_eq!(res.stats.get_results().files_read, 1);
        assert_eq!(res.stats.get_results().bytes_read, 5);
        assert!(res.checked_files.iter().any(|r| {
            matches!(r, FileCheckResult::NewUnhashed(p) if p == Path::new("unique_size.txt"))
        }));
        assert!(res.checked_files.iter().any(|r| {
            matches!(r, FileCheckResult::New(fi) if fi.rel_path == Path::new("moved_match.txt"))
        }));
    }

    #[test]
    fn pipelined_single_thread_and_parallel_produce_identical_digests() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("empty.bin"), b"").unwrap();
        fs::write(dir.path().join("small.bin"), b"tiny payload").unwrap();
        let big_payload = vec![0x5A_u8; READ_BUF_SIZE * 2 + 137];
        fs::write(dir.path().join("big.bin"), &big_payload).unwrap();

        let single = scan(
            ScanOptions {
                base_path: dir.path(),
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

        let multi = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 4,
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

        assert_eq!(single.checked_files.len(), 3);
        assert_eq!(multi.checked_files.len(), 3);
        for (a, b) in single.checked_files.iter().zip(multi.checked_files.iter()) {
            match (a, b) {
                (FileCheckResult::New(fa), FileCheckResult::New(fb)) => {
                    assert_eq!(fa.rel_path, fb.rel_path);
                    assert_eq!(fa.sha256_digest, fb.sha256_digest);
                    assert_eq!(fa.len, fb.len);
                    assert_eq!(fa.mtime, fb.mtime);
                }
                _ => panic!("expected New results"),
            }
        }
        assert_eq!(
            single.stats.get_results().bytes_read,
            (12 + big_payload.len()) as u64
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_stops_early_when_read_error_occurs() {
        use std::os::unix::fs::PermissionsExt;

        // Running as root bypasses chmod 000 permissions.
        if std::env::var_os("USER").is_some_and(|u| u == "root") {
            return;
        }

        let dir = TempDir::new().unwrap();
        let bad_file = dir.path().join("00_unreadable.bin");
        fs::write(&bad_file, b"secret").unwrap();
        fs::set_permissions(&bad_file, fs::Permissions::from_mode(0o000)).unwrap();
        fs::write(dir.path().join("01_second.bin"), b"second").unwrap();

        let checked_count = std::sync::atomic::AtomicUsize::new(0);
        let err = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: false,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &[],
            },
            HashMap::new(),
            &|_| {
                checked_count.fetch_add(1, Ordering::Relaxed);
            },
        );
        let _ = fs::set_permissions(&bad_file, fs::Permissions::from_mode(0o644));

        assert!(err.is_err());
        assert_eq!(checked_count.load(Ordering::Relaxed), 0);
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
                mode: ScanMode::Update {
                    read_all_files: false,
                },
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

    #[test]
    fn exclude_directory_never_excludes_root_entry() {
        let dir = TempDir::new().unwrap();
        let dot_root = dir.path().join(".archive_root");
        let hidden_sub = dot_root.join(".hidden");
        fs::create_dir_all(&hidden_sub).unwrap();
        fs::write(dot_root.join("visible.txt"), b"keep").unwrap();
        fs::write(hidden_sub.join("secret.txt"), b"skip").unwrap();

        let re = [Regex::new(r"^\.").unwrap()];
        let res = scan(
            ScanOptions {
                base_path: &dot_root,
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: false,
                },
                exclude_directory: &re,
                exclude_file: &[],
                exclude_path: &[],
            },
            HashMap::new(),
            &|_| {},
        )
        .unwrap();
        let rel_paths: Vec<_> = res.checked_files.iter().map(|r| r.rel_path()).collect();
        assert_eq!(rel_paths, vec![Path::new("visible.txt")]);
    }

    #[cfg(unix)]
    #[test]
    fn exclude_path_prunes_directory_without_walking_children() {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("USER").is_some_and(|u| u == "root") {
            return;
        }

        let dir = TempDir::new().unwrap();
        let skipped_dir = dir.path().join("skip_me");
        fs::create_dir_all(&skipped_dir).unwrap();
        fs::write(skipped_dir.join("inner.txt"), b"unreachable").unwrap();
        fs::write(dir.path().join("keep.txt"), b"ok").unwrap();
        fs::set_permissions(&skipped_dir, fs::Permissions::from_mode(0o000)).unwrap();

        let re = [Regex::new(r"skip_me$").unwrap()];
        let res = scan(
            ScanOptions {
                base_path: dir.path(),
                num_threads: 1,
                mode: ScanMode::Update {
                    read_all_files: false,
                },
                exclude_directory: &[],
                exclude_file: &[],
                exclude_path: &re,
            },
            HashMap::new(),
            &|_| {},
        );
        let _ = fs::set_permissions(&skipped_dir, fs::Permissions::from_mode(0o755));

        let scan_res = res.unwrap();
        let rel_paths: Vec<_> = scan_res
            .checked_files
            .iter()
            .map(|r| r.rel_path())
            .collect();
        assert_eq!(rel_paths, vec![Path::new("keep.txt")]);
    }
}
