use anyhow::{Result, bail};
use rusty_archive::cli::{self, commandline_options};
use rusty_archive::file_check::FileCheckResult;
use rusty_archive::scanner::{ScanMode, ScanOptions, scan};
use rusty_archive::state::{local_utc_offset, read_state};
use rusty_archive::update::run_update;
use rusty_archive::verify::{VerifyOptions, run_verify};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Instant;

fn main() -> Result<()> {
    let utc_offset = local_utc_offset();
    let opts = commandline_options().run();
    let common = opts.resolve_common()?;

    if let cli::Cmd::Verify {
        delete_found: false,
        dry_run: true,
        ..
    } = opts.cmd
    {
        bail!("--dry-run requires --delete-found");
    }

    let (state_dir, directory, mode) = match &opts.cmd {
        cli::Cmd::Update {
            state_dir,
            directory,
            read_all_files,
            ..
        } => (
            state_dir.as_path(),
            directory.as_deref(),
            ScanMode::Update {
                read_all_files: *read_all_files,
            },
        ),
        cli::Cmd::Verify {
            state_dir,
            directory,
            only_presence,
            ..
        } => (
            state_dir.as_path(),
            directory.as_deref(),
            ScanMode::Verify {
                only_presence: *only_presence,
            },
        ),
    };

    let num_threads = common.threads.map_or(1, NonZeroUsize::get);
    if !common.quiet {
        eprintln!("using {num_threads} thread(s)");
    }

    let start_load_old_state = Instant::now();
    let old_states_by_filename = match read_state(state_dir)? {
        Some(loaded) => {
            if !common.quiet {
                eprintln!(
                    "loaded previous states of {} files in {:.1?} from {}",
                    loaded.files.len(),
                    start_load_old_state.elapsed(),
                    loaded.path.display()
                );
            }
            loaded.files
        }
        None => {
            if matches!(opts.cmd, cli::Cmd::Verify { .. }) {
                bail!("no state file found in {:?}", state_dir);
            }
            if !common.quiet {
                eprintln!("no previous state found in {:?}", state_dir);
            }
            HashMap::new()
        }
    };

    let base_path = directory.unwrap_or_else(|| Path::new("."));
    let scan_result = scan(
        ScanOptions {
            base_path,
            num_threads,
            mode,
            exclude_directory: &common.exclude_directory,
            exclude_file: &common.exclude_file,
            exclude_path: &common.exclude_path,
        },
        old_states_by_filename,
        &|check_result| match mode {
            ScanMode::Update { .. } => {
                if common.quiet {
                    return;
                }
                match check_result {
                    FileCheckResult::New(fi) => println!("+ {}", fi.rel_path.display()),
                    FileCheckResult::Modified(fi_mod) => {
                        println!("M {}", fi_mod.current.rel_path.display());
                    }
                    FileCheckResult::Unmodified(fi) if common.verbose => {
                        eprintln!("  {}", fi.rel_path.display());
                    }
                    FileCheckResult::Unmodified(_)
                    | FileCheckResult::Missing(_)
                    | FileCheckResult::NewUnhashed(_)
                    | FileCheckResult::ModifiedUnhashed(_) => {}
                }
            }
            ScanMode::Verify { .. } => {
                if common.verbose {
                    match check_result {
                        FileCheckResult::New(fi) => eprintln!("+ {}", fi.rel_path.display()),
                        FileCheckResult::Unmodified(fi) => eprintln!("  {}", fi.rel_path.display()),
                        FileCheckResult::Modified(fi_mod) => {
                            eprintln!("M {}", fi_mod.current.rel_path.display());
                        }
                        FileCheckResult::ModifiedUnhashed(fi) => {
                            eprintln!("M {}", fi.rel_path.display());
                        }
                        FileCheckResult::Missing(_) | FileCheckResult::NewUnhashed(_) => {}
                    }
                }
            }
        },
    )?;

    match &opts.cmd {
        cli::Cmd::Update { state_dir, .. } => {
            run_update(state_dir, scan_result, utc_offset, common.quiet)?;
        }
        cli::Cmd::Verify {
            ignore_missing,
            only_presence,
            delete_found,
            dry_run,
            ..
        } => {
            run_verify(
                &scan_result.checked_files,
                base_path,
                VerifyOptions {
                    ignore_missing: *ignore_missing,
                    only_presence: *only_presence,
                    delete_found: *delete_found,
                    dry_run: *dry_run,
                    quiet: common.quiet,
                },
                scan_result.archive_file_count,
                scan_result.files_in_target,
                &scan_result.stats,
                scan_result.elapsed,
            )?;
        }
    }

    Ok(())
}
