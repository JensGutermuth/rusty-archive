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

fn find_state_files(state_dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(state_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.is_file()
                && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.ends_with(".state") || n.ends_with(".state.zst") || n.ends_with(".state.zstd")
                })
        })
        .collect();
    files.sort();
    files
}

#[test]
fn initial_update_creates_state_zst_without_modified_or_missing() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "a.txt", b"alpha");
    write_file(&archive_dir, "sub/b.bin", b"beta");

    let out = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("+ a.txt"), "stdout:\n{stdout}");
    let expected_sub = Path::new("sub").join("b.bin");
    assert!(
        stdout.contains(&format!("+ {}", expected_sub.display())),
        "stdout:\n{stdout}"
    );
    assert!(stderr.contains("2 files checked"), "stderr:\n{stderr}");
    assert!(stderr.contains("└ 2 new files"), "stderr:\n{stderr}");
    assert!(stderr.contains("└ 0 files modified"), "stderr:\n{stderr}");
    assert!(
        stderr.contains("└ 0 files newly missing"),
        "stderr:\n{stderr}"
    );

    let entries: Vec<_> = fs::read_dir(&state_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].ends_with(".state.zst"));
}

#[test]
fn incremental_update_skips_unchanged_and_read_all_files_rehashes() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "one.txt", b"first");
    write_file(&archive_dir, "two.txt", b"second");

    let init = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(init.status.success());

    let incremental = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(incremental.status.success());
    let inc_stderr = String::from_utf8_lossy(&incremental.stderr);
    assert!(
        inc_stderr.contains("└ 0 files read"),
        "stderr:\n{inc_stderr}"
    );
    assert!(
        inc_stderr.contains("2 files unchanged"),
        "stderr:\n{inc_stderr}"
    );

    let read_all = run_cli(&[
        "update",
        "--read-all-files",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(read_all.status.success());
    let all_stderr = String::from_utf8_lossy(&read_all.stderr);
    assert!(
        all_stderr.contains("└ 2 files read"),
        "stderr:\n{all_stderr}"
    );
    assert!(
        all_stderr.contains("2 files unchanged"),
        "stderr:\n{all_stderr}"
    );
}

#[test]
fn update_detects_modified_missing_moved_and_duplicate_reclassification_consistently() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "mod_unique.txt", b"unique-orig");
    write_file(&archive_dir, "mod_reused.txt", b"shared-orig");
    write_file(&archive_dir, "dup.txt", b"shared-orig");
    write_file(&archive_dir, "moved_old.txt", b"movable");
    write_file(&archive_dir, "gone.txt", b"deleted");

    assert!(
        run_cli(&[
            "update",
            state_dir.to_str().unwrap(),
            archive_dir.to_str().unwrap(),
        ])
        .status
        .success()
    );
    let first_state = find_state_files(&state_dir).into_iter().next().unwrap();
    let old_state = state_dir.join("20200101 000000.state.zst");
    fs::rename(&first_state, &old_state).unwrap();

    // Mutate archive:
    // - mod_unique.txt modified (old content not elsewhere)
    // - mod_reused.txt modified (old content still exists at dup.txt -> reclassified as New)
    // - moved_old.txt moved to moved_new.txt
    // - gone.txt deleted
    write_file(&archive_dir, "mod_unique.txt", b"unique-changed-size");
    write_file(&archive_dir, "mod_reused.txt", b"reused-changed-size");
    fs::rename(
        archive_dir.join("moved_old.txt"),
        archive_dir.join("moved_new.txt"),
    )
    .unwrap();
    fs::remove_file(archive_dir.join("gone.txt")).unwrap();

    let out = run_cli(&[
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("└ 2 new files"), "stderr:\n{stderr}");
    assert!(stderr.contains("└ 1 files modified"), "stderr:\n{stderr}");
    assert!(stderr.contains("└ 3 files not found:"), "stderr:\n{stderr}");
    assert!(
        stderr.contains("  └ 2 files found elsewhere (moved or duplicates removed)"),
        "stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("  └ 1 files newly missing"),
        "stderr:\n{stderr}"
    );

    let new_state = find_state_files(&state_dir)
        .into_iter()
        .find(|p| p != &old_state)
        .unwrap();
    let stem = new_state
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .strip_suffix(".state.zst")
        .unwrap();

    let modified_report = fs::read_to_string(state_dir.join(format!("{stem}.modified"))).unwrap();
    assert!(modified_report.contains("mod_unique.txt"));
    assert!(!modified_report.contains("mod_reused.txt"));

    let missing_report = fs::read_to_string(state_dir.join(format!("{stem}.missing"))).unwrap();
    assert!(missing_report.contains("gone.txt"));
    assert!(!missing_report.contains("moved_old.txt"));
    assert!(!missing_report.contains("mod_unique.txt"));
}

#[test]
fn update_quiet_and_verbose_flags_control_output_streams() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "keep.txt", b"unchanged");

    let quiet_out = run_cli(&[
        "update",
        "--quiet",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(quiet_out.status.success());
    assert!(
        quiet_out.stdout.is_empty(),
        "stdout:\n{}",
        String::from_utf8_lossy(&quiet_out.stdout)
    );
    assert!(
        quiet_out.stderr.is_empty(),
        "stderr:\n{}",
        String::from_utf8_lossy(&quiet_out.stderr)
    );

    let verbose_out = run_cli(&[
        "update",
        "--read-all-files",
        "--verbose",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(verbose_out.status.success());
    let verbose_stderr = String::from_utf8_lossy(&verbose_out.stderr);
    assert!(
        verbose_stderr.contains("  keep.txt"),
        "stderr:\n{verbose_stderr}"
    );
}
