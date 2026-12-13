use std::fs;
use std::path::Path;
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

#[test]
fn exclude_directory_dot_prefix_does_not_skip_root_dot() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "keep.txt", b"visible");
    write_file(&archive_dir, ".git/config", b"ignored-hidden-dir");

    let update_out = Command::new(env!("CARGO_BIN_EXE_rusty-archive"))
        .current_dir(&archive_dir)
        .args([
            "update",
            "--exclude-directory",
            r"^\.",
            state_dir.to_str().unwrap(),
            ".",
        ])
        .output()
        .unwrap();
    assert!(
        update_out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&update_out.stderr)
    );
    let stderr = String::from_utf8_lossy(&update_out.stderr);
    assert!(stderr.contains("1 files checked"), "stderr:\n{stderr}");
    assert!(stderr.contains("└ 1 new files"), "stderr:\n{stderr}");

    let verify_out = Command::new(env!("CARGO_BIN_EXE_rusty-archive"))
        .current_dir(&archive_dir)
        .args([
            "verify",
            "--exclude-directory",
            r"^\.",
            state_dir.to_str().unwrap(),
            ".",
        ])
        .output()
        .unwrap();
    assert!(
        verify_out.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn exclude_path_prunes_directory_without_descending_into_unreadable_entries() {
    use std::os::unix::fs::PermissionsExt;

    if std::env::var_os("USER").is_some_and(|u| u == "root") {
        return;
    }

    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "keep.txt", b"ok");
    let secret_dir = archive_dir.join("private_cache");
    write_file(&secret_dir, "nested.txt", b"should-not-walk");
    fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o000)).unwrap();

    let out = run_cli(&[
        "update",
        "--exclude-path",
        r"private_cache$",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    let _ = fs::set_permissions(&secret_dir, fs::Permissions::from_mode(0o755));

    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("1 files checked"), "stderr:\n{stderr}");
}

#[test]
fn exclude_file_works_both_before_and_after_subcommands() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "keep.txt", b"keep");
    write_file(&archive_dir, "skip.tmp", b"tmp");

    let update_out = run_cli(&[
        "--exclude-file",
        r"\.tmp$",
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(update_out.status.success());
    assert!(
        String::from_utf8_lossy(&update_out.stderr).contains("1 files checked"),
        "stderr:\n{}",
        String::from_utf8_lossy(&update_out.stderr)
    );

    let verify_out = run_cli(&[
        "verify",
        "--exclude-file",
        r"\.tmp$",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        verify_out.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&verify_out.stdout),
        String::from_utf8_lossy(&verify_out.stderr)
    );
}

#[test]
fn threads_validation_and_multi_thread_equivalence() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let archive_dir = tmp.path().join("archive");
    fs::create_dir_all(&state_dir).unwrap();
    write_file(&archive_dir, "a.bin", &vec![1_u8; 64 * 1024]);
    write_file(&archive_dir, "b.bin", &vec![2_u8; 300 * 1024]);

    let zero_before = run_cli(&[
        "--threads",
        "0",
        "update",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(!zero_before.status.success());

    let zero_after = run_cli(&[
        "update",
        "--threads",
        "0",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(!zero_after.status.success());

    let single = run_cli(&[
        "update",
        "--threads",
        "1",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(single.status.success());

    let multi_verify = run_cli(&[
        "verify",
        "--threads",
        "4",
        state_dir.to_str().unwrap(),
        archive_dir.to_str().unwrap(),
    ]);
    assert!(
        multi_verify.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&multi_verify.stdout),
        String::from_utf8_lossy(&multi_verify.stderr)
    );
    assert!(String::from_utf8_lossy(&multi_verify.stderr).contains("using 4 thread(s)"));
}

#[test]
fn quiet_and_verbose_together_is_rejected() {
    let tmp = TempDir::new().unwrap();
    let out = run_cli(&[
        "update",
        "--quiet",
        "--verbose",
        tmp.path().to_str().unwrap(),
        tmp.path().to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("--quiet and --verbose cannot be used together")
    );
}
