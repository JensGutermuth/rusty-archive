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

fn setup_archive(root: &Path, files: &[(&str, &[u8])]) -> (PathBuf, PathBuf) {
    let state_dir = root.join("state");
    let archive_dir = root.join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    fs::create_dir_all(&archive_dir).unwrap();
    for (rel, content) in files {
        write_file(&archive_dir, rel, content);
    }
    let out = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "update failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (state_dir, archive_dir)
}

#[test]
fn verify_default_strict_mode_lists_all_mismatches_and_succeeds_when_clean() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, archive_dir) = setup_archive(
        tmp.path(),
        &[
            ("exact.txt", b"ok"),
            ("mod_diff_len.txt", b"orig"),
            ("mod_same_len.txt", b"same"),
            ("missing.txt", b"gone"),
        ],
    );

    let clean = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(clean.status.success());
    assert!(clean.stdout.is_empty());
    let clean_stderr = String::from_utf8_lossy(&clean.stderr);
    assert!(
        clean_stderr.contains("4 files in archive, 4 files in target directory:"),
        "stderr:\n{clean_stderr}"
    );

    let target_dir = tmp.path().join("target");
    write_file(&target_dir, "exact.txt", b"ok");
    write_file(&target_dir, "mod_diff_len.txt", b"orig-longer");
    write_file(&target_dir, "mod_same_len.txt", b"xxxx");
    write_file(&target_dir, "extra.txt", b"unarchived");

    let mismatch = run_cli(&[
        "verify",
        state_dir.to_str().unwrap(),
        target_dir.to_str().unwrap(),
    ]);
    assert!(!mismatch.status.success());
    let stdout = String::from_utf8_lossy(&mismatch.stdout);
    let stderr = String::from_utf8_lossy(&mismatch.stderr);
    assert!(
        stdout.contains("MODIFIED: mod_diff_len.txt"),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("MODIFIED: mod_same_len.txt"),
        "stdout:\n{stdout}"
    );
    assert!(stdout.contains("MISSING: missing.txt"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("NOT IN ARCHIVE: extra.txt"),
        "stdout:\n{stdout}"
    );
    assert!(!stdout.contains("+ "), "stdout:\n{stdout}");
    assert!(!stdout.contains("M "), "stdout:\n{stdout}");

    assert!(
        stderr.contains("4 files in archive, 4 files in target directory:"),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("└ 1 files missing"), "stderr:\n{stderr}");
    assert!(stderr.contains("└ 2 files modified"), "stderr:\n{stderr}");
    assert!(
        stderr.contains("└ 1 files not found in archive"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn verify_ignore_missing_strict_mode_lists_modified_and_unarchived() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, _) = setup_archive(
        tmp.path(),
        &[("exact.txt", b"ok"), ("absent.txt", b"not-copied")],
    );

    let target_ok = tmp.path().join("target_ok");
    write_file(&target_ok, "exact.txt", b"ok");
    let pass = run_cli(&[
        "verify",
        "--ignore-missing",
        state_dir.to_str().unwrap(),
        target_ok.to_str().unwrap(),
    ]);
    assert!(pass.status.success());

    let target_bad = tmp.path().join("target_bad");
    write_file(&target_bad, "exact.txt", b"tampered");
    write_file(&target_bad, "extra.txt", b"new");
    let fail = run_cli(&[
        "verify",
        "--ignore-missing",
        state_dir.to_str().unwrap(),
        target_bad.to_str().unwrap(),
    ]);
    assert!(!fail.status.success());
    let stdout = String::from_utf8_lossy(&fail.stdout);
    assert!(stdout.contains("MODIFIED: exact.txt"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("NOT IN ARCHIVE: extra.txt"),
        "stdout:\n{stdout}"
    );
    assert!(!stdout.contains("MISSING:"), "stdout:\n{stdout}");
}

#[test]
fn verify_only_presence_require_all_handles_moves_and_lists_missing_and_unarchived() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, _) = setup_archive(
        tmp.path(),
        &[("old/a.txt", b"payload-a"), ("old/b.txt", b"payload-b")],
    );

    let moved_target = tmp.path().join("moved");
    write_file(&moved_target, "relocated/x.txt", b"payload-a");
    write_file(&moved_target, "relocated/y.txt", b"payload-b");
    let pass = run_cli(&[
        "verify",
        "--only-presence",
        state_dir.to_str().unwrap(),
        moved_target.to_str().unwrap(),
    ]);
    assert!(
        pass.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&pass.stderr)
    );

    let bad_target = tmp.path().join("bad_presence");
    write_file(&bad_target, "relocated/x.txt", b"payload-a");
    write_file(&bad_target, "extra.txt", b"unarchived-bytes");
    let fail = run_cli(&[
        "verify",
        "--only-presence",
        state_dir.to_str().unwrap(),
        bad_target.to_str().unwrap(),
    ]);
    assert!(!fail.status.success());
    let stdout = String::from_utf8_lossy(&fail.stdout);
    let expected_missing = Path::new("old").join("b.txt");
    assert!(
        stdout.contains(&format!("MISSING: {}", expected_missing.display())),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("NOT IN ARCHIVE: extra.txt"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn verify_ignore_missing_only_presence_lists_unarchived_and_succeeds_on_subset() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, _) = setup_archive(tmp.path(), &[("a.txt", b"alpha"), ("b.txt", b"beta")]);

    let subset = tmp.path().join("subset");
    write_file(&subset, "elsewhere/copied.txt", b"alpha");
    let pass = run_cli(&[
        "verify",
        "--ignore-missing",
        "--only-presence",
        state_dir.to_str().unwrap(),
        subset.to_str().unwrap(),
    ]);
    assert!(pass.status.success());

    write_file(&subset, "unsaved.txt", b"not-archived");
    let fail = run_cli(&[
        "verify",
        "--ignore-missing",
        "--only-presence",
        state_dir.to_str().unwrap(),
        subset.to_str().unwrap(),
    ]);
    assert!(!fail.status.success());
    let stdout = String::from_utf8_lossy(&fail.stdout);
    assert!(
        stdout.contains("NOT IN ARCHIVE: unsaved.txt"),
        "stdout:\n{stdout}"
    );
}

