//! Streaming archive volumes. Publication belongs to the durable executor.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
#[cfg(not(unix))]
use std::path::PathBuf;

/// Transient progress of one archive stage. A missing total is indeterminate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ArchiveProgress {
    pub stage: &'static str,
    pub completed: u64,
    pub total: Option<u64>,
}

/// Validated compressed volume size at the configuration boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct ArchiveVolumeBytes(u64);
impl TryFrom<u64> for ArchiveVolumeBytes {
    type Error = &'static str;
    fn try_from(bytes: u64) -> Result<Self, Self::Error> {
        if !(1024 * 1024..=1024 * 1024 * 1024 * 1024).contains(&bytes) {
            return Err("archive volume size must be from 1 MiB to 1 TiB");
        }
        Ok(Self(bytes))
    }
}
impl From<ArchiveVolumeBytes> for u64 {
    fn from(value: ArchiveVolumeBytes) -> Self {
        value.0
    }
}

/// Revision-bound archive settings. None keeps all previous complete copies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveOptions {
    volume: ArchiveVolumeBytes,
    keep_previous: Option<u32>,
}
impl ArchiveOptions {
    pub fn volume_bytes(self) -> u64 {
        self.volume.0
    }
    pub fn keep_previous(self) -> Option<u32> {
        self.keep_previous
    }
    pub fn with_retention(mut self, count: Option<u32>) -> Self {
        self.keep_previous = count;
        self
    }
}
impl From<ArchiveVolumeBytes> for ArchiveOptions {
    fn from(volume: ArchiveVolumeBytes) -> Self {
        Self {
            volume,
            keep_previous: Some(0),
        }
    }
}
impl TryFrom<u64> for ArchiveOptions {
    type Error = &'static str;
    fn try_from(bytes: u64) -> Result<Self, Self::Error> {
        ArchiveVolumeBytes::try_from(bytes).map(Self::from)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    pub bytes: u64,
    pub md5: String,
}

/// A volume limit is measured after compression. The builder never needs
/// a complete unsplit archive or a complete file in memory.
pub struct VolumeWriter {
    directory: PrivateDirectory,
    limit: u64,
    current: Option<File>,
    bytes: u64,
    hash: md5::Context,
    volumes: Vec<Volume>,
    failed: bool,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Debug)]
struct AppendFailure(&'static str);
impl std::fmt::Display for AppendFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for AppendFailure {}

fn append_failure(code: &'static str) -> io::Error {
    io::Error::other(AppendFailure(code))
}

/// A safe result code; never expose an underlying I/O message or path.
pub fn append_error_code(error: &io::Error) -> &'static str {
    if let Some(failure) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<AppendFailure>())
    {
        failure.0
    } else if matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
    ) {
        "archive_input_failed"
    } else {
        "archive_write_failed"
    }
}

/// Keep the opened staging directory across volume changes. A rename,
/// symlink substitution, or mount-path change cannot redirect later writes.
pub(crate) struct PrivateDirectory {
    file: File,
    #[cfg(not(unix))]
    path: PathBuf,
}
impl PrivateDirectory {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        Ok(Self {
            file: options.open(path)?,
            #[cfg(not(unix))]
            path: path.to_owned(),
        })
    }
    pub(crate) fn create(&self, name: &str) -> io::Result<File> {
        if name.is_empty() || name.contains(['/', '\\']) || matches!(name, "." | "..") {
            return Err(invalid("invalid private file name"));
        }
        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd, FromRawFd};
            let name =
                std::ffi::CString::new(name).map_err(|_| invalid("invalid private file name"))?;
            // SAFETY: the live directory descriptor and NUL-terminated leaf
            // are valid. A returned descriptor is owned by the new File.
            let fd = unsafe {
                libc::openat(
                    self.file.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(unsafe { File::from_raw_fd(fd) })
        }
        #[cfg(not(unix))]
        {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(self.path.join(name))
        }
    }
}

impl VolumeWriter {
    /// `directory` must be a private staging directory owned by the caller.
    /// Existing names are refused, including symlinks. No file is deleted.
    pub fn new(directory: &Path, limit: u64) -> io::Result<Self> {
        if limit == 0 || !std::fs::symlink_metadata(directory)?.is_dir() {
            return Err(invalid("invalid archive staging directory or volume limit"));
        }
        Ok(Self {
            directory: PrivateDirectory::open(directory)?,
            limit,
            current: None,
            bytes: 0,
            hash: md5::Context::new(),
            volumes: Vec::new(),
            failed: false,
        })
    }

