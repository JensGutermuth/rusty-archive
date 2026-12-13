use anyhow::{Context, Result, bail};
use std::io;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use walkdir::DirEntry;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub rel_path: PathBuf,
    pub sha256_digest: [u8; 32],
    pub mtime: SystemTime,
    pub len: u64,
    pub last_seen: SystemTime,
    pub fully_read: SystemTime,
}

fn parse_u64_digits(tok: &str, field: &str, line: &str) -> Result<u64> {
    if tok.is_empty() || !tok.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid line (couldn't parse {field}): '{line}'");
    }
    tok.parse::<u64>()
        .with_context(|| format!("invalid line (couldn't parse {field}): '{line}'"))
}

fn parse_mtime(tok: &str, line: &str) -> Result<SystemTime> {
    let (negative, unsigned) = match tok.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, tok),
    };
    let (secs_str, frac_str) = unsigned
        .split_once('.')
        .with_context(|| format!("invalid line (couldn't parse mtime): '{line}'"))?;

    let secs = parse_u64_digits(secs_str, "mtime", line)?;
    if !(1..=9).contains(&frac_str.len()) || !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid line (couldn't parse mtime fractional seconds): '{line}'");
    }
    let frac: u32 = frac_str
        .parse()
        .with_context(|| format!("invalid line (couldn't parse mtime): '{line}'"))?;
    let nanos = frac * 10_u32.pow(9 - frac_str.len() as u32);
    let dur = Duration::new(secs, nanos);

    if negative {
        UNIX_EPOCH.checked_sub(dur)
    } else {
        UNIX_EPOCH.checked_add(dur)
    }
    .with_context(|| format!("invalid line (mtime out of SystemTime range): '{line}'"))
}

fn parse_secs_timestamp(tok: &str, field: &str, line: &str) -> Result<SystemTime> {
    let (negative, unsigned) = match tok.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, tok),
    };
    let (secs_str, frac_opt) = match unsigned.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => (unsigned, None),
    };
    if let Some(frac) = frac_opt
        && (frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()))
    {
        bail!("invalid line (couldn't parse {field}): '{line}'");
    }

    let secs = parse_u64_digits(secs_str, field, line)?;
    let dur = Duration::from_secs(secs);

    if negative {
        UNIX_EPOCH.checked_sub(dur)
    } else {
        UNIX_EPOCH.checked_add(dur)
    }
    .with_context(|| format!("invalid line ({field} out of SystemTime range): '{line}'"))
}

fn epoch_offset(t: SystemTime) -> (&'static str, Duration) {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => ("", d),
        Err(e) => ("-", e.duration()),
    }
}

impl FromStr for FileInfo {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl FileInfo {
    pub fn parse(line: &str) -> Result<FileInfo> {
        let (digest_str, rest) = line
            .split_once(' ')
            .with_context(|| format!("invalid line: '{line}'"))?;
        if digest_str.len() != 64
            || !digest_str
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            bail!("invalid line (couldn't parse sha256_digest): '{line}'");
        }
        let mut sha256_digest = [0_u8; 32];
        hex::decode_to_slice(digest_str, &mut sha256_digest)
            .with_context(|| format!("invalid line (couldn't parse sha256_digest): '{line}'"))?;

        let (raw_path, meta) = rest
            .rsplit_once(" # mtime ")
            .with_context(|| format!("invalid line: '{line}'"))?;
        let path_str = raw_path.strip_prefix('/').unwrap_or(raw_path);
        if path_str.is_empty() || path_str.starts_with('/') {
            bail!("invalid line (invalid path): '{line}'");
        }

        let mut parts = meta.split(' ');
        let mtime_tok = parts
            .next()
            .with_context(|| format!("invalid line: '{line}'"))?;
        if parts.next() != Some("size") {
            bail!("invalid line: '{line}'");
        }
        let size_tok = parts
            .next()
            .with_context(|| format!("invalid line: '{line}'"))?;
        if parts.next() != Some("fully_read") {
            bail!("invalid line: '{line}'");
        }
        let fully_read_tok = parts
            .next()
            .with_context(|| format!("invalid line: '{line}'"))?;
        if parts.next() != Some("last_seen") {
            bail!("invalid line: '{line}'");
        }
        let last_seen_tok = parts
            .next()
            .with_context(|| format!("invalid line: '{line}'"))?;
        if parts.next().is_some() {
            bail!("invalid line (unexpected trailing content): '{line}'");
        }