#[test]
fn verify_delete_found_dry_run_previews_without_deleting_and_rejects_without_delete_found() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, _) = setup_archive(tmp.path(), &[("photo.jpg", b"jpeg-payload")]);

    let target = tmp.path().join("sdcard");
    write_file(&target, "DCIM/photo_copy.jpg", b"jpeg-payload");
    write_file(&target, "DCIM/keep.jpg", b"unarchived");

    let dry = run_cli(&[
        "verify",
        "--ignore-missing",
        "--only-presence",
        "--delete-found",
        "-n",
        state_dir.to_str().unwrap(),
        target.to_str().unwrap(),
    ]);
    assert!(!dry.status.success());
    let stdout = String::from_utf8_lossy(&dry.stdout);
    let stderr = String::from_utf8_lossy(&dry.stderr);
    let expected_copy = Path::new("DCIM").join("photo_copy.jpg");
    let expected_keep = Path::new("DCIM").join("keep.jpg");
    assert!(
        stdout.contains(&format!("WOULD DELETE: {}", expected_copy.display())),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("NOT IN ARCHIVE: {}", expected_keep.display())),
        "stdout:\n{stdout}"
    );
    assert!(
        stderr.contains("└ 1 files would be deleted (dry run)"),
        "stderr:\n{stderr}"
    );
    assert!(target.join("DCIM/photo_copy.jpg").is_file());
    assert!(target.join("DCIM/keep.jpg").is_file());

    let invalid = run_cli(&[
        "verify",
        "--dry-run",
        state_dir.to_str().unwrap(),
        target.to_str().unwrap(),
    ]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("--dry-run requires --delete-found"));
}

#[test]
fn verify_quiet_suppresses_stderr_while_preserving_stdout_status_lines() {
    let tmp = TempDir::new().unwrap();
    let (state_dir, _) = setup_archive(tmp.path(), &[("a.txt", b"alpha")]);

    let target = tmp.path().join("target");
    write_file(&target, "a.txt", b"modified");
    write_file(&target, "extra.txt", b"extra");

    let out = run_cli(&[
        "verify",
        "--quiet",
        state_dir.to_str().unwrap(),
        target.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("MODIFIED: a.txt"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("NOT IN ARCHIVE: extra.txt"),
        "stdout:\n{stdout}"
    );
    assert!(
        !stderr.contains("using ")
            && !stderr.contains("loaded previous states")
            && !stderr.contains("files in archive")
            && !stderr.contains("files modified"),
        "expected no diagnostics or summary in stderr, got:\n{stderr}"
    );

    let clean = run_cli(&[
        "verify",
        "--quiet",
        "--ignore-missing",
        "--delete-found",
        state_dir.to_str().unwrap(),
        target.to_str().unwrap(),
    ]);
    assert!(!clean.status.success());

    let clean_target = tmp.path().join("clean_target");
    write_file(&clean_target, "a.txt", b"alpha");
    let ok = run_cli(&[
        "verify",
        "--quiet",
        state_dir.to_str().unwrap(),
        clean_target.to_str().unwrap(),
    ]);
    assert!(ok.status.success());
    assert!(ok.stdout.is_empty());
    assert!(ok.stderr.is_empty());
}
