use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(name: &str) -> Self {
        let id = NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rusty-archive-state-zstd-it-{}-{}-{}",
            name,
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

fn write_file(base: &Path, rel: &str, content: &[u8]) {
    let full = base.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(full, content).unwrap();
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rusty-archive"))
        .args(args)
        .output()
        .unwrap()
}

fn create_archive_state(root: &Path, archive_files: &[(&str, &[u8])]) -> (PathBuf, PathBuf) {
    let state_dir = root.join("state");
    let archive_dir = root.join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    for (rel, content) in archive_files {
        write_file(&archive_dir, rel, content);
    }
    let output = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (state_dir, archive_dir)
}

fn compress_state_to_zstd(state_dir: &Path, target_file_name: Option<&str>) -> PathBuf {
    let plain_path = fs::read_dir(state_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".state"))
        })
        .expect("expected a .state file in state_dir");

    let raw = fs::read(&plain_path).unwrap();
    let compressed = zstd::stream::encode_all(raw.as_slice(), 0).unwrap();

    let zstd_path = match target_file_name {
        Some(name) => state_dir.join(name),
        None => {
            let name = plain_path.file_name().unwrap().to_str().unwrap();
            state_dir.join(format!("{name}.zstd"))
        }
    };
    fs::write(&zstd_path, compressed).unwrap();
    fs::remove_file(&plain_path).unwrap();
    zstd_path
}

#[test]
fn verify_reads_zstd_state_file() {
    let tmp = TempDir::new("verify-zstd");
    let (state_dir, archive_dir) = create_archive_state(
        &tmp.path,
        &[
            ("alpha.txt", b"alpha-data"),
            ("nested/beta.bin", b"beta-data"),
        ],
    );
    compress_state_to_zstd(&state_dir, None);

    let output = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("loaded previous states of 2 files"),
        "stdout:\n{}",
        stdout
    );

    write_file(&archive_dir, "alpha.txt", b"tampered-data");
    let output_modified = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(!output_modified.status.success());
    let stdout_modified = String::from_utf8_lossy(&output_modified.stdout);
    assert!(
        stdout_modified.contains("M alpha.txt"),
        "stdout:\n{}",
        stdout_modified
    );
    assert!(
        stdout_modified.contains("└ 1 files missing or modified"),
        "stdout:\n{}",
        stdout_modified
    );
}

#[test]
fn update_reads_zstd_state_file_and_skips_unchanged() {
    let tmp = TempDir::new("update-zstd");
    let (state_dir, archive_dir) = create_archive_state(
        &tmp.path,
        &[("one.txt", b"first-file"), ("sub/two.txt", b"second-file")],
    );
    // Use an older timestamp to avoid same-second filename collision with the next update.
    compress_state_to_zstd(&state_dir, Some("20200101 000000.state.zstd"));

    let output = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("loaded previous states of 2 files"),
        "stdout:\n{}",
        stdout
    );
    assert!(stdout.contains("└ 0 files read"), "stdout:\n{}", stdout);
    assert!(stdout.contains("2 files unchanged"), "stdout:\n{}", stdout);
}

#[test]
fn verify_fails_gracefully_on_corrupted_zstd_state_file() {
    let tmp = TempDir::new("corrupt-zstd");
    let state_dir = tmp.path.join("state");
    let archive_dir = tmp.path.join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    write_file(&archive_dir, "file.txt", b"hello");
    fs::write(
        state_dir.join("20260101 000000.state.zstd"),
        b"corrupted zstd bytes",
    )
    .unwrap();

    let output = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Failed to read state from"),
        "stderr:\n{}",
        stderr
    );
    assert!(!stderr.contains("panicked at"), "stderr:\n{}", stderr);
}
