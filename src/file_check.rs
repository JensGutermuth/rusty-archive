use crate::file_info::FileInfo;
use anyhow::{Context, Result};

use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::fmt::Debug;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A file that needs to be checked
#[derive(Debug)]
pub enum FileToCheck {
    /// not seen before
    New {
        full_path: PathBuf,
        rel_path: PathBuf,
    },

    /// previously seen with different metadata
    NeedsChecking(FileInfo),
}

/// Information about a modified file
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCheckResultModified {
    /// FileInfo of the previous state
    pub previous: FileInfo,
    /// Current information
    pub current: FileInfo,
}

/// Result of checking a file
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileCheckResult {
    /// The file was not seen before
    New(FileInfo),
    /// The file was previously seen with different metadata but the same contents
    Unmodified(FileInfo),
    /// The file was previously seen with different metadata and different contents
    Modified(FileCheckResultModified),
    /// The file was previously seen but is now missing
    Missing(FileInfo),
}

impl FileCheckResult {
    pub fn rel_path(&self) -> &Path {
        match self {
            FileCheckResult::New(fi)
            | FileCheckResult::Unmodified(fi)
            | FileCheckResult::Missing(fi) => fi.rel_path.as_path(),
            FileCheckResult::Modified(fi_mod) => fi_mod.current.rel_path.as_path(),
        }
    }
}

impl FileToCheck {
    /// Determine the current FileInfo for a file and if it has been modified.
    ///
    /// This function will always read the file completely and hash
    /// its contents.
    pub fn check(self, base_path: &Path) -> Result<FileCheckResult> {
        match self {
            FileToCheck::New {
                full_path,
                rel_path,
            } => Ok(FileCheckResult::New(
                hash_file(&full_path, rel_path)
                    .with_context(|| format!("Failed to read new file {:?}", full_path))?,
            )),
            FileToCheck::NeedsChecking(file_needs_checking) => {
                let full_path = base_path.join(file_needs_checking.rel_path.as_path());
                let file_info = hash_file(&full_path, file_needs_checking.rel_path.clone())
                    .with_context(|| {
                        format!("Failed to read potentially modified file {:?}", full_path)
                    })?;
                if file_info.sha256_digest == file_needs_checking.sha256_digest {
                    Ok(FileCheckResult::Unmodified(file_info))
                } else {
                    Ok(FileCheckResult::Modified(FileCheckResultModified {
                        previous: file_needs_checking,
                        current: file_info,
                    }))
                }
            }
        }
    }
}

/// Reads a file, hashes its contents and returns the current FileInfo.
fn hash_file(full_path: &Path, rel_path: PathBuf) -> Result<FileInfo, io::Error> {
    thread_local!(static BUF: RefCell<Vec<u8>> = RefCell::new(vec![0_u8; 4 * 1024 * 1024]));

    BUF.with_borrow_mut(|buf| {
        let mut f = File::open(full_path)?;
        let mut hasher = Sha256::new();
        let mut total_bytes_read = 0_u64;
        loop {
            match f.read(buf.as_mut_slice()) {
                Ok(0) => break,
                Ok(bytes_read) => {
                    total_bytes_read += bytes_read as u64;
                    hasher.update(&buf[..bytes_read]);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        let file_digest = hasher.finalize();
        let mtime = f.metadata()?.modified()?;
        let now = SystemTime::now();
        Ok(FileInfo {
            rel_path,
            sha256_digest: file_digest.into(),
            mtime,
            len: total_bytes_read,
            fully_read: now,
            last_seen: now,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn check_new_unmodified_and_modified_files() {
        let dir = TempDir::new().unwrap();
        let rel = PathBuf::from("sub/file.bin");
        let full = dir.path().join(&rel);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(&full, b"hello archive").unwrap();

        let expected_digest: [u8; 32] = Sha256::digest(b"hello archive").into();
        let res_new = FileToCheck::New {
            full_path: full.clone(),
            rel_path: rel.clone(),
        }
        .check(dir.path())
        .unwrap();

        let fi = match &res_new {
            FileCheckResult::New(fi) => fi.clone(),
            other => panic!("expected New, got {other:?}"),
        };
        assert_eq!(fi.rel_path, rel);
        assert_eq!(fi.sha256_digest, expected_digest);
        assert_eq!(fi.len, 13);
        assert_eq!(fi.fully_read, fi.last_seen);
        assert_eq!(res_new.rel_path(), Path::new("sub/file.bin"));

        let res_same = FileToCheck::NeedsChecking(fi.clone())
            .check(dir.path())
            .unwrap();
        assert!(matches!(res_same, FileCheckResult::Unmodified(_)));

        fs::write(&full, b"tampered archive").unwrap();
        let res_mod = FileToCheck::NeedsChecking(fi).check(dir.path()).unwrap();
        match res_mod {
            FileCheckResult::Modified(m) => {
                assert_eq!(m.previous.sha256_digest, expected_digest);
                assert_eq!(
                    m.current.sha256_digest,
                    <[u8; 32]>::from(Sha256::digest(b"tampered archive"))
                );
                assert_eq!(m.current.rel_path, rel);
            }
            other => panic!("expected Modified, got {other:?}"),
        }
    }
}
