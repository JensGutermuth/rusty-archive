use crate::file_check::FileCheckResult;
use crate::file_info::FileInfo;

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::{self, File, remove_file};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use time_tz::ToTimezone;
use walkdir::WalkDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StateFileFormat {
    Plain,
    Zstd,
}

impl StateFileFormat {
    fn from_file_name(file_name: &OsStr) -> Option<Self> {
        let name = file_name.to_string_lossy();
        if name.ends_with(".state.zstd") {
            Some(Self::Zstd)
        } else if name.ends_with(".state") {
            Some(Self::Plain)
        } else {
            None
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Plain => "state",
            Self::Zstd => "state.zstd",
        }
    }
}

pub fn read_state(state_dir: &Path) -> Result<HashMap<PathBuf, FileInfo>> {
    let entries = WalkDir::new(state_dir)
        .max_depth(1)
        .sort_by_file_name()
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("Unable to list files in state directory {:?}", state_dir))?;

    let state_file = entries.into_iter().rev().find_map(|entry| {
        if entry.depth() == 0 {
            return None;
        }
        let format = StateFileFormat::from_file_name(entry.file_name())?;
        if !entry.path().is_file() {
            return None;
        }
        Some((entry.into_path(), format))
    });

    if let Some((path, format)) = state_file {
        read_state_file(&path, format)
            .with_context(|| format!("Failed to read state from {:?}", path))
    } else {
        println!("no previous state found in {:?}", state_dir);
        Ok(HashMap::new())
    }
}

fn read_state_file(path: &Path, format: StateFileFormat) -> Result<HashMap<PathBuf, FileInfo>> {
    let file = File::open(path)?;
    match format {
        StateFileFormat::Plain => parse_state_reader(BufReader::new(file)),
        StateFileFormat::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(file)?;
            parse_state_reader(BufReader::new(decoder))
        }
    }
}

