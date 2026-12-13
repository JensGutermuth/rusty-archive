use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::file_info::FileInfo;

#[derive(Default, Clone, Debug)]
pub struct Stats {
    pub bytes_read: u64,
    pub files_checked: u64,
    pub files_read: u64,
    pub files_new: u64,
    pub files_modified: u64,
    pub files_not_found: u64,
    pub files_duplicate_removed: u64,
    pub files_unchanged: u64,
    pub files_unchanged_size: u64,
}

#[derive(Default)]
struct AtomicStats {
    bytes_read: AtomicU64,
    files_checked: AtomicU64,
    files_read: AtomicU64,
    files_new: AtomicU64,
    files_modified: AtomicU64,
    files_not_found: AtomicU64,
    files_duplicate_removed: AtomicU64,
    files_unchanged: AtomicU64,
    files_unchanged_size: AtomicU64,
}

#[derive(Default, Clone)]
pub struct StatsCollector {
    stats: Arc<AtomicStats>,
}

impl StatsCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn files_checked(&self, amount: u64) {
        self.stats
            .files_checked
            .fetch_add(amount, Ordering::Relaxed);
    }

    pub fn files_not_found(&self, amount: u64) {
        self.stats
            .files_not_found
            .fetch_add(amount, Ordering::Relaxed);
    }

    pub fn file_not_found(&self) {
        self.files_not_found(1);
    }

    pub fn duplicates_removed(&self, amount: u64) {
        self.stats
            .files_duplicate_removed
            .fetch_add(amount, Ordering::Relaxed);
    }

    pub fn file_unchanged(&self, file_info: &FileInfo) {
        self.stats.files_unchanged.fetch_add(1, Ordering::Relaxed);
        self.stats
            .files_unchanged_size
            .fetch_add(file_info.len, Ordering::Relaxed);
    }

    pub fn file_read_unmodified(&self, file_info: &FileInfo) {
        self.stats.files_read.fetch_add(1, Ordering::Relaxed);
        self.stats
            .bytes_read
            .fetch_add(file_info.len, Ordering::Relaxed);
        self.stats.files_unchanged.fetch_add(1, Ordering::Relaxed);
        self.stats
            .files_unchanged_size
            .fetch_add(file_info.len, Ordering::Relaxed);
    }

    pub fn file_read_modified(&self, file_info: &FileInfo) {
        self.stats.files_read.fetch_add(1, Ordering::Relaxed);
        self.stats
            .bytes_read
            .fetch_add(file_info.len, Ordering::Relaxed);
        self.stats.files_modified.fetch_add(1, Ordering::Relaxed);
    }

    pub fn file_read_new(&self, file_info: &FileInfo) {
        self.stats.files_read.fetch_add(1, Ordering::Relaxed);
        self.stats
            .bytes_read
            .fetch_add(file_info.len, Ordering::Relaxed);
        self.stats.files_new.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_results(&self) -> Stats {
        Stats {
            bytes_read: self.stats.bytes_read.load(Ordering::Relaxed),
            files_checked: self.stats.files_checked.load(Ordering::Relaxed),
            files_read: self.stats.files_read.load(Ordering::Relaxed),
            files_new: self.stats.files_new.load(Ordering::Relaxed),
            files_modified: self.stats.files_modified.load(Ordering::Relaxed),
            files_not_found: self.stats.files_not_found.load(Ordering::Relaxed),
            files_duplicate_removed: self.stats.files_duplicate_removed.load(Ordering::Relaxed),
            files_unchanged: self.stats.files_unchanged.load(Ordering::Relaxed),
            files_unchanged_size: self.stats.files_unchanged_size.load(Ordering::Relaxed),
        }
    }

    pub fn print_results_for_update(&self, duration: Duration, newly_missing: u64) {
        let r = self.get_results();
        println!("{} files checked in {:.1?}:", r.files_checked, duration);

        println!(
            "└ {} files read ({:.1} GiB, {:.0} MiB/s):",
            r.files_read,
            (r.bytes_read as f64) / 1024.0 / 1024.0 / 1024.0,
            (r.bytes_read as f64) / 1024.0 / 1024.0 / duration.as_secs_f64(),
        );

        println!("  └ {} new files", r.files_new);
        println!("  └ {} files modified", r.files_modified);
        println!("└ {} files not found:", r.files_not_found);
        println!(
            "  └ {} files found elsewhere (moved or duplicates removed)",
            r.files_duplicate_removed,
        );
        println!("  └ {} files newly missing", newly_missing);
        println!(
            "{} files unchanged ({:.1} GiB)",
            r.files_unchanged,
            r.files_unchanged_size as f64 / 1024.0 / 1024.0 / 1024.0,
        );
    }

    pub fn print_results_for_verify(&self, duration: Duration) {
        let r = self.get_results();
        println!("{} files in archive:", r.files_checked);

        println!(
            "└ {} files read in {:.1?} ({:.1} GiB, {:.0} MiB/s)",
            r.files_read,
            duration,
            (r.bytes_read as f64) / 1024.0 / 1024.0 / 1024.0,
            (r.bytes_read as f64) / 1024.0 / 1024.0 / duration.as_secs_f64(),
        );
    }
}
