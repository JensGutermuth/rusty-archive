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

    let (state_dir, directory, mode) = match &opts.cmd {
        cli::Cmd::Update {
            state_dir,
            directory,
            read_all_files,
        } => (
            state_dir.as_path(),
            directory.as_deref(),
            ScanMode::Update {
                read_all_files: *read_all_files,
            },
        ),
        cli::Cmd::Verify {
            ignore_missing: _,
            state_dir,
            directory,
            only_presence,
            delete_found: _,
        } => (
            state_dir.as_path(),
            directory.as_deref(),
            ScanMode::Verify {
                only_presence: *only_presence,
            },
        ),
    };

    let num_threads = opts.threads.map_or(1, NonZeroUsize::get);
    println!("using {num_threads} thread(s)");

    let start_load_old_state = Instant::now();
    let old_states_by_filename = match read_state(state_dir)? {
        Some(loaded) => {
            println!(
                "loaded previous states of {} files in {:.1?} from {}",
                loaded.files.len(),
                start_load_old_state.elapsed(),
                loaded.path.display()
            );
            loaded.files
        }
        None => {
            if matches!(opts.cmd, cli::Cmd::Verify { .. }) {
                bail!("no state file found in {:?}", state_dir);
            }
            println!("no previous state found in {:?}", state_dir);
            HashMap::new()
        }
    };

    let base_path = directory.unwrap_or_else(|| Path::new("."));
    let scan_result = scan(
        ScanOptions {
            base_path,
            num_threads,
            mode,
            exclude_directory: &opts.exclude_directory,
            exclude_file: &opts.exclude_file,
            exclude_path: &opts.exclude_path,
        },
        old_states_by_filename,
        &|check_result| match check_result {
            FileCheckResult::New(fi) => println!("+ {}", fi.rel_path.display()),
            FileCheckResult::Unmodified(fi) => println!("  {}", fi.rel_path.display()),
            FileCheckResult::Modified(fi_mod) => {
                println!("M {}", fi_mod.current.rel_path.display());
            }
            FileCheckResult::ModifiedUnhashed(fi) => {
                println!("M {}", fi.rel_path.display());
            }
            FileCheckResult::Missing(_) | FileCheckResult::NewUnhashed(_) => {}
        },
    )?;

    match &opts.cmd {
        cli::Cmd::Update { state_dir, .. } => {
            run_update(state_dir, scan_result, utc_offset)?;
        }
        cli::Cmd::Verify {
            ignore_missing,
            only_presence,
            delete_found,
            ..
        } => {
            run_verify(
                &scan_result.checked_files,
                base_path,
                VerifyOptions {
                    ignore_missing: *ignore_missing,
                    only_presence: *only_presence,
                    delete_found: *delete_found,
                },
                &scan_result.stats,
                scan_result.elapsed,
            )?;
        }
    }

    Ok(())
}
