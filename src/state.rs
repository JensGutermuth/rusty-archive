use crate::file_check::FileCheckResult;
use crate::file_info::FileInfo;

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use time::{OffsetDateTime, UtcOffset};
use walkdir::WalkDir;

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
static TIMESTAMP_FORMAT: LazyLock<time::format_description::OwnedFormatItem> =
    LazyLock::new(|| {
        time::format_description::parse_owned::<2>("[year][month][day] [hour][minute][second]")
            .expect("valid static timestamp format")
    });

#[derive(Debug, Clone)]
pub struct LoadedState {
    pub path: PathBuf,
    pub files: HashMap<PathBuf, FileInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateFileFormat {
    Plain,
    Zstd,
}

impl StateFileFormat {
    const OUTPUT_EXTENSION: &'static str = "state.zst";
    const ALL_STATE_EXTENSIONS: &'static [&'static str] = &["state", "state.zst", "state.zstd"];

    fn parse_file_name(file_name: &OsStr) -> Option<(String, u8, Self)> {
        let name = file_name.to_string_lossy();
        [
            (".state.zst", 2, Self::Zstd),
            (".state.zstd", 1, Self::Zstd),
            (".state", 0, Self::Plain),
        ]
        .into_iter()
        .find_map(|(suffix, priority, format)| {
            name.strip_suffix(suffix)
                .map(|stem| (stem.to_owned(), priority, format))
        })
    }
}

struct StateCandidate {
    stem: String,
    priority: u8,
    path: PathBuf,
    format: StateFileFormat,
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

struct LazyReportWriter {
    tmp_path: PathBuf,
    final_path: PathBuf,
    writer: Option<BufWriter<File>>,
    guard: TempFileGuard,
}

impl LazyReportWriter {
    fn new(tmp_path: PathBuf, final_path: PathBuf) -> Self {
        Self {
            guard: TempFileGuard::new(tmp_path.clone()),
            tmp_path,
            final_path,
            writer: None,
        }
    }

    fn write_entry(&mut self, fi: &FileInfo) -> Result<()> {
        if self.writer.is_none() {
            let file = File::options()
                .write(true)
                .create_new(true)
                .open(&self.tmp_path)
                .with_context(|| {
                    format!("Failed to create temporary report file {:?}", self.tmp_path)
                })?;
            self.writer = Some(BufWriter::with_capacity(1024 * 1024, file));
        }
        if let Some(writer) = &mut self.writer {
            fi.write(writer)
                .with_context(|| format!("Failed to write report entry to {:?}", self.tmp_path))?;
        }
        Ok(())
    }

    fn finish_and_publish(mut self) -> Result<()> {
        let Some(writer) = self.writer.take() else {
            self.guard.disarm();
            return Ok(());
        };
        let file = writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)
            .with_context(|| {
                format!("Failed to flush temporary report file {:?}", self.tmp_path)
            })?;
        file.sync_all()
            .with_context(|| format!("Failed to sync temporary report file {:?}", self.tmp_path))?;
        drop(file);
        publish_no_overwrite(&self.tmp_path, &self.final_path)?;
        self.guard.disarm();
        Ok(())
    }
}

/// Captures the local UTC offset, falling back to UTC if unavailable.
///
/// Must be called before spawning worker threads on platforms where looking up
/// the system timezone is not thread-safe.
pub fn local_utc_offset() -> UtcOffset {
    UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC)
}

