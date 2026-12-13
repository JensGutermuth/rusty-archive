use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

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

const ZSTD_MAGIC: &[u8] = &[0x28, 0xB5, 0x2F, 0xFD];

fn find_state_files(state_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(state_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.is_file()
                && path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.ends_with(".state") || n.ends_with(".state.zst") || n.ends_with(".state.zstd")
                })
        })
        .collect();
    files.sort();
    files
}

#[test]
fn update_writes_zstd_state_and_verify_reads_it() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = create_archive_state(
        tmp.path(),
        &[
            ("alpha.txt", b"alpha-data"),
            ("nested/beta.bin", b"beta-data"),
        ],
    );

    let state_files = find_state_files(&state_dir);
    assert_eq!(state_files.len(), 1);
    let state_path = &state_files[0];
    assert!(
        state_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.zst")),
        "expected .state.zst file, got {:?}",
        state_path
    );
    let raw = fs::read(state_path).unwrap();
    assert!(raw.starts_with(ZSTD_MAGIC));
    let decompressed = zstd::stream::decode_all(raw.as_slice()).unwrap();
    let text = String::from_utf8(decompressed).unwrap();
    assert!(text.contains("alpha.txt"), "text:\n{}", text);
    let expected_nested = format!("nested{}beta.bin", std::path::MAIN_SEPARATOR);
    assert!(text.contains(&expected_nested), "text:\n{}", text);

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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("loaded previous states of 2 files"),
        "stderr:\n{}",
        stderr
    );

    write_file(&archive_dir, "alpha.txt", b"tampered-data");
    let output_modified = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(!output_modified.status.success());
    let stdout_modified = String::from_utf8_lossy(&output_modified.stdout);
    let stderr_modified = String::from_utf8_lossy(&output_modified.stderr);
    assert!(
        stdout_modified.contains("MODIFIED: alpha.txt"),
        "stdout:\n{}",
        stdout_modified
    );
    assert!(
        stderr_modified.contains("└ 1 files modified"),
        "stderr:\n{}",
        stderr_modified
    );
}

#[test]
fn update_reads_zstd_state_file_and_skips_unchanged() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = create_archive_state(
        tmp.path(),
        &[("one.txt", b"first-file"), ("sub/two.txt", b"second-file")],
    );
    // Use an older timestamp to avoid same-second filename collision with the next update.
    let initial_state = find_state_files(&state_dir).into_iter().next().unwrap();
    fs::rename(&initial_state, state_dir.join("20200101 000000.state.zst")).unwrap();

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
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("loaded previous states of 2 files"),
        "stderr:\n{}",
        stderr
    );
    assert!(stderr.contains("└ 0 files read"), "stderr:\n{}", stderr);
    assert!(stderr.contains("2 files unchanged"), "stderr:\n{}", stderr);

    let state_files = find_state_files(&state_dir);
    assert_eq!(state_files.len(), 2);
    assert!(state_files.iter().all(|path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.zst"))
    }));
}

#[test]
fn update_writes_plain_modified_and_missing_alongside_zstd_state() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = create_archive_state(
        tmp.path(),
        &[
            ("keep.txt", b"keep-data"),
            ("modify.txt", b"initial"),
            ("delete.txt", b"gone-soon"),
        ],
    );
    let initial_state = find_state_files(&state_dir).into_iter().next().unwrap();
    let old_state = state_dir.join("20200101 000000.state.zst");
    fs::rename(&initial_state, &old_state).unwrap();

    write_file(&archive_dir, "modify.txt", b"modified-content-longer");
    fs::remove_file(archive_dir.join("delete.txt")).unwrap();
    write_file(&archive_dir, "added.txt", b"brand-new");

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

    let state_files = find_state_files(&state_dir);
    assert_eq!(state_files.len(), 2);
    let new_state = state_files
        .into_iter()
        .find(|p| p != &old_state)
        .expect("expected a new state file");
    let new_name = new_state.file_name().unwrap().to_str().unwrap();
    let timestamp = new_name
        .strip_suffix(".state.zst")
        .expect("expected new state file to end with .state.zst");

    let raw_state = fs::read(&new_state).unwrap();
    assert!(raw_state.starts_with(ZSTD_MAGIC));
    let state_text =
        String::from_utf8(zstd::stream::decode_all(raw_state.as_slice()).unwrap()).unwrap();
    assert!(state_text.contains("keep.txt"));
    assert!(state_text.contains("modify.txt"));
    assert!(state_text.contains("added.txt"));
    assert!(!state_text.contains("delete.txt"));

    let modified_bytes = fs::read(state_dir.join(format!("{timestamp}.modified"))).unwrap();
    assert!(!modified_bytes.starts_with(ZSTD_MAGIC));
    let modified_text = String::from_utf8(modified_bytes).unwrap();
    assert!(modified_text.contains("modify.txt"));

    let missing_bytes = fs::read(state_dir.join(format!("{timestamp}.missing"))).unwrap();
    assert!(!missing_bytes.starts_with(ZSTD_MAGIC));
    let missing_text = String::from_utf8(missing_bytes).unwrap();
    assert!(missing_text.contains("delete.txt"));
}

