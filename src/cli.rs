use anyhow::{Result, bail};
use bpaf::Bpaf;
use regex::Regex;
use std::num::NonZeroUsize;
use std::path::PathBuf;

fn regex(arg: String) -> Result<Regex, regex::Error> {
    Regex::new(&arg)
}

#[derive(Clone, Debug, Default, Bpaf)]
pub struct CommonOptions {
    /// number of threads to use for reading files [default: 1]
    ///
    /// Increasing this to about 8 increases performance
    /// for reading from SSDs. Increasing this when reading
    /// from HDDs will most likely hurt performance fairly badly.
    #[bpaf(short, long, argument("THREADS"))]
    pub threads: Option<NonZeroUsize>,

    /// Exclude directories matching this regular expression
    ///
    /// Only the name of the directory is checked. Use --exclude-path
    /// to check the full path.
    #[bpaf(argument::<String>("REGEX"), parse(regex), many)]
    pub exclude_directory: Vec<Regex>,

    /// Exclude files matching this regular expression
    ///
    /// Only the name of the file is checked. Use --exclude-path
    /// to check the full path.
    #[bpaf(argument::<String>("REGEX"), parse(regex), many)]
    pub exclude_file: Vec<Regex>,

    /// Exclude files and directories whose paths match this regular expression
    #[bpaf(argument::<String>("REGEX"), parse(regex), many)]
    pub exclude_path: Vec<Regex>,

    /// Suppress diagnostic and summary output on stderr (and progress output in update)
    #[bpaf(short, long)]
    pub quiet: bool,

    /// Print detailed per-file progress on stderr
    #[bpaf(short, long)]
    pub verbose: bool,
}

#[derive(Clone, Debug, Bpaf)]
pub enum Cmd {
    /// Update the archive state
    #[bpaf(command)]
    Update {
        /// Skip comparison of modification times and sizes and read all files
        read_all_files: bool,

        #[bpaf(external(common_options))]
        common: CommonOptions,

        /// directory to store the state in
        #[bpaf(positional::<PathBuf>("STATE_DIR"))]
        state_dir: PathBuf,

        /// directory to search for files in [default: current directory]
        #[bpaf(positional::<PathBuf>("DIRECTORY"))]
        directory: Option<PathBuf>,
    },

    /// Verify files based on archive state
    #[bpaf(command)]
    Verify {
        /// Allow files present in the archive state to be missing
        ignore_missing: bool,

        /// Just check files are in the archive, don't verify paths
        only_presence: bool,

        /// Delete files found in the archive
        delete_found: bool,

        /// Preview files that would be deleted without modifying disk (requires --delete-found)
        #[bpaf(short('n'), long)]
        dry_run: bool,

        #[bpaf(external(common_options))]
        common: CommonOptions,

        /// directory to store the state in
        #[bpaf(positional::<PathBuf>("STATE_DIR"))]
        state_dir: PathBuf,

        /// directory to search for files in [default: current directory]
        #[bpaf(positional::<PathBuf>("DIRECTORY"))]
        directory: Option<PathBuf>,
    },
}

#[derive(Clone, Debug, Bpaf)]
#[bpaf(options, version)]
/// Hash files in a directory tree
pub struct CommandlineOptions {
    #[bpaf(external(common_options), hide)]
    pub global: CommonOptions,

    #[bpaf(external)]
    pub cmd: Cmd,
}