pub fn read_state(state_dir: &Path) -> Result<Option<LoadedState>> {
    let entries = WalkDir::new(state_dir)
        .max_depth(1)
        .sort_by_file_name()
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("Unable to list files in state directory {:?}", state_dir))?;

    let state_file = entries
        .into_iter()
        .filter_map(|entry| {
            if entry.depth() == 0 {
                return None;
            }
            let (stem, priority, format) = StateFileFormat::parse_file_name(entry.file_name())?;
            if !entry.path().is_file() {
                return None;
            }
            Some(StateCandidate {
                stem,
                priority,
                path: entry.into_path(),
                format,
            })
        })
        .max_by(|a, b| {
            a.stem
                .cmp(&b.stem)
                .then_with(|| a.priority.cmp(&b.priority))
        });

    if let Some(candidate) = state_file {
        let files = read_state_file(&candidate.path, candidate.format)
            .with_context(|| format!("Failed to read state from {:?}", candidate.path))?;
        Ok(Some(LoadedState {
            path: candidate.path,
            files,
        }))
    } else {
        Ok(None)
    }
}

fn read_state_file(path: &Path, format: StateFileFormat) -> Result<HashMap<PathBuf, FileInfo>> {
    let file = File::open(path)?;
    let estimated_entries = file
        .metadata()
        .ok()
        .map(|m| {
            let bytes_per_entry = match format {
                StateFileFormat::Plain => 180,
                StateFileFormat::Zstd => 70,
            };
            usize::try_from(m.len() / bytes_per_entry)
                .unwrap_or(1_000_000)
                .min(1_000_000)
        })
        .unwrap_or(0);

    match format {
        StateFileFormat::Plain => parse_state_reader(BufReader::new(file), estimated_entries),
        StateFileFormat::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(file)?;
            parse_state_reader(BufReader::new(decoder), estimated_entries)
        }
    }
}

fn parse_state_reader<R: BufRead>(
    mut reader: R,
    capacity: usize,
) -> Result<HashMap<PathBuf, FileInfo>> {
    let mut states = HashMap::with_capacity(capacity);
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            break;
        }
        if line.ends_with('\n') {
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
        }
        let file_info = FileInfo::parse(&line)?;
        states.insert(file_info.rel_path.clone(), file_info);
    }
    Ok(states)
}

fn ensure_no_state_collision(state_dir: &Path, timestamp: &str) -> Result<(), io::Error> {
    for ext in StateFileFormat::ALL_STATE_EXTENSIONS
        .iter()
        .copied()
        .chain(["modified", "modified.zst", "missing", "missing.zst"])
    {
        let path = state_dir.join(format!("{timestamp}.{ext}"));
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("state file {:?} already exists", path),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn next_available_timestamp_stem(state_dir: &Path, base_timestamp: &str) -> Result<String> {
    match ensure_no_state_collision(state_dir, base_timestamp) {
        Ok(()) => return Ok(base_timestamp.to_string()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => {
            return Err(err).with_context(|| {
                format!("Failed to check existing state files in {:?}", state_dir)
            });
        }
    }

    for suffix in 1..=99 {
        let candidate = format!("{base_timestamp}_{suffix:02}");
        match ensure_no_state_collision(state_dir, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to check existing state files in {:?}", state_dir)
                });
            }
        }
    }

    bail!(
        "Too many state files already exist in {:?} for timestamp {}",
        state_dir,
        base_timestamp
    );
}

fn publish_no_overwrite(tmp_path: &Path, final_path: &Path) -> Result<()> {
    match fs::hard_link(tmp_path, final_path) {
        Ok(()) => {
            fs::remove_file(tmp_path)
                .with_context(|| format!("Failed to remove temporary file {:?}", tmp_path))?;
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err)
            .with_context(|| format!("Refusing to overwrite existing state file {:?}", final_path)),
        Err(_) => {
            match fs::symlink_metadata(final_path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("state file {:?} already exists", final_path),
                    ))
                    .with_context(|| format!("Refusing to overwrite {:?}", final_path));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("Failed to inspect destination path {:?}", final_path)
                    });
                }
            }
            fs::rename(tmp_path, final_path).with_context(|| {
                format!(
                    "Failed to move temporary file {:?} to {:?}",
                    tmp_path, final_path
                )
            })
        }
    }
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