fn parse_state_reader<R: BufRead>(mut reader: R) -> Result<HashMap<PathBuf, FileInfo>> {
    let mut states = HashMap::new();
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
    for format in [StateFileFormat::Plain, StateFileFormat::Zstd] {
        let path = state_dir.join(format!("{timestamp}.{}", format.extension()));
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

pub fn write_state<'a>(
    state_dir: &Path,
    checked_files: impl Iterator<Item = &'a FileCheckResult>,
) -> Result<(), io::Error> {
    let system_tz = time_tz::system::get_timezone().expect("Failed to find system timezone");
    let now = OffsetDateTime::now_utc().to_timezone(system_tz);
    let format =
        time::format_description::parse_borrowed::<3>("[year][month][day] [hour][minute][second]")
            .unwrap();
    let timestamp = now.format(&format).unwrap();
    write_state_with_timestamp(state_dir, &timestamp, checked_files)
}

fn write_state_with_timestamp<'a>(
    state_dir: &Path,
    timestamp: &str,
    checked_files: impl Iterator<Item = &'a FileCheckResult>,
) -> Result<(), io::Error> {
    ensure_no_state_collision(state_dir, timestamp)?;

    let state_path = state_dir.join(format!("{timestamp}.{}", StateFileFormat::Zstd.extension()));
    let modified_path = state_dir.join(format!("{timestamp}.modified"));
    let missing_path = state_dir.join(format!("{timestamp}.missing"));

    let state_file = File::options()
        .write(true)
        .create_new(true)
        .open(&state_path)?;
    let state_encoder =
        zstd::stream::write::Encoder::new(state_file, zstd::DEFAULT_COMPRESSION_LEVEL)?;
    let mut state_f = BufWriter::with_capacity(1024 * 1024, state_encoder);
    let mut modified_f = BufWriter::with_capacity(
        1024 * 1024,
        File::options()
            .write(true)
            .create_new(true)
            .open(&modified_path)?,
    );
    let mut missing_f = BufWriter::with_capacity(
        1024 * 1024,
        File::options()
            .write(true)
            .create_new(true)
            .open(&missing_path)?,
    );

    let mut modified_files = 0;
    let mut missing_files = 0;
    for file in checked_files {
        match file {
            FileCheckResult::New(fi) | FileCheckResult::Unmodifed(fi) => {
                fi.write(&mut state_f)?;
            }
            FileCheckResult::Modified(fi) => {
                modified_files += 1;
                fi.previous.write(&mut modified_f)?;
                fi.current.write(&mut state_f)?;
            }
            FileCheckResult::Missing(fi) => {
                missing_files += 1;
                fi.write(&mut missing_f)?;
            }
        }
    }
    let state_encoder = state_f
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    let state_file = state_encoder.finish()?;
    drop(state_file);
    modified_f.flush()?;
    missing_f.flush()?;
    drop(modified_f);
    drop(missing_f);
    if modified_files == 0 {
        remove_file(&modified_path)?;
    }
    if missing_files == 0 {
        remove_file(&missing_path)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_check::FileCheckResultModified;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime};

    const ZSTD_MAGIC: &[u8] = &[0x28, 0xB5, 0x2F, 0xFD];

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rusty-archive-state-{}-{}-{}",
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
        let tmp = TempDir::new("plain");
        let fi_a = make_file_info("a.txt", 1, 10);
        let fi_b = make_file_info("dir/b.bin", 2, 20);
        write_plain_state(&tmp.path, "20260101 120000.state", &[&fi_a, &fi_b]);

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get(Path::new("a.txt")), Some(&fi_a));
        assert_eq!(loaded.get(Path::new("dir/b.bin")), Some(&fi_b));
    }

    #[test]
    fn read_state_reads_zstd_state_file() {
        let tmp = TempDir::new("zstd");
        let fi_a = make_file_info("a.txt", 3, 30);
        let fi_b = make_file_info("dir/b.bin", 4, 40);
        write_zstd_state(&tmp.path, "20260101 120000.state.zstd", &[&fi_a, &fi_b]);

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get(Path::new("a.txt")), Some(&fi_a));
        assert_eq!(loaded.get(Path::new("dir/b.bin")), Some(&fi_b));
    }

    #[test]
    fn read_state_prefers_newer_zstd_over_older_plain() {
        let tmp = TempDir::new("newer-zstd");
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_plain_state(&tmp.path, "20260101 120000.state", &[&fi_old]);
        write_zstd_state(&tmp.path, "20260102 120000.state.zstd", &[&fi_new]);

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(Path::new("new.txt")), Some(&fi_new));
    }

    #[test]
    fn read_state_prefers_newer_plain_over_older_zstd() {
        let tmp = TempDir::new("newer-plain");
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_zstd_state(&tmp.path, "20260101 120000.state.zstd", &[&fi_old]);
        write_plain_state(&tmp.path, "20260102 120000.state", &[&fi_new]);

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(Path::new("new.txt")), Some(&fi_new));
    }

    #[test]
    fn read_state_prefers_zstd_when_same_timestamp() {
        let tmp = TempDir::new("same-ts");
        let fi_plain = make_file_info("plain.txt", 1, 10);
        let fi_zstd = make_file_info("zstd.txt", 2, 20);
        write_plain_state(&tmp.path, "20260102 120000.state", &[&fi_plain]);
        write_zstd_state(&tmp.path, "20260102 120000.state.zstd", &[&fi_zstd]);

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(Path::new("zstd.txt")), Some(&fi_zstd));
    }

    #[test]
    fn read_state_reads_multiframe_zstd() {
        let tmp = TempDir::new("multiframe");
        let fi_a = make_file_info("frame1.txt", 5, 50);
        let fi_b = make_file_info("frame2.txt", 6, 60);

        let mut combined =
            zstd::stream::encode_all(encode_state_bytes(&[&fi_a]).as_slice(), 0).unwrap();
        let frame2 = zstd::stream::encode_all(encode_state_bytes(&[&fi_b]).as_slice(), 0).unwrap();
        combined.extend_from_slice(&frame2);

        fs::write(tmp.path.join("20260101 120000.state.zstd"), combined).unwrap();

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get(Path::new("frame1.txt")), Some(&fi_a));
        assert_eq!(loaded.get(Path::new("frame2.txt")), Some(&fi_b));
    }

    #[test]
    fn read_state_reads_empty_zstd_frame() {
        let tmp = TempDir::new("empty-frame");
        let compressed = zstd::stream::encode_all(b"".as_slice(), 0).unwrap();
        fs::write(tmp.path.join("20260101 120000.state.zstd"), compressed).unwrap();

        let loaded = read_state(&tmp.path).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn read_state_ignores_non_state_files_and_directories() {
        let tmp = TempDir::new("ignore-non-state");
        let fi_a = make_file_info("valid.txt", 7, 70);
        write_zstd_state(&tmp.path, "20260101 120000.state.zstd", &[&fi_a]);

        fs::write(tmp.path.join("20260103 120000.missing"), b"ignored").unwrap();
        fs::write(tmp.path.join("20260103 120000.modified"), b"ignored").unwrap();
        fs::write(tmp.path.join("20260103 120000.zstd"), b"ignored").unwrap();
        fs::write(tmp.path.join("20260103 120000.state.zst"), b"ignored").unwrap();
        fs::write(tmp.path.join("20260103 120000.state.zstd.tmp"), b"ignored").unwrap();
        fs::create_dir_all(tmp.path.join("20260104 120000.state")).unwrap();
        fs::create_dir_all(tmp.path.join("20260104 120000.state.zstd")).unwrap();

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(Path::new("valid.txt")), Some(&fi_a));

        let dir_named_like_state = tmp.path.join("archive.state.zstd");
        fs::create_dir_all(&dir_named_like_state).unwrap();
        let empty = read_state(&dir_named_like_state).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn read_state_returns_empty_when_no_state_file() {
        let tmp = TempDir::new("empty-dir");
        let loaded = read_state(&tmp.path).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn read_state_errors_on_corrupted_zstd() {
        let tmp = TempDir::new("corrupted-zstd");
        fs::write(
            tmp.path.join("20260101 120000.state.zstd"),
            b"not valid zstd data",
        )
        .unwrap();

        let err = read_state(&tmp.path).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_truncated_zstd() {
        let tmp = TempDir::new("truncated-zstd");
        let fi_a = make_file_info("a.txt", 8, 80);
        let fi_b = make_file_info("b.txt", 9, 90);
        let compressed =
            zstd::stream::encode_all(encode_state_bytes(&[&fi_a, &fi_b]).as_slice(), 0).unwrap();
        assert!(compressed.len() > 8);
        fs::write(
            tmp.path.join("20260101 120000.state.zstd"),
            &compressed[..compressed.len() / 2],
        )
        .unwrap();

        let err = read_state(&tmp.path).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_zero_byte_zstd_file() {
        let tmp = TempDir::new("zero-byte-zstd");
        fs::write(tmp.path.join("20260101 120000.state.zstd"), b"").unwrap();

        let err = read_state(&tmp.path).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_invalid_line_inside_zstd() {
        let tmp = TempDir::new("invalid-line-zstd");
        let compressed =
            zstd::stream::encode_all(b"this is not a valid state line\n".as_slice(), 0).unwrap();
        fs::write(tmp.path.join("20260101 120000.state.zstd"), compressed).unwrap();

        let err = read_state(&tmp.path).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn read_state_errors_on_invalid_utf8_in_plain_state() {
        let tmp = TempDir::new("invalid-utf8");
        fs::write(tmp.path.join("20260101 120000.state"), b"\xff\xfe\xfd\n").unwrap();

        let err = read_state(&tmp.path).unwrap_err();
        assert!(
            err.to_string().contains("Failed to read state from"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn write_state_rejects_same_timestamp_zstd_collision() {
        let tmp = TempDir::new("write-collision-zstd");
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_zstd_state(&tmp.path, "20260101 120000.state.zstd", &[&fi_old]);

        let checked = [FileCheckResult::New(fi_new)];
        let err =
            write_state_with_timestamp(&tmp.path, "20260101 120000", checked.iter()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!tmp.path.join("20260101 120000.state").exists());
        assert!(!tmp.path.join("20260101 120000.modified").exists());
        assert!(!tmp.path.join("20260101 120000.missing").exists());

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(Path::new("old.txt")), Some(&fi_old));
    }

    #[test]
    fn write_state_rejects_same_timestamp_plain_collision() {
        let tmp = TempDir::new("write-collision-plain");
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_plain_state(&tmp.path, "20260101 120000.state", &[&fi_old]);

        let checked = [FileCheckResult::New(fi_new)];
        let err =
            write_state_with_timestamp(&tmp.path, "20260101 120000", checked.iter()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(!tmp.path.join("20260101 120000.state.zstd").exists());
        assert!(!tmp.path.join("20260101 120000.modified").exists());
        assert!(!tmp.path.join("20260101 120000.missing").exists());

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(Path::new("old.txt")), Some(&fi_old));
    }

    #[test]
    fn write_state_succeeds_for_newer_timestamp_after_zstd() {
        let tmp = TempDir::new("write-newer-after-zstd");
        let fi_old = make_file_info("old.txt", 1, 10);
        let fi_new = make_file_info("new.txt", 2, 20);
        write_zstd_state(&tmp.path, "20260101 120000.state.zstd", &[&fi_old]);

        let checked = [FileCheckResult::New(fi_new.clone())];
        write_state_with_timestamp(&tmp.path, "20260101 120001", checked.iter()).unwrap();

        assert!(tmp.path.join("20260101 120001.state.zstd").is_file());
        assert!(!tmp.path.join("20260101 120001.state").exists());

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(Path::new("new.txt")), Some(&fi_new));
    }

    #[test]
    fn write_state_writes_zstd_state_and_plain_modified_and_missing() {
        let tmp = TempDir::new("write-zstd-and-reports");
        let fi_new = make_file_info("new.txt", 1, 10);
        let fi_unchanged = make_file_info("unchanged.txt", 2, 20);
        let fi_mod_prev = make_file_info("modified.txt", 3, 30);
        let fi_mod_curr = make_file_info("modified.txt", 4, 35);
        let fi_missing = make_file_info("missing.txt", 5, 50);

        let checked = [
            FileCheckResult::New(fi_new.clone()),
            FileCheckResult::Unmodifed(fi_unchanged.clone()),
            FileCheckResult::Modified(FileCheckResultModified {
                previous: fi_mod_prev.clone(),
                current: fi_mod_curr.clone(),
            }),
            FileCheckResult::Missing(fi_missing.clone()),
        ];

        write_state_with_timestamp(&tmp.path, "20260101 120000", checked.iter()).unwrap();

        let zstd_path = tmp.path.join("20260101 120000.state.zstd");
        assert!(zstd_path.is_file());
        assert!(!tmp.path.join("20260101 120000.state").exists());

        let raw_zstd = fs::read(&zstd_path).unwrap();
        assert!(raw_zstd.starts_with(ZSTD_MAGIC));

        let decompressed = zstd::stream::decode_all(raw_zstd.as_slice()).unwrap();
        let parsed = parse_state_reader(io::Cursor::new(decompressed)).unwrap();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed.get(Path::new("new.txt")), Some(&fi_new));
        assert_eq!(parsed.get(Path::new("unchanged.txt")), Some(&fi_unchanged));
        assert_eq!(parsed.get(Path::new("modified.txt")), Some(&fi_mod_curr));

        let loaded = read_state(&tmp.path).unwrap();
        assert_eq!(loaded, parsed);

        let modified_bytes = fs::read(tmp.path.join("20260101 120000.modified")).unwrap();
        assert!(!modified_bytes.starts_with(ZSTD_MAGIC));
        let modified_text = String::from_utf8(modified_bytes).unwrap();
        let modified_lines: Vec<_> = modified_text.lines().collect();
        assert_eq!(modified_lines.len(), 1);
        assert_eq!(FileInfo::parse(modified_lines[0]).unwrap(), fi_mod_prev);

        let missing_bytes = fs::read(tmp.path.join("20260101 120000.missing")).unwrap();
        assert!(!missing_bytes.starts_with(ZSTD_MAGIC));
        let missing_text = String::from_utf8(missing_bytes).unwrap();
        let missing_lines: Vec<_> = missing_text.lines().collect();
        assert_eq!(missing_lines.len(), 1);
        assert_eq!(FileInfo::parse(missing_lines[0]).unwrap(), fi_missing);
    }

    #[test]
    fn write_state_writes_valid_empty_zstd_frame_when_no_files() {
        let tmp = TempDir::new("write-empty-zstd");
        write_state_with_timestamp(&tmp.path, "20260101 120000", std::iter::empty()).unwrap();

        let zstd_path = tmp.path.join("20260101 120000.state.zstd");
        assert!(zstd_path.is_file());
        let raw = fs::read(&zstd_path).unwrap();
        assert!(raw.starts_with(ZSTD_MAGIC));
        assert!(!tmp.path.join("20260101 120000.modified").exists());
        assert!(!tmp.path.join("20260101 120000.missing").exists());

        let loaded = read_state(&tmp.path).unwrap();
        assert!(loaded.is_empty());
    }

    #[test]
    fn write_state_removes_empty_modified_and_missing_files() {
        let tmp = TempDir::new("write-removes-empty-reports");
        let fi_new = make_file_info("new.txt", 1, 10);
        let fi_unchanged = make_file_info("unchanged.txt", 2, 20);
        let checked = [
            FileCheckResult::New(fi_new),
            FileCheckResult::Unmodifed(fi_unchanged),
        ];

        write_state_with_timestamp(&tmp.path, "20260101 120000", checked.iter()).unwrap();

        assert!(tmp.path.join("20260101 120000.state.zstd").is_file());
        assert!(!tmp.path.join("20260101 120000.modified").exists());
        assert!(!tmp.path.join("20260101 120000.missing").exists());
    }
}
