use crate::file_info::FileInfo;
use crate::update::UpdateReport;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    format_bytes_f64(bytes as f64)
}

fn format_bytes_f64(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut val = bytes;
    let mut idx = 0;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{val:.0} {}", UNITS[idx])
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

pub fn format_throughput(bytes: u64, duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if bytes == 0 || secs <= 0.0 || !secs.is_finite() {
        return "0 B/s".to_string();
    }
    let bytes_per_sec = bytes as f64 / secs;
    if !bytes_per_sec.is_finite() {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes_f64(bytes_per_sec))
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

    pub fn write_results_for_update(
        &self,
        out: &mut impl io::Write,
        report: &UpdateReport,
    ) -> io::Result<()> {
        writeln!(
            out,
            "{} files checked in {:.1?}:",
            report.files_checked, report.elapsed
        )?;
        writeln!(
            out,
            "└ {} files read ({}, {}):",
            report.files_read,
            format_bytes(report.bytes_read),
            format_throughput(report.bytes_read, report.elapsed),
        )?;
        writeln!(out, "  └ {} new files", report.files_new)?;
        writeln!(out, "  └ {} files modified", report.files_modified)?;
        writeln!(out, "└ {} files not found:", report.files_not_found)?;
        writeln!(
            out,
            "  └ {} files found elsewhere (moved or duplicates removed)",
            report.files_moved_or_deduped,
        )?;
        writeln!(out, "  └ {} files newly missing", report.files_missing)?;
        writeln!(
            out,
            "{} files unchanged ({})",
            report.files_unchanged,
            format_bytes(report.files_unchanged_size),
        )
    }

    pub fn write_results_for_verify(
        &self,
        out: &mut impl io::Write,
        archive_file_count: u64,
        target_file_count: u64,
        duration: Duration,
    ) -> io::Result<()> {
        let r = self.get_results();
        writeln!(
            out,
            "{} files in archive, {} files in target directory:",
            archive_file_count, target_file_count
        )?;
        writeln!(
            out,
            "└ {} files read in {:.1?} ({}, {})",
            r.files_read,
            duration,
            format_bytes(r.bytes_read),
            format_throughput(r.bytes_read, duration),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_byte_formatting_handles_all_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(1536 * 1024), "1.5 MiB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.0 GiB");
        assert_eq!(format_bytes(3 * 1024_u64.pow(4)), "3.0 TiB");
    }

    #[test]
    fn throughput_formatting_never_produces_nan_or_inf() {
        assert_eq!(format_throughput(0, Duration::ZERO), "0 B/s");
        assert_eq!(format_throughput(1024, Duration::ZERO), "0 B/s");
        let rate = format_throughput(2 * 1024 * 1024, Duration::from_secs(2));
        assert_eq!(rate, "1.0 MiB/s");
        let tiny = format_throughput(100, Duration::from_nanos(1));
        assert!(!tiny.contains("NaN") && !tiny.contains("inf"), "{tiny}");
    }
}