    fn name(&self) -> String {
        format!("backup.tar.gz.{:03}", self.volumes.len() + 1)
    }

    fn close_volume(&mut self) -> io::Result<()> {
        if let Some(file) = self.current.take() {
            crate::local_fs::sync_file(&file)?;
            self.volumes.push(Volume {
                name: self.name(),
                bytes: self.bytes,
                md5: format!("{:x}", self.hash.clone().compute()),
            });
            self.bytes = 0;
            self.hash = md5::Context::new();
        }
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<Vec<Volume>> {
        if self.failed {
            return Err(invalid("archive write failed"));
        }
        self.close_volume()?;
        crate::local_fs::sync_file(&self.directory.file)?;
        Ok(self.volumes)
    }

    fn write_part(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.failed {
            return Err(invalid("archive write failed"));
        }
        if data.is_empty() {
            return Ok(0);
        }
        if self.bytes == self.limit {
            self.close_volume()?;
        }
        if self.current.is_none() {
            self.current = Some(self.directory.create(&self.name())?);
        }
        let length = data
            .len()
            .min((self.limit - self.bytes).min(usize::MAX as u64) as usize);
        let written = self.current.as_mut().unwrap().write(&data[..length])?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.hash.consume(&data[..written]);
        self.bytes += written as u64;
        Ok(written)
    }
}

impl Write for VolumeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let result = self
            .write_part(data)
            .map_err(|_| append_failure("archive_write_failed"));
        self.failed |= result.is_err();
        result
    }
    fn flush(&mut self) -> io::Result<()> {
        if self.failed {
            return Err(invalid("archive write failed"));
        }
        let result = self
            .current
            .as_mut()
            .map_or(Ok(()), Write::flush)
            .map_err(|_| append_failure("archive_write_failed"));
        self.failed |= result.is_err();
        result
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveMember {
    pub kind: String,
    pub path: String,
    pub bytes: u64,
    pub md5: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveOmissionKind {
    Symlink,
    Special,
}

impl ArchiveOmissionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Symlink => "symlink",
            Self::Special => "special",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveOmissionReason {
    SymbolicLinkNotFollowed,
    SpecialFileUnsupported,
}

impl ArchiveOmissionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SymbolicLinkNotFollowed => "symbolic_link_not_followed",
            Self::SpecialFileUnsupported => "special_file_unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveOmission {
    pub path: String,
    pub kind: ArchiveOmissionKind,
    pub reason: ArchiveOmissionReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompleteArchive {
    pub format: String,
    pub volume_bytes: u64,
    pub volumes: Vec<Volume>,
    pub members: Vec<ArchiveMember>,
    #[serde(default)]
    pub omissions: Vec<ArchiveOmission>,
}

/// Deterministic TAR/GZIP with a byte-split volume stream. Restore by
/// reading the manifest's volumes in order, then GZIP and TAR. The caller
/// publishes nothing unless `finish` returns a complete manifest.
pub struct ArchiveBuilder {
    tar: tar::Builder<flate2::write::GzEncoder<VolumeWriter>>,
    volume_bytes: u64,
    names: BTreeSet<String>,
    omission_names: BTreeSet<String>,
    members: Vec<ArchiveMember>,
    omissions: Vec<ArchiveOmission>,
    failed: bool,
}

impl ArchiveBuilder {
    pub fn new(directory: &Path, volume_bytes: u64) -> io::Result<Self> {
        let volumes = VolumeWriter::new(directory, volume_bytes)?;
        let gzip = flate2::GzBuilder::new()
            .mtime(0)
            .write(volumes, flate2::Compression::fast());
        Ok(Self {
            tar: tar::Builder::new(gzip),
            volume_bytes,
            names: BTreeSet::new(),
            omission_names: BTreeSet::new(),
            members: Vec::new(),
            omissions: Vec::new(),
            failed: false,
        })
    }

    pub fn omit(
        &mut self,
        path: &str,
        kind: ArchiveOmissionKind,
        reason: ArchiveOmissionReason,
    ) -> io::Result<()> {
        if self.failed {
            return Err(invalid("archive input failed"));
        }
        let name = crate::scenario_planner::name_key(path);
        if !valid_archive_path(path)
            || self.names.contains(&name)
            || !self.omission_names.insert(name)
        {
            self.failed = true;
            return Err(invalid("invalid or ambiguous archive omission"));
        }
        self.omissions.push(ArchiveOmission {
            path: path.to_owned(),
            kind,
            reason,
        });
        Ok(())
    }

    pub fn append(
        &mut self,
        path: &str,
        bytes: u64,
        md5: &str,
        input: &mut impl Read,
    ) -> io::Result<()> {
        if self.failed {
            return Err(invalid("archive input failed"));
        }
        let result = self.append_checked(path, bytes, md5, input, false);
        self.failed |= result.is_err();
        result
    }

    pub fn append_directory(&mut self, path: &str) -> io::Result<()> {
        if self.failed {
            return Err(invalid("archive input failed"));
        }
        let result = self.append_checked(
            path,
            0,
            "d41d8cd98f00b204e9800998ecf8427e",
            &mut io::empty(),
            true,
        );
        self.failed |= result.is_err();
        result
    }

    fn append_checked(
        &mut self,
        path: &str,
        bytes: u64,
        md5: &str,
        input: &mut impl Read,
        directory: bool,
    ) -> io::Result<()> {
        let name = crate::scenario_planner::name_key(path);
        if !valid_archive_path(path)
            || md5.len() != 32
            || !md5.bytes().all(|c| c.is_ascii_hexdigit())
            || self.omission_names.contains(&name)
            || !self.names.insert(name)
        {
            return Err(invalid("invalid or ambiguous archive member"));
        }
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes);
        header.set_mode(if directory { 0o700 } else { 0o600 });
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_entry_type(if directory {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        header.set_cksum();
        let mut checked = HashReader {
            inner: input,
            hash: md5::Context::new(),
            bytes: 0,
        };
        self.tar.append_data(&mut header, path, &mut checked)?;
        let mut extra = [0u8; 1];
        if checked.read(&mut extra)? != 0
            || checked.bytes != bytes
            || format!("{:x}", checked.hash.compute()) != md5.to_ascii_lowercase()
        {
            return Err(append_failure("archive_source_changed"));
        }
        self.members.push(ArchiveMember {
            kind: if directory { "directory" } else { "file" }.into(),
            path: path.to_owned(),
            bytes,
            md5: md5.to_ascii_lowercase(),
        });
        Ok(())
    }

    pub fn finish(self) -> io::Result<CompleteArchive> {
        if self.failed {
            return Err(invalid("archive input failed"));
        }
        let volumes = self.tar.into_inner()?.finish()?.finish()?;
        Ok(CompleteArchive {
            format: "tar+gzip+split/1".to_owned(),
            volume_bytes: self.volume_bytes,
            volumes,
            members: self.members,
            omissions: self.omissions,
        })
    }
}

fn valid_archive_path(path: &str) -> bool {
    !path.contains(|c: char| c.is_control() || c == '\\')
        && !path.split('/').next().is_some_and(|p| p.contains(':'))
        && !path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
}

struct HashReader<'a, R> {
    inner: &'a mut R,
    hash: md5::Context,
    bytes: u64,
}

/// Verify bytes before the local atomic writer can publish the stream.
pub(crate) struct VerifiedReader<R> {
    inner: R,
    expected_bytes: u64,
    expected_md5: String,
    bytes: u64,
    hash: md5::Context,
}
impl<R: Read> VerifiedReader<R> {
    pub(crate) fn new(inner: R, expected_bytes: u64, expected_md5: &str) -> Self {
        Self {
            inner,
            expected_bytes,
            expected_md5: expected_md5.into(),
            bytes: 0,
            hash: md5::Context::new(),
        }
    }
}
impl<R: Read> Read for VerifiedReader<R> {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let count = self.inner.read(data)?;
        self.bytes += count as u64;
        self.hash.consume(&data[..count]);
        if self.bytes > self.expected_bytes
            || (count == 0
                && (self.bytes != self.expected_bytes
                    || format!("{:x}", self.hash.clone().compute()) != self.expected_md5))
        {
            return Err(invalid("staging content changed"));
        }
        Ok(count)
    }
}
impl<R: Read> Read for HashReader<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let count = self
            .inner
            .read(output)
            .map_err(|_| append_failure("archive_source_read_failed"))?;
        self.hash.consume(&output[..count]);
        self.bytes += count as u64;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "qadren-archive-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn join_volumes(&self, volumes: &[Volume]) -> Vec<u8> {
            let mut bytes = Vec::new();
            for volume in volumes {
                let part = std::fs::read(self.0.join(&volume.name)).unwrap();
                assert_eq!(part.len() as u64, volume.bytes);
                assert_eq!(format!("{:x}", md5::compute(&part)), volume.md5);
                bytes.extend(part);
            }
            bytes
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[ignore = "requires QADREN_TEST_ARCHIVE_ROOT on the target filesystem"]
    fn archive_volumes_finish_on_configured_filesystem() {
        let parent = std::env::var_os("QADREN_TEST_ARCHIVE_ROOT").expect("explicit test root");
        let root = Path::new(&parent).join(format!("qadren-sync-test-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let fixture = Fixture(root);
        let mut archive = ArchiveBuilder::new(&fixture.0, 32).unwrap();
        let data = b"synthetic archive filesystem flush regression";
        archive
            .append(
                "files/sample",
                data.len() as u64,
                &format!("{:x}", md5::compute(data)),
                &mut &data[..],
            )
            .unwrap();
        let result = archive.finish().unwrap();
        assert!(result.volumes.len() > 1);
        let compressed = fixture.join_volumes(&result.volumes);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(&compressed[..]));
        let mut restored = Vec::new();
        let mut entries = tar.entries().unwrap();
        entries
            .next()
            .unwrap()
            .unwrap()
            .read_to_end(&mut restored)
            .unwrap();
        assert_eq!(restored, data);
        assert!(entries.next().is_none());
        crate::archive_execution::write_private(&fixture.0.join("manifest.json"), b"{}").unwrap();
    }

    #[test]
    #[ignore = "manual CPU and energy measurement; set QADREN_ARCHIVE_BENCHMARK_MIB"]
    fn archive_compression_measurement() {
        struct PatternReader {
            block: Vec<u8>,
            offset: usize,
            remaining: u64,
        }
        impl Read for PatternReader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if self.remaining == 0 || output.is_empty() {
                    return Ok(0);
                }
                let count = output
                    .len()
                    .min(self.block.len() - self.offset)
                    .min(self.remaining as usize);
                output[..count].copy_from_slice(&self.block[self.offset..self.offset + count]);
                self.offset = (self.offset + count) % self.block.len();
                self.remaining -= count as u64;
                Ok(count)
            }
        }

        let mebibytes = std::env::var("QADREN_ARCHIVE_BENCHMARK_MIB")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(256);
        assert!((1..=4096).contains(&mebibytes));
        let mut state = 0x1234_5678_u32;
        let block = (0..1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>();
        let mut digest = md5::Context::new();
        for _ in 0..mebibytes {
            digest.consume(&block);
        }
        let bytes = mebibytes * 1024 * 1024;
        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 64 * 1024 * 1024).unwrap();
        archive
            .append(
                "files/measurement.bin",
                bytes,
                &format!("{:x}", digest.compute()),
                &mut PatternReader {
                    block,
                    offset: 0,
                    remaining: bytes,
                },
            )
            .unwrap();
        let complete = archive.finish().unwrap();
        assert_eq!(complete.members[0].bytes, bytes);
        assert!(
            complete
                .volumes
                .iter()
                .map(|volume| volume.bytes)
                .sum::<u64>()
                > 0
        );
    }

    #[cfg(unix)]
    #[test]
    fn staging_rename_does_not_redirect_later_volumes() {
        let fixture = Fixture::new();
        let root = &fixture.0;
        let staging = root.join("staging");
        let moved = root.join("moved");
        let other = root.join("other");
        std::fs::create_dir(&staging).unwrap();
        std::fs::create_dir(&other).unwrap();
        let mut writer = VolumeWriter::new(&staging, 2).unwrap();
        writer.write_all(b"ab").unwrap();
        std::fs::rename(&staging, &moved).unwrap();
        std::os::unix::fs::symlink(&other, &staging).unwrap();
        writer.write_all(b"cd").unwrap();
        writer.finish().unwrap();
        assert_eq!(
            std::fs::read(moved.join("backup.tar.gz.002")).unwrap(),
            b"cd"
        );
        assert!(std::fs::read_dir(&other).unwrap().next().is_none());
    }

    #[test]
    fn one_large_write_crosses_volumes_without_an_empty_tail() {
        let fixture = Fixture::new();
        let mut writer = VolumeWriter::new(&fixture.0, 3).unwrap();
        writer.write_all(b"abcdefghijklmno").unwrap();
        let volumes = writer.finish().unwrap();
        assert_eq!(volumes.len(), 5);
        assert!(volumes.iter().all(|v| v.bytes == 3));
        assert_eq!(fixture.join_volumes(&volumes), b"abcdefghijklmno");
    }

    #[test]
    fn short_writes_and_flush_do_not_close_a_volume() {
        let fixture = Fixture::new();
        let mut writer = VolumeWriter::new(&fixture.0, 4).unwrap();
        writer.write_all(b"a").unwrap();
        writer.flush().unwrap();
        writer.write_all(b"bcde").unwrap();
        let volumes = writer.finish().unwrap();
        assert_eq!(
            volumes.iter().map(|v| v.bytes).collect::<Vec<_>>(),
            vec![4, 1]
        );
        assert_eq!(fixture.join_volumes(&volumes), b"abcde");
    }

    #[test]
    fn append_failure_distinguishes_source_read_errors() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "private source detail",
                ))
            }
        }
        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 1024).unwrap();
        let error = archive
            .append(
                "files/image",
                1,
                &format!("{:x}", md5::compute(b"x")),
                &mut Broken,
            )
            .unwrap_err();
        assert_eq!(append_error_code(&error), "archive_source_read_failed");
    }

    #[test]
    fn append_failure_distinguishes_destination_write_errors() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("backup.tar.gz.001"), b"existing").unwrap();
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        let error = archive
            .append(
                "files/image",
                1,
                &format!("{:x}", md5::compute(b"x")),
                &mut &b"x"[..],
            )
            .unwrap_err();
        assert_eq!(append_error_code(&error), "archive_write_failed");
        assert_eq!(
            std::fs::read(fixture.0.join("backup.tar.gz.001")).unwrap(),
            b"existing"
        );
    }

    #[test]
    fn append_failure_distinguishes_invalid_member_paths() {
        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 1024).unwrap();
        let error = archive
            .append(
                "../image",
                1,
                &format!("{:x}", md5::compute(b"x")),
                &mut &b"x"[..],
            )
            .unwrap_err();
        assert_eq!(append_error_code(&error), "archive_input_failed");
    }

    #[test]
    fn append_failure_identifies_a_real_content_mismatch() {
        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 1024).unwrap();
        let error = archive
            .append(
                "files/image",
                1,
                &format!("{:x}", md5::compute(b"x")),
                &mut &b"y"[..],
            )
            .unwrap_err();
        assert_eq!(append_error_code(&error), "archive_source_changed");
    }

    #[test]
    fn existing_volume_is_never_overwritten() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("backup.tar.gz.001"), b"existing").unwrap();
        let mut writer = VolumeWriter::new(&fixture.0, 4).unwrap();
        assert!(writer.write_all(b"new").is_err());
        assert!(writer.finish().is_err());
        assert_eq!(
            std::fs::read(fixture.0.join("backup.tar.gz.001")).unwrap(),
            b"existing"
        );
    }

    #[test]
    fn archive_restores_exact_content_across_volume_boundaries() {
        let fixture = Fixture::new();
        let bytes: Vec<u8> = (0..4096).map(|i| (i * 73 + i / 256) as u8).collect();
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        archive
            .append(
                "files/example.bin",
                bytes.len() as u64,
                &format!("{:x}", md5::compute(&bytes)),
                &mut bytes.as_slice(),
            )
            .unwrap();
        let complete = archive.finish().unwrap();
        assert!(complete.volumes.len() > 1);
        assert!(complete.volumes.iter().all(|v| v.bytes <= 64));
        let joined = fixture.join_volumes(&complete.volumes);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(joined.as_slice()));
        let mut entries = tar.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_str().unwrap(), "files/example.bin");
        let mut restored = Vec::new();
        entry.read_to_end(&mut restored).unwrap();
        assert_eq!(restored, bytes);
        assert!(entries.next().is_none());
    }

    #[test]
    fn posix_colon_names_restore_without_renaming() {
        let fixture = Fixture::new();
        let name = "files/email/new/message.example:2,S";
        let bytes = b"Subject: archive test\n\nbody\n";
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        archive
            .append(
                name,
                bytes.len() as u64,
                &format!("{:x}", md5::compute(bytes)),
                &mut bytes.as_slice(),
            )
            .unwrap();
        let complete = archive.finish().unwrap();
        assert_eq!(complete.members[0].path, name);
        let joined = fixture.join_volumes(&complete.volumes);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(joined.as_slice()));
        let mut entries = tar.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_str().unwrap(), name);
        let mut restored = Vec::new();
        entry.read_to_end(&mut restored).unwrap();
        assert_eq!(restored, bytes);
        assert!(entries.next().is_none());
    }

    #[test]
    fn changed_input_cannot_produce_a_complete_archive() {
        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        assert!(archive
            .append(
                "files/example",
                4,
                &format!("{:x}", md5::compute(b"good")),
                &mut b"evil".as_slice()
            )
            .is_err());
        assert!(archive.finish().is_err());
    }

    #[test]
    fn unchanged_input_produces_identical_volumes() {
        let first = Fixture::new();
        let second = Fixture::new();
        let build = |fixture: &Fixture| {
            let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
            archive
                .append(
                    "databases/example.sql",
                    6,
                    &format!("{:x}", md5::compute(b"SELECT")),
                    &mut b"SELECT".as_slice(),
                )
                .unwrap();
            archive.finish().unwrap()
        };
        let a = build(&first);
        let b = build(&second);
        assert_eq!(a, b);
        assert_eq!(
            first.join_volumes(&a.volumes),
            second.join_volumes(&b.volumes)
        );
    }

    #[test]
    fn truncated_and_growing_inputs_are_refused() {
        for bytes in [3, 5] {
            let fixture = Fixture::new();
            let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
            assert!(archive
                .append(
                    "files/example",
                    bytes,
                    &format!("{:x}", md5::compute(b"data")),
                    &mut b"data".as_slice()
                )
                .is_err());
            assert!(archive.finish().is_err());
        }
    }

    #[test]
    fn source_read_error_keeps_archive_incomplete() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        assert!(archive
            .append(
                "files/example",
                4,
                &format!("{:x}", md5::compute(b"data")),
                &mut Broken
            )
            .is_err());
        assert!(archive.finish().is_err());
    }

    #[test]
    fn zero_limit_is_refused_and_empty_writes_create_no_volumes() {
        let fixture = Fixture::new();
        assert!(VolumeWriter::new(&fixture.0, 0).is_err());
        let mut writer = VolumeWriter::new(&fixture.0, 4).unwrap();
        assert_eq!(writer.write(b"").unwrap(), 0);
        assert!(writer.finish().unwrap().is_empty());
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 0);
    }

    #[test]
    fn long_unicode_names_round_trip() {
        let fixture = Fixture::new();
        let path = format!("files/{}/example.sql", "данные".repeat(30));
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        archive
            .append(
                &path,
                4,
                &format!("{:x}", md5::compute(b"data")),
                &mut b"data".as_slice(),
            )
            .unwrap();
        let complete = archive.finish().unwrap();
        let joined = fixture.join_volumes(&complete.volumes);
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(joined.as_slice()));
        let mut entries = tar.entries().unwrap();
        let mut entry = entries.next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap().to_str().unwrap(), path);
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"data");
    }

    #[test]
    fn unsafe_or_duplicate_paths_cannot_produce_a_complete_archive() {
        for path in [
            "../escape",
            "/absolute",
            "files/../escape",
            "files\\escape",
            "files/./alias",
            "C:/escape",
        ] {
            let fixture = Fixture::new();
            let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
            assert!(archive
                .append(path, 0, &format!("{:x}", md5::compute(b"")), &mut &b""[..])
                .is_err());
            assert!(archive.finish().is_err());
        }
        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        let hash = format!("{:x}", md5::compute(b""));
        archive.append("files/a", 0, &hash, &mut &b""[..]).unwrap();
        assert!(archive.append("files/A", 0, &hash, &mut &b""[..]).is_err());
        assert!(archive.finish().is_err());

        let fixture = Fixture::new();
        let mut archive = ArchiveBuilder::new(&fixture.0, 64).unwrap();
        archive
            .omit(
                "files/link",
                ArchiveOmissionKind::Symlink,
                ArchiveOmissionReason::SymbolicLinkNotFollowed,
            )
            .unwrap();
        assert!(archive
            .append("files/LINK", 0, &hash, &mut &b""[..])
            .is_err());
        assert!(archive.finish().is_err());
    }
}