impl CommandlineOptions {
    pub fn resolve_common(&self) -> Result<CommonOptions> {
        let cmd_common = match &self.cmd {
            Cmd::Update { common, .. } | Cmd::Verify { common, .. } => common,
        };
        let threads = match (self.global.threads, cmd_common.threads) {
            (Some(_), Some(_)) => {
                bail!("--threads cannot be specified both before and after the subcommand")
            }
            (a, b) => a.or(b),
        };

        let mut exclude_directory = self.global.exclude_directory.clone();
        exclude_directory.extend(cmd_common.exclude_directory.iter().cloned());

        let mut exclude_file = self.global.exclude_file.clone();
        exclude_file.extend(cmd_common.exclude_file.iter().cloned());

        let mut exclude_path = self.global.exclude_path.clone();
        exclude_path.extend(cmd_common.exclude_path.iter().cloned());

        let quiet = self.global.quiet || cmd_common.quiet;
        let verbose = self.global.verbose || cmd_common.verbose;
        if quiet && verbose {
            bail!("--quiet and --verbose cannot be used together");
        }

        Ok(CommonOptions {
            threads,
            exclude_directory,
            exclude_file,
            exclude_path,
            quiet,
            verbose,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_cli_invariants() {
        commandline_options().check_invariants(false);
    }

    #[test]
    fn rejects_zero_threads() {
        assert!(
            commandline_options()
                .run_inner(&["--threads", "0", "update", "state"])
                .is_err()
        );
        assert!(
            commandline_options()
                .run_inner(&["update", "--threads", "0", "state"])
                .is_err()
        );
    }

    #[test]
    fn parses_common_options_both_before_and_after_subcommand() {
        let before = commandline_options()
            .run_inner(&[
                "--threads",
                "4",
                "--exclude-file",
                r"\.tmp$",
                "verify",
                "--only-presence",
                "state_dir",
                "target_dir",
            ])
            .unwrap();
        let common_before = before.resolve_common().unwrap();
        assert_eq!(common_before.threads.map(NonZeroUsize::get), Some(4));
        assert_eq!(common_before.exclude_file.len(), 1);

        let after = commandline_options()
            .run_inner(&[
                "verify",
                "--threads",
                "2",
                "--exclude-file",
                r"\.tmp$",
                "--exclude-directory",
                r"^\.",
                "--exclude-path",
                "secret",
                "--delete-found",
                "--dry-run",
                "--quiet",
                "state_dir",
                "target_dir",
            ])
            .unwrap();
        let common_after = after.resolve_common().unwrap();
        assert_eq!(common_after.threads.map(NonZeroUsize::get), Some(2));
        assert_eq!(common_after.exclude_file.len(), 1);
        assert_eq!(common_after.exclude_directory.len(), 1);
        assert_eq!(common_after.exclude_path.len(), 1);
        assert!(common_after.quiet);
        assert!(!common_after.verbose);
        assert!(matches!(
            after.cmd,
            Cmd::Verify {
                dry_run: true,
                delete_found: true,
                ..
            }
        ));

        let mixed = commandline_options()
            .run_inner(&[
                "--exclude-file",
                r"\.tmp$",
                "verify",
                "--only-presence",
                "--quiet",
                "state_dir",
                "target_dir",
            ])
            .unwrap();
        let common_mixed = mixed.resolve_common().unwrap();
        assert_eq!(common_mixed.exclude_file.len(), 1);
        assert!(common_mixed.quiet);
    }

    #[test]
    fn rejects_conflicting_quiet_and_verbose_or_duplicate_threads() {
        let conflict = commandline_options()
            .run_inner(&["update", "--quiet", "--verbose", "state"])
            .unwrap();
        assert!(conflict.resolve_common().is_err());

        let dup_threads = commandline_options()
            .run_inner(&["--threads", "2", "update", "--threads", "4", "state"])
            .unwrap();
        assert!(dup_threads.resolve_common().is_err());
    }

    #[test]
    fn subcommand_help_lists_common_options() {
        let update_help = commandline_options()
            .run_inner(&["update", "--help"])
            .unwrap_err()
            .unwrap_stdout();
        assert!(update_help.contains("--threads"), "{update_help}");
        assert!(update_help.contains("--exclude-directory"), "{update_help}");
        assert!(update_help.contains("--exclude-file"), "{update_help}");
        assert!(update_help.contains("--exclude-path"), "{update_help}");
        assert!(update_help.contains("--quiet"), "{update_help}");
        assert!(update_help.contains("--verbose"), "{update_help}");

        let verify_help = commandline_options()
            .run_inner(&["verify", "--help"])
            .unwrap_err()
            .unwrap_stdout();
        assert!(verify_help.contains("--threads"), "{verify_help}");
        assert!(verify_help.contains("--dry-run"), "{verify_help}");
        assert!(verify_help.contains("--quiet"), "{verify_help}");
    }
}