pub fn write_state<'a>(
    state_dir: &Path,
    checked_files: impl Iterator<Item = &'a FileCheckResult>,
    utc_offset: UtcOffset,
) -> Result<()> {
    let now = OffsetDateTime::now_utc().to_offset(utc_offset);
    let base_timestamp = now
        .format(&*TIMESTAMP_FORMAT)
        .context("Failed to format state timestamp")?;
    let stem = next_available_timestamp_stem(state_dir, &base_timestamp)?;
    write_state_with_timestamp(state_dir, &stem, checked_files)
}

fn write_state_with_timestamp<'a>(
    state_dir: &Path,
    timestamp: &str,
    checked_files: impl Iterator<Item = &'a FileCheckResult>,
) -> Result<()> {
    ensure_no_state_collision(state_dir, timestamp).with_context(|| {
        format!(
            "State collision in {:?} for timestamp {}",
            state_dir, timestamp
        )
    })?;

    let tmp_id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();

    let state_path = state_dir.join(format!("{timestamp}.{}", StateFileFormat::OUTPUT_EXTENSION));
    let state_tmp_path = state_dir.join(format!(
        "{timestamp}.{}.{pid}.{tmp_id}.tmp",
        StateFileFormat::OUTPUT_EXTENSION
    ));
    let modified_path = state_dir.join(format!("{timestamp}.modified"));
    let modified_tmp_path = state_dir.join(format!("{timestamp}.modified.{pid}.{tmp_id}.tmp"));
    let missing_path = state_dir.join(format!("{timestamp}.missing"));
    let missing_tmp_path = state_dir.join(format!("{timestamp}.missing.{pid}.{tmp_id}.tmp"));

    let mut state_guard = TempFileGuard::new(state_tmp_path.clone());
    let state_file = File::options()
        .write(true)
        .create_new(true)
        .open(&state_tmp_path)
        .with_context(|| format!("Failed to create temporary state file {:?}", state_tmp_path))?;
    let state_encoder =
        zstd::stream::write::Encoder::new(state_file, zstd::DEFAULT_COMPRESSION_LEVEL)
            .with_context(|| {
                format!("Failed to initialize zstd encoder for {:?}", state_tmp_path)
            })?;
    let mut state_f = BufWriter::with_capacity(1024 * 1024, state_encoder);

    let mut modified_writer = LazyReportWriter::new(modified_tmp_path, modified_path);
    let mut missing_writer = LazyReportWriter::new(missing_tmp_path, missing_path);

    for file in checked_files {
        match file {
            FileCheckResult::New(fi) | FileCheckResult::Unmodified(fi) => {
                fi.write(&mut state_f).with_context(|| {
                    format!("Failed to write state entry to {:?}", state_tmp_path)
                })?;
            }
            FileCheckResult::Modified(fi) => {
                modified_writer.write_entry(&fi.previous)?;
                fi.current.write(&mut state_f).with_context(|| {
                    format!("Failed to write state entry to {:?}", state_tmp_path)
                })?;
            }
            FileCheckResult::Missing(fi) => {
                missing_writer.write_entry(fi)?;
            }
            FileCheckResult::NewUnhashed(rel) => {
                bail!(
                    "unexpected unhashed new entry while writing state: {:?}",
                    rel
                );
            }
            FileCheckResult::ModifiedUnhashed(fi) => {
                bail!(
                    "unexpected unhashed modified entry while writing state: {:?}",
                    fi.rel_path
                );
            }
        }
    }

    let state_encoder = state_f
        .into_inner()
        .map_err(io::IntoInnerError::into_error)
        .with_context(|| format!("Failed to flush temporary state file {:?}", state_tmp_path))?;
    let state_file = state_encoder
        .finish()
        .with_context(|| format!("Failed to finish zstd stream for {:?}", state_tmp_path))?;
    state_file
        .sync_all()
        .with_context(|| format!("Failed to sync temporary state file {:?}", state_tmp_path))?;
    drop(state_file);

    modified_writer.finish_and_publish()?;
    missing_writer.finish_and_publish()?;
    publish_no_overwrite(&state_tmp_path, &state_path)?;
    state_guard.disarm();
    sync_dir(state_dir);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_check::FileCheckResultModified;
    use std::fs;
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    const ZSTD_MAGIC: &[u8] = &[0x28, 0xB5, 0x2F, 0xFD];

    fn make_file_info(rel_path: &str, seed: u8, len: u64) -> FileInfo {
        FileInfo {
            rel_path: PathBuf::from(rel_path),
            sha256_digest: [seed; 32],
            mtime: SystemTime::UNIX_EPOCH + Duration::from_nanos(1_700_000_000_123_456_789),
            len,
            last_seen: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_010),
            fully_read: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_017),
        }
    }

    fn encode_state_bytes(entries: &[&FileInfo]) -> Vec<u8> {
        let mut buf = Vec::new();
        for fi in entries {
            fi.write(&mut buf).unwrap();
        }
        buf
    }

    fn write_plain_state(dir: &Path, file_name: &str, entries: &[&FileInfo]) {
        fs::write(dir.join(file_name), encode_state_bytes(entries)).unwrap();
    }

    fn write_zstd_state(dir: &Path, file_name: &str, entries: &[&FileInfo]) {
        let raw = encode_state_bytes(entries);
        let compressed = zstd::stream::encode_all(raw.as_slice(), 0).unwrap();
        fs::write(dir.join(file_name), compressed).unwrap();
    }

    #[test]
    fn read_state_reads_plain_state_file() {
        let tmp = TempDir::new().unwrap();
        let fi_a = make_file_info("a.txt", 1, 10);
        let fi_b = make_file_info("dir/b.bin", 2, 20);
        write_plain_state(tmp.path(), "20260101 120000.state", &[&fi_a, &fi_b]);

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.path, tmp.path().join("20260101 120000.state"));
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.files.get(Path::new("a.txt")), Some(&fi_a));
        assert_eq!(loaded.files.get(Path::new("dir/b.bin")), Some(&fi_b));
    }

    #[test]
    fn read_state_reads_zstd_state_file() {
        let tmp = TempDir::new().unwrap();
        let fi_a = make_file_info("a.txt", 3, 30);
        let fi_b = make_file_info("dir/b.bin", 4, 40);
        write_zstd_state(tmp.path(), "20260101 120000.state.zst", &[&fi_a, &fi_b]);

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.path, tmp.path().join("20260101 120000.state.zst"));
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.files.get(Path::new("a.txt")), Some(&fi_a));
        assert_eq!(loaded.files.get(Path::new("dir/b.bin")), Some(&fi_b));
    }

    #[test]
    fn read_state_reads_legacy_state_zstd_file() {
        let tmp = TempDir::new().unwrap();
        let fi_a = make_file_info("a.txt", 3, 30);
        let fi_b = make_file_info("dir/b.bin", 4, 40);
        write_zstd_state(tmp.path(), "20260101 120000.state.zstd", &[&fi_a, &fi_b]);

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.path, tmp.path().join("20260101 120000.state.zstd"));
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.files.get(Path::new("a.txt")), Some(&fi_a));
        assert_eq!(loaded.files.get(Path::new("dir/b.bin")), Some(&fi_b));
    }

    #[test]
    fn read_state_prefers_newer_zstd_over_older_plain() {
        let tmp = TempDir::new().unwrap();
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_plain_state(tmp.path(), "20260101 120000.state", &[&fi_old]);
        write_zstd_state(tmp.path(), "20260102 120000.state.zst", &[&fi_new]);

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("new.txt")), Some(&fi_new));
    }

    #[test]
    fn read_state_prefers_newer_plain_over_older_zstd() {
        let tmp = TempDir::new().unwrap();
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_zstd_state(tmp.path(), "20260101 120000.state.zst", &[&fi_old]);
        write_plain_state(tmp.path(), "20260102 120000.state", &[&fi_new]);

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("new.txt")), Some(&fi_new));
    }

    #[test]
    fn read_state_prefers_zstd_when_same_timestamp() {
        let tmp = TempDir::new().unwrap();
        let fi_plain = make_file_info("plain.txt", 1, 10);
        let fi_zstd = make_file_info("zstd.txt", 2, 20);
        write_plain_state(tmp.path(), "20260102 120000.state", &[&fi_plain]);
        write_zstd_state(tmp.path(), "20260102 120000.state.zst", &[&fi_zstd]);

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("zstd.txt")), Some(&fi_zstd));
    }

    #[test]
    fn read_state_prefers_state_zst_over_state_zstd_and_plain_on_same_timestamp() {
        let tmp = TempDir::new().unwrap();
        let fi_plain = make_file_info("plain.txt", 1, 10);
        let fi_zstd = make_file_info("zstd.txt", 2, 20);
        let fi_zst = make_file_info("zst.txt", 3, 30);
        write_plain_state(tmp.path(), "20260102 120000.state", &[&fi_plain]);
        write_zstd_state(tmp.path(), "20260102 120000.state.zstd", &[&fi_zstd]);
        write_zstd_state(tmp.path(), "20260102 120000.state.zst", &[&fi_zst]);

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.path, tmp.path().join("20260102 120000.state.zst"));
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("zst.txt")), Some(&fi_zst));

        // If a newer timestamp exists only as .state.zstd, it wins over an older .state.zst.
        let fi_newer_zstd = make_file_info("newer_zstd.txt", 4, 40);
        write_zstd_state(tmp.path(), "20260103 120000.state.zstd", &[&fi_newer_zstd]);
        let loaded_newer = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(
            loaded_newer.path,
            tmp.path().join("20260103 120000.state.zstd")
        );
        assert_eq!(loaded_newer.files.len(), 1);
        assert_eq!(
            loaded_newer.files.get(Path::new("newer_zstd.txt")),
            Some(&fi_newer_zstd)
        );
    }

    #[test]
    fn read_state_reads_multiframe_zstd() {
        let tmp = TempDir::new().unwrap();
        let fi_a = make_file_info("frame1.txt", 5, 50);
        let fi_b = make_file_info("frame2.txt", 6, 60);

        let mut combined =
            zstd::stream::encode_all(encode_state_bytes(&[&fi_a]).as_slice(), 0).unwrap();
        let frame2 = zstd::stream::encode_all(encode_state_bytes(&[&fi_b]).as_slice(), 0).unwrap();
        combined.extend_from_slice(&frame2);

        fs::write(tmp.path().join("20260101 120000.state.zst"), combined).unwrap();

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 2);
        assert_eq!(loaded.files.get(Path::new("frame1.txt")), Some(&fi_a));
        assert_eq!(loaded.files.get(Path::new("frame2.txt")), Some(&fi_b));
    }

    #[test]
    fn read_state_reads_empty_zstd_frame() {
        let tmp = TempDir::new().unwrap();
        let compressed = zstd::stream::encode_all(b"".as_slice(), 0).unwrap();
        fs::write(tmp.path().join("20260101 120000.state.zst"), compressed).unwrap();

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert!(loaded.files.is_empty());
    }

    #[test]
    fn read_state_ignores_non_state_files_and_directories() {
        let tmp = TempDir::new().unwrap();
        let fi_a = make_file_info("valid.txt", 7, 70);
        write_zstd_state(tmp.path(), "20260101 120000.state.zst", &[&fi_a]);

        fs::write(tmp.path().join("20260103 120000.missing"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.missing.zst"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.modified"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.modified.zst"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.zst"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.zstd"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.state.sorted"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.state.uniq"), b"ignored").unwrap();
        fs::write(tmp.path().join("20260103 120000.state.zst.tmp"), b"ignored").unwrap();
        fs::write(
            tmp.path().join("20260103 120000.state.zstd.tmp"),
            b"ignored",
        )
        .unwrap();
        fs::create_dir_all(tmp.path().join("20260104 120000.state")).unwrap();
        fs::create_dir_all(tmp.path().join("20260104 120000.state.zst")).unwrap();
        fs::create_dir_all(tmp.path().join("20260104 120000.state.zstd")).unwrap();

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("valid.txt")), Some(&fi_a));

        let dir_named_like_zst = tmp.path().join("archive.state.zst");
        fs::create_dir_all(&dir_named_like_zst).unwrap();
        assert!(read_state(&dir_named_like_zst).unwrap().is_none());

        let dir_named_like_zstd = tmp.path().join("archive.state.zstd");
        fs::create_dir_all(&dir_named_like_zstd).unwrap();
        assert!(read_state(&dir_named_like_zstd).unwrap().is_none());
    }

    #[test]
    fn read_state_returns_none_when_no_state_file() {
        let tmp = TempDir::new().unwrap();
        assert!(read_state(tmp.path()).unwrap().is_none());
    }

    #[test]
    fn read_state_errors_on_corrupted_zstd() {
        let tmp = TempDir::new().unwrap();
        fs::write(
            tmp.path().join("20260101 120000.state.zst"),
            b"not valid zstd data",
        )
        .unwrap();

        let err = read_state(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_truncated_zstd() {
        let tmp = TempDir::new().unwrap();
        let fi_a = make_file_info("a.txt", 8, 80);
        let fi_b = make_file_info("b.txt", 9, 90);
        let compressed =
            zstd::stream::encode_all(encode_state_bytes(&[&fi_a, &fi_b]).as_slice(), 0).unwrap();
        assert!(compressed.len() > 8);
        fs::write(
            tmp.path().join("20260101 120000.state.zst"),
            &compressed[..compressed.len() / 2],
        )
        .unwrap();

        let err = read_state(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_zero_byte_zstd_file() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("20260101 120000.state.zst"), b"").unwrap();

        let err = read_state(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_invalid_line_inside_zstd() {
        let tmp = TempDir::new().unwrap();
        let compressed =
            zstd::stream::encode_all(b"this is not a valid state line\n".as_slice(), 0).unwrap();
        fs::write(tmp.path().join("20260101 120000.state.zst"), compressed).unwrap();

        let err = read_state(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_invalid_utf8_in_plain_state() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("20260101 120000.state"), b"\xff\xfe\xfd\n").unwrap();

        let err = read_state(tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn write_state_rejects_same_timestamp_zstd_collision() {
        let tmp = TempDir::new().unwrap();
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_zstd_state(tmp.path(), "20260101 120000.state.zst", &[&fi_old]);

        let checked = [FileCheckResult::New(fi_new)];
        let err =
            write_state_with_timestamp(tmp.path(), "20260101 120000", checked.iter()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert!(!tmp.path().join("20260101 120000.state").exists());
        assert!(!tmp.path().join("20260101 120000.modified").exists());
        assert!(!tmp.path().join("20260101 120000.missing").exists());

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("old.txt")), Some(&fi_old));
    }

    #[test]
    fn write_state_rejects_same_timestamp_legacy_state_zstd_collision() {
        let tmp = TempDir::new().unwrap();
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_zstd_state(tmp.path(), "20260101 120000.state.zstd", &[&fi_old]);

        let checked = [FileCheckResult::New(fi_new)];
        let err =
            write_state_with_timestamp(tmp.path(), "20260101 120000", checked.iter()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert!(!tmp.path().join("20260101 120000.state.zst").exists());
        assert!(!tmp.path().join("20260101 120000.modified").exists());
        assert!(!tmp.path().join("20260101 120000.missing").exists());

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("old.txt")), Some(&fi_old));
    }

    #[test]
    fn write_state_rejects_same_timestamp_plain_collision() {
        let tmp = TempDir::new().unwrap();
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_plain_state(tmp.path(), "20260101 120000.state", &[&fi_old]);

        let checked = [FileCheckResult::New(fi_new)];
        let err =
            write_state_with_timestamp(tmp.path(), "20260101 120000", checked.iter()).unwrap_err();
        assert_eq!(
            err.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::AlreadyExists)
        );
        assert!(!tmp.path().join("20260101 120000.state.zst").exists());
        assert!(!tmp.path().join("20260101 120000.modified").exists());
        assert!(!tmp.path().join("20260101 120000.missing").exists());

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("old.txt")), Some(&fi_old));
    }

    #[test]
    fn write_state_succeeds_for_newer_timestamp_after_zstd() {
        let tmp = TempDir::new().unwrap();
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_zstd_state(tmp.path(), "20260101 120000.state.zst", &[&fi_old]);

        let checked = [FileCheckResult::New(fi_new.clone())];
        write_state_with_timestamp(tmp.path(), "20260101 120001", checked.iter()).unwrap();

        assert!(tmp.path().join("20260101 120001.state.zst").is_file());
        assert!(!tmp.path().join("20260101 120001.state").exists());

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files.len(), 1);
        assert_eq!(loaded.files.get(Path::new("new.txt")), Some(&fi_new));
    }

    #[test]
    fn write_state_writes_zstd_state_and_plain_modified_and_missing() {
        let tmp = TempDir::new().unwrap();
        let fi_new = make_file_info("new.txt", 1, 10);
        let fi_unchanged = make_file_info("unchanged.txt", 2, 20);
        let fi_mod_prev = make_file_info("modified.txt", 3, 30);
        let fi_mod_curr = make_file_info("modified.txt", 4, 35);
        let fi_missing = make_file_info("missing.txt", 5, 50);

        let checked = [
            FileCheckResult::New(fi_new.clone()),
            FileCheckResult::Unmodified(fi_unchanged.clone()),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: fi_mod_prev.clone(),
                current: fi_mod_curr.clone(),
            }),
            FileCheckResult::Missing(fi_missing.clone()),
        ];

        write_state_with_timestamp(tmp.path(), "20260101 120000", checked.iter()).unwrap();

        let zstd_path = tmp.path().join("20260101 120000.state.zst");
        assert!(zstd_path.is_file());
        assert!(!tmp.path().join("20260101 120000.state").exists());

        let raw_zstd = fs::read(&zstd_path).unwrap();
        assert!(raw_zstd.starts_with(ZSTD_MAGIC));

        let decompressed = zstd::stream::decode_all(raw_zstd.as_slice()).unwrap();
        let parsed = parse_state_reader(io::Cursor::new(decompressed), 3).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed.get(Path::new("new.txt")), Some(&fi_new));
        assert_eq!(parsed.get(Path::new("unchanged.txt")), Some(&fi_unchanged));
        assert_eq!(parsed.get(Path::new("modified.txt")), Some(&fi_mod_curr));

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.files, parsed);

        let modified_bytes = fs::read(tmp.path().join("20260101 120000.modified")).unwrap();
        assert!(!modified_bytes.starts_with(ZSTD_MAGIC));
        let modified_text = String::from_utf8(modified_bytes).unwrap();
        let modified_lines: Vec<_> = modified_text.lines().collect();
        assert_eq!(modified_lines.len(), 1);
        assert_eq!(FileInfo::parse(modified_lines[0]).unwrap(), fi_mod_prev);

        let missing_bytes = fs::read(tmp.path().join("20260101 120000.missing")).unwrap();
        assert!(!missing_bytes.starts_with(ZSTD_MAGIC));
        let missing_text = String::from_utf8(missing_bytes).unwrap();
        let missing_lines: Vec<_> = missing_text.lines().collect();
        assert_eq!(missing_lines.len(), 1);
        assert_eq!(FileInfo::parse(missing_lines[0]).unwrap(), fi_missing);

        // Ensure no temporary files remain in state_dir.
        let tmp_leftovers: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                p.extension().is_some_and(|ext| ext == "tmp").then_some(p)
            })
            .collect();
        assert!(
            tmp_leftovers.is_empty(),
            "leftover tmp files: {tmp_leftovers:?}"
        );
    }

    #[test]
    fn write_state_writes_valid_empty_zstd_frame_when_no_files() {
        let tmp = TempDir::new().unwrap();
        write_state_with_timestamp(tmp.path(), "20260101 120000", std::iter::empty()).unwrap();

        let zstd_path = tmp.path().join("20260101 120000.state.zst");
        assert!(zstd_path.is_file());
        let raw = fs::read(&zstd_path).unwrap();
        assert!(raw.starts_with(ZSTD_MAGIC));
        assert!(!tmp.path().join("20260101 120000.modified").exists());
        assert!(!tmp.path().join("20260101 120000.missing").exists());

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert!(loaded.files.is_empty());
    }

    #[test]
    fn write_state_creates_reports_lazily_and_leaves_only_state_when_clean() {
        let tmp = TempDir::new().unwrap();
        let fi_new = make_file_info("new.txt", 1, 10);
        let fi_unchanged = make_file_info("unchanged.txt", 2, 20);
        let checked = [
            FileCheckResult::New(fi_new),
            FileCheckResult::Unmodified(fi_unchanged),
        ];

        write_state_with_timestamp(tmp.path(), "20260101 120000", checked.iter()).unwrap();

        let entries: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["20260101 120000.state.zst"]);
    }

    #[test]
    fn next_available_timestamp_stem_handles_same_second_collisions_in_order() {
        let tmp = TempDir::new().unwrap();
        let fi_0 = make_file_info("v0.txt", 1, 10);
        let fi_1 = make_file_info("v1.txt", 2, 20);
        let fi_2 = make_file_info("v2.txt", 3, 30);

        let stem_0 = next_available_timestamp_stem(tmp.path(), "20260101 120000").unwrap();
        assert_eq!(stem_0, "20260101 120000");
        write_state_with_timestamp(
            tmp.path(),
            &stem_0,
            [FileCheckResult::New(fi_0.clone())].iter(),
        )
        .unwrap();

        let stem_1 = next_available_timestamp_stem(tmp.path(), "20260101 120000").unwrap();
        assert_eq!(stem_1, "20260101 120000_01");
        write_state_with_timestamp(
            tmp.path(),
            &stem_1,
            [FileCheckResult::New(fi_1.clone())].iter(),
        )
        .unwrap();

        let stem_2 = next_available_timestamp_stem(tmp.path(), "20260101 120000").unwrap();
        assert_eq!(stem_2, "20260101 120000_02");
        write_state_with_timestamp(
            tmp.path(),
            &stem_2,
            [FileCheckResult::New(fi_2.clone())].iter(),
        )
        .unwrap();

        let loaded = read_state(tmp.path()).unwrap().unwrap();
        assert_eq!(loaded.path, tmp.path().join("20260101 120000_02.state.zst"));
        assert_eq!(loaded.files.get(Path::new("v2.txt")), Some(&fi_2));
        assert!(!loaded.files.contains_key(Path::new("v0.txt")));
    }

    #[cfg(unix)]
    #[test]
    fn write_state_error_leaves_no_partial_or_tmp_files() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tmp = TempDir::new().unwrap();
        let fi_ok = make_file_info("ok.txt", 1, 10);
        let fi_bad = FileInfo {
            rel_path: PathBuf::from(OsStr::from_bytes(b"bad/\xff/file")),
            sha256_digest: [2; 32],
            mtime: SystemTime::UNIX_EPOCH,
            len: 5,
            last_seen: SystemTime::UNIX_EPOCH,
            fully_read: SystemTime::UNIX_EPOCH,
        };
        let checked = [
            FileCheckResult::New(fi_ok),
            FileCheckResult::Missing(fi_bad),
        ];

        assert!(write_state_with_timestamp(tmp.path(), "20260101 120000", checked.iter()).is_err());
        let remaining: Vec<_> = fs::read_dir(tmp.path()).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "expected empty state_dir after failed write"
        );
    }
}
