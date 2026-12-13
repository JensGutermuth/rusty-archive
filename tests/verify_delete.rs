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
            "rusty-archive-it-{}-{}-{}",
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

#[test]
fn verify_delete_found_only_presence_deletes_archived_and_keeps_unarchived() {
    let tmp = TempDir::new("partial-delete");
    let (state_dir, archive_dir) = create_archive_state(
        &tmp.path,
        &[("a.txt", b"content-a"), ("nested/b.txt", b"content-b")],
    );

    let target_dir = tmp.path.join("sdcard");
    write_file(&target_dir, "a.txt", b"content-a");
    write_file(&target_dir, "DCIM/moved_b.txt", b"content-b");
    write_file(&target_dir, "DCIM/unsaved.txt", b"new-content");

    let output = run_cli(&[
        "verify",
        "--ignore-missing",
        "--only-presence",
        "--delete-found",
        state_dir.to_str().unwrap(),
        target_dir.to_str().unwrap(),
    ]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let moved_rel = Path::new("DCIM").join("moved_b.txt");
    let unsaved_rel = Path::new("DCIM").join("unsaved.txt");
    assert!(stdout.contains("DELETED: a.txt"), "stdout:\n{}", stdout);
    assert!(
        stdout.contains(&format!("DELETED: {}", moved_rel.to_string_lossy())),
        "stdout:\n{}",
        stdout
    );
    assert!(
        stdout.contains(&format!(
            "NOT IN ARCHIVE: {}",
            unsaved_rel.to_string_lossy()
        )),
        "stdout:\n{}",
        stdout
    );
    assert!(stdout.contains("└ 2 files deleted"), "stdout:\n{}", stdout);

    assert!(!target_dir.join("a.txt").exists());
    assert!(!target_dir.join("DCIM/moved_b.txt").exists());
    assert!(target_dir.join("DCIM/unsaved.txt").is_file());
    assert!(archive_dir.join("a.txt").is_file());
    assert!(archive_dir.join("nested/b.txt").is_file());
}

#[test]
fn verify_delete_found_only_presence_exits_zero_when_all_archived() {
    let tmp = TempDir::new("all-archived");
    let (state_dir, _archive_dir) = create_archive_state(
        &tmp.path,
        &[("one.bin", b"one-payload"), ("two.bin", b"two-payload")],
    );

    let target_dir = tmp.path.join("card");
    write_file(&target_dir, "copy1/one.bin", b"one-payload");
    write_file(&target_dir, "copy2/one_dup.bin", b"one-payload");
    write_file(&target_dir, "two.bin", b"two-payload");

    let output = run_cli(&[
        "verify",
        "--ignore-missing",
        "--only-presence",
        "--delete-found",
        state_dir.to_str().unwrap(),
        target_dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("└ 3 files deleted"), "stdout:\n{}", stdout);
    assert!(!target_dir.join("copy1/one.bin").exists());
    assert!(!target_dir.join("copy2/one_dup.bin").exists());
    assert!(!target_dir.join("two.bin").exists());
    assert!(target_dir.join("copy1").is_dir());
    assert!(target_dir.join("copy2").is_dir());
}

#[test]
fn verify_delete_found_strict_paths_deletes_only_exact_matches() {
    let tmp = TempDir::new("strict-paths");
    let (state_dir, _archive_dir) = create_archive_state(
        &tmp.path,
        &[("exact.txt", b"exact"), ("mod.txt", b"original")],
    );

    let target_dir = tmp.path.join("backup");
    write_file(&target_dir, "exact.txt", b"exact");
    write_file(&target_dir, "mod.txt", b"tampered");
    write_file(&target_dir, "moved.txt", b"original");

    let output = run_cli(&[
        "verify",
        "--ignore-missing",
        "--delete-found",
        state_dir.to_str().unwrap(),
        target_dir.to_str().unwrap(),
    ]);
    assert!(!output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("DELETED: exact.txt"), "stdout:\n{}", stdout);
    assert!(stdout.contains("MODIFIED: mod.txt"), "stdout:\n{}", stdout);
    assert!(stdout.contains("└ 1 files deleted"), "stdout:\n{}", stdout);

    assert!(!target_dir.join("exact.txt").exists());
    assert!(target_dir.join("mod.txt").is_file());
    assert!(target_dir.join("moved.txt").is_file());
}

#[test]
fn verify_delete_found_respects_exclude_file() {
    let tmp = TempDir::new("exclude-file");
    let (state_dir, _archive_dir) = create_archive_state(
        &tmp.path,
        &[("photo.jpg", b"jpeg-bytes"), ("ignore.tmp", b"temp-bytes")],
    );

    let target_dir = tmp.path.join("target");
    write_file(&target_dir, "photo.jpg", b"jpeg-bytes");
    write_file(&target_dir, "ignore.tmp", b"temp-bytes");

    let output = run_cli(&[
        "--exclude-file",
        r"\.tmp$",
        "verify",
        "--ignore-missing",
        "--only-presence",
        "--delete-found",
        state_dir.to_str().unwrap(),
        target_dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("└ 1 files deleted"), "stdout:\n{}", stdout);
    assert!(!target_dir.join("photo.jpg").exists());
    assert!(target_dir.join("ignore.tmp").is_file());
}

#[test]
fn verify_without_delete_found_preserves_files() {
    let tmp = TempDir::new("no-delete");
    let (state_dir, _archive_dir) = create_archive_state(&tmp.path, &[("doc.txt", b"doc-bytes")]);

    let target_dir = tmp.path.join("copy");
    write_file(&target_dir, "doc.txt", b"doc-bytes");

    let output = run_cli(&[
        "verify",
        "--ignore-missing",
        "--only-presence",
        state_dir.to_str().unwrap(),
        target_dir.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("files deleted"), "stdout:\n{}", stdout);
    assert!(target_dir.join("doc.txt").is_file());
}

#[test]
fn verify_help_lists_delete_found() {
    let output = run_cli(&["verify", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--delete-found"), "stdout:\n{}", stdout);
}