        let mtime = parse_mtime(mtime_tok, line)?;
        let len = parse_u64_digits(size_tok, "size", line)?;
        let fully_read = parse_secs_timestamp(fully_read_tok, "fully_read", line)?;
        let last_seen = parse_secs_timestamp(last_seen_tok, "last_seen", line)?;

        Ok(FileInfo {
            rel_path: PathBuf::from(path_str),
            sha256_digest,
            mtime,
            len,
            last_seen,
            fully_read,
        })
    }

    pub fn write(&self, mut to: impl io::Write) -> io::Result<()> {
        let rel_path = self.rel_path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("path is not valid UTF-8: {:?}", self.rel_path),
            )
        })?;
        let mut sha256_hexdigest = [0_u8; 64];
        hex::encode_to_slice(self.sha256_digest, &mut sha256_hexdigest)
            .expect("32-byte digest always fits in 64-byte hex buffer");
        let sha256_hex =
            std::str::from_utf8(&sha256_hexdigest).expect("hex digest is always valid ASCII");

        let (mtime_sign, mtime_off) = epoch_offset(self.mtime);
        let (fr_sign, fr_off) = epoch_offset(self.fully_read);
        let (ls_sign, ls_off) = epoch_offset(self.last_seen);

        writeln!(
            to,
            "{sha256_hex} {rel_path} # mtime {mtime_sign}{}.{:09} size {} fully_read {fr_sign}{} last_seen {ls_sign}{}",
            mtime_off.as_secs(),
            mtime_off.subsec_nanos(),
            self.len,
            fr_off.as_secs(),
            ls_off.as_secs(),
        )
    }

    pub fn needs_reading(&self, dir_entry: &DirEntry) -> Result<bool> {
        let m = dir_entry
            .metadata()
            .with_context(|| format!("Unable to get metadata for '{:?}'", dir_entry.path()))?;
        let mtime = m
            .modified()
            .with_context(|| format!("Unable to read mtime for '{:?}'", dir_entry.path()))?;
        let len = m.len();
        Ok(self.mtime != mtime || self.len != len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_digest_hex() -> String {
        "05".repeat(32)
    }

    #[test]
    fn round_trip() -> Result<()> {
        let fi = FileInfo {
            rel_path: PathBuf::from("test/äöüß/#!,.\"§$%&()=?{[]}/something"),
            sha256_digest: [5; 32],
            mtime: SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_nanos(1653660805133248800))
                .unwrap(),
            len: 123456,
            last_seen: SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(1653660810))
                .unwrap(),
            fully_read: SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(1653660817))
                .unwrap(),
        };
        let mut line = Vec::new();
        fi.write(&mut line)?;

        let line_str = std::str::from_utf8(&line)?;
        let trimmed = line_str.strip_suffix('\n').unwrap_or(line_str);
        let fi_parsed = FileInfo::parse(trimmed)?;

        assert_eq!(fi, fi_parsed);
        assert_eq!(trimmed.parse::<FileInfo>()?, fi);

        let mut line2 = Vec::new();
        fi_parsed.write(&mut line2)?;

        assert_eq!(line, line2);

        Ok(())
    }

    #[test]
    fn pre_epoch_timestamps_round_trip() -> Result<()> {
        for dur in [
            Duration::new(0, 500_000_000),
            Duration::new(100, 123_456_789),
            Duration::new(3600, 1),
        ] {
            let fi = FileInfo {
                rel_path: PathBuf::from("vintage/photo.raw"),
                sha256_digest: [0xab; 32],
                mtime: UNIX_EPOCH.checked_sub(dur).unwrap(),
                len: 42,
                fully_read: UNIX_EPOCH.checked_sub(Duration::from_secs(10)).unwrap(),
                last_seen: UNIX_EPOCH.checked_sub(Duration::from_secs(5)).unwrap(),
            };
            let mut buf = Vec::new();
            fi.write(&mut buf)?;
            let line = std::str::from_utf8(&buf)?.trim_end_matches('\n');
            let parsed = FileInfo::parse(line)?;
            assert_eq!(parsed, fi);
        }
        Ok(())
    }

    #[test]
    fn parse_handles_fractional_digits_spaces_and_leading_slash() -> Result<()> {
        let hex = sample_digest_hex();
        let line = format!(
            "{hex} /dir with spaces/# mtime inside/file.txt # mtime 1700000000.5 size 99 fully_read 1700000001.123 last_seen 1700000002.999"
        );
        let fi = FileInfo::parse(&line)?;
        assert_eq!(
            fi.rel_path,
            PathBuf::from("dir with spaces/# mtime inside/file.txt")
        );
        assert_eq!(
            fi.mtime,
            UNIX_EPOCH + Duration::new(1_700_000_000, 500_000_000)
        );
        assert_eq!(fi.len, 99);
        assert_eq!(
            fi.fully_read,
            UNIX_EPOCH + Duration::from_secs(1_700_000_001)
        );
        assert_eq!(
            fi.last_seen,
            UNIX_EPOCH + Duration::from_secs(1_700_000_002)
        );

        let line_9 = format!("{hex} a.txt # mtime 10.000000007 size 0 fully_read 20 last_seen 30");
        let fi_9 = FileInfo::parse(&line_9)?;
        assert_eq!(fi_9.mtime, UNIX_EPOCH + Duration::new(10, 7));
        Ok(())
    }

    #[test]
    fn parse_rejects_malformed_and_overflow_inputs() {
        let hex = sample_digest_hex();
        let cases = [
            // >9 fractional digits (previously panicked with 9 - len underflow)
            format!("{hex} a.txt # mtime 10.1234567890 size 1 fully_read 2 last_seen 3"),
            // u64::MAX seconds (previously panicked on * 1_000_000_000 or SystemTime overflow)
            format!(
                "{hex} a.txt # mtime 18446744073709551615.000000000 size 1 fully_read 2 last_seen 3"
            ),
            // Leading garbage (previously ignored by unanchored regex)
            format!("garbage {hex} a.txt # mtime 10.0 size 1 fully_read 2 last_seen 3"),
            // Trailing garbage (previously ignored by unanchored regex)
            format!("{hex} a.txt # mtime 10.0 size 1 fully_read 2 last_seen 3 trailing"),
            // Trailing NUL byte
            format!("{hex} a.txt # mtime 10.0 size 1 fully_read 2 last_seen 3\0"),
            // Double leading slash
            format!("{hex} //a.txt # mtime 10.0 size 1 fully_read 2 last_seen 3"),
            // Empty path
            format!("{hex}  # mtime 10.0 size 1 fully_read 2 last_seen 3"),
            // Uppercase hex
            format!(
                "{} a.txt # mtime 10.0 size 1 fully_read 2 last_seen 3",
                "AA".repeat(32)
            ),
            // Plus sign in numeric field
            format!("{hex} a.txt # mtime +10.0 size 1 fully_read 2 last_seen 3"),
            // Wrong field keyword
            format!("{hex} a.txt # mtime 10.0 len 1 fully_read 2 last_seen 3"),
        ];

        for bad in cases {
            assert!(
                FileInfo::parse(&bad).is_err(),
                "expected error for line: {bad:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_errors_on_non_utf8_path() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let fi = FileInfo {
            rel_path: PathBuf::from(OsStr::from_bytes(b"bad/\xff/path")),
            sha256_digest: [1; 32],
            mtime: UNIX_EPOCH,
            len: 0,
            last_seen: UNIX_EPOCH,
            fully_read: UNIX_EPOCH,
        };
        let mut out = Vec::new();
        let err = fi.write(&mut out).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("not valid UTF-8"));
    }
}