#[test]
fn verify_and_update_read_legacy_plain_state_files() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = create_archive_state(
        tmp.path(),
        &[("one.txt", b"first-file"), ("sub/two.txt", b"second-file")],
    );

    let zstd_state = find_state_files(&state_dir).into_iter().next().unwrap();
    let compressed = fs::read(&zstd_state).unwrap();
    let plain = zstd::stream::decode_all(compressed.as_slice()).unwrap();
    fs::write(state_dir.join("20200101 000000.state"), plain).unwrap();
    fs::remove_file(&zstd_state).unwrap();

    let verify_out = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        verify_out.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_stderr = String::from_utf8_lossy(&verify_out.stderr);
    assert!(verify_stderr.contains("loaded previous states of 2 files"));

    let update_out = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        update_out.status.success(),
        "update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&update_out.stdout),
        String::from_utf8_lossy(&update_out.stderr)
    );
    let update_stderr = String::from_utf8_lossy(&update_out.stderr);
    assert!(update_stderr.contains("loaded previous states of 2 files"));
    assert!(update_stderr.contains("└ 0 files read"));
    assert!(update_stderr.contains("2 files unchanged"));

    let state_files = find_state_files(&state_dir);
    assert_eq!(state_files.len(), 2);
    assert!(state_files.iter().any(|path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.zst"))
    }));
}

#[test]
fn verify_and_update_read_state_zst_alongside_report_and_extra_files() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = create_archive_state(
        tmp.path(),
        &[("one.txt", b"first-file"), ("sub/two.txt", b"second-file")],
    );

    let initial_state = find_state_files(&state_dir).into_iter().next().unwrap();
    let older_state = state_dir.join("20200101 000000.state.zst");
    fs::rename(&initial_state, &older_state).unwrap();

    // Populate companion and extra files mirroring real-world state directories.
    for name in [
        "20200101 000000.missing.zst",
        "20200101 000000.modified.zst",
        "20200101 000000.modified",
        "20200101 000000.state.sorted",
        "20200101 000000.state.uniq",
        "20990101 000000.missing.zst",
        "20990101 000000.modified.zst",
        "20990101 000000.modified",
        "20990101 000000.state.sorted",
        "20990101 000000.state.uniq",
    ] {
        fs::write(state_dir.join(name), b"non-state artifact").unwrap();
    }

    let verify_out = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        verify_out.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_stderr = String::from_utf8_lossy(&verify_out.stderr);
    assert!(verify_stderr.contains("loaded previous states of 2 files"));

    let update_out = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        update_out.status.success(),
        "update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&update_out.stdout),
        String::from_utf8_lossy(&update_out.stderr)
    );
    let update_stderr = String::from_utf8_lossy(&update_out.stderr);
    assert!(update_stderr.contains("loaded previous states of 2 files"));
    assert!(update_stderr.contains("└ 0 files read"));
    assert!(update_stderr.contains("2 files unchanged"));

    let state_files = find_state_files(&state_dir);
    assert_eq!(state_files.len(), 2);
    assert!(state_files.iter().all(|path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.zst"))
    }));
}

#[test]
fn verify_and_update_read_legacy_state_zstd_and_write_state_zst() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = create_archive_state(
        tmp.path(),
        &[("one.txt", b"first-file"), ("sub/two.txt", b"second-file")],
    );

    let initial_state = find_state_files(&state_dir).into_iter().next().unwrap();
    let legacy_state = state_dir.join("20200101 000000.state.zstd");
    fs::rename(&initial_state, &legacy_state).unwrap();

    let verify_out = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        verify_out.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_stderr = String::from_utf8_lossy(&verify_out.stderr);
    assert!(verify_stderr.contains("loaded previous states of 2 files"));

    let update_out = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        update_out.status.success(),
        "update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&update_out.stdout),
        String::from_utf8_lossy(&update_out.stderr)
    );
    let update_stderr = String::from_utf8_lossy(&update_out.stderr);
    assert!(update_stderr.contains("loaded previous states of 2 files"));
    assert!(update_stderr.contains("└ 0 files read"));
    assert!(update_stderr.contains("2 files unchanged"));

    let state_files = find_state_files(&state_dir);
    assert_eq!(state_files.len(), 2, "state_files={state_files:?}");
    let new_state = state_files
        .into_iter()
        .find(|path| path != &legacy_state)
        .expect("expected newly written state file");
    assert!(
        new_state
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".state.zst")),
        "expected new state file to end with .state.zst, got {:?}",
        new_state
    );
}

#[test]
fn verify_fails_gracefully_on_corrupted_zstd_state_file() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    write_file(&archive_dir, "file.txt", b"hello");
    fs::write(
        state_dir.join("20260101 000000.state.zst"),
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

#[test]
fn verify_fails_fast_when_state_dir_is_empty() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("empty_state");
    let target_dir = tmp.path().join("target");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&target_dir).unwrap();
    write_file(&target_dir, "file.txt", b"should not even matter");

    let output = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        target_dir.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no state file found"),
        "stderr:\n{}",
        stderr
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("files in archive"),
        "verify should fail fast before scanning, stdout:\n{}",
        stdout
    );
}

#[test]
fn update_succeeds_twice_within_same_second() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = create_archive_state(tmp.path(), &[("one.txt", b"one")]);
    write_file(&archive_dir, "two.txt", b"two");

    let second_update = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        second_update.status.success(),
        "second update failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&second_update.stdout),
        String::from_utf8_lossy(&second_update.stderr)
    );

    let state_files = find_state_files(&state_dir);
    assert_eq!(state_files.len(), 2, "state_files={state_files:?}");

    let verify_out = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        verify_out.status.success(),
        "verify failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
    let verify_stderr = String::from_utf8_lossy(&verify_out.stderr);
    assert!(verify_stderr.contains("loaded previous states of 2 files"));
}
