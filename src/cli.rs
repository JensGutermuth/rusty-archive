use bpaf::Bpaf;
use regex::Regex;
use std::num::NonZeroUsize;
use std::path::PathBuf;

fn regex(arg: String) -> Result<Regex, regex::Error> {
    Regex::new(&arg)
}

#[derive(Clone, Debug, Bpaf)]
pub enum Cmd {
    /// Update the archive state
    #[bpaf(command)]
    Update {
        /// Skip comparison of modification times and sizes and read all files
        read_all_files: bool,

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

    /// Exclude files which paths match this regular expression
    #[bpaf(argument::<String>("REGEX"), parse(regex), many)]
    pub exclude_path: Vec<Regex>,

    #[bpaf(external)]
    pub cmd: Cmd,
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
        let res = commandline_options().run_inner(&["--threads", "0", "update", "state"]);
        assert!(res.is_err());
    }
}
