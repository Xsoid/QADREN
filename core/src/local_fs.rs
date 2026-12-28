//! Local filesystem adapter, scoped to one existing canonical directory.
//! Initial safe slice: metadata and non-overwriting atomic creation only.
//! macOS content reads can materialize the requested File Provider item.
//! They are ordinary operation work and do not require separate user consent.
use crate::capabilities::{CapabilityDeclaration, MetadataConfidence, Operations, Platform};
#[cfg(any(not(unix), test))]
use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
#[path = "local_fs_unix.rs"]
mod secure;

#[derive(Debug)]
pub enum LocalError {
    InvalidPath,
    UnsafeEntry,
    NotDirectory,
    AlreadyExists,
    /// Destination may already exist after a failed durability/cleanup step.
    /// Caller must reconcile state before any retry.
    OutcomeUnknown(io::Error),
    Io(io::Error),
}
impl From<io::Error> for LocalError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
pub type Result<T> = std::result::Result<T, LocalError>;

/// Flush a file to stable storage. On an SMB share macOS refuses the full
/// flush (`F_FULLFSYNC`) with ENOTSUP; then plain `fsync` is used, the
/// strongest flush the volume offers.
pub fn sync_file(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        secure::sync(file)
    }
    #[cfg(not(unix))]
    {
        file.sync_all()
    }
}

#[cfg(any(debug_assertions, test, feature = "ui-test-fixtures"))]
static TRASH_OVERRIDE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

/// Debug, unit-test, and UI-fixture builds only: use `directory` as the Trash
/// of every volume, so that tests never touch the real Trash of the user.
#[cfg(any(debug_assertions, test, feature = "ui-test-fixtures"))]
#[doc(hidden)]
pub fn override_trash_directory_for_tests(directory: PathBuf) {
    if let Ok(mut value) = TRASH_OVERRIDE.write() {
        *value = Some(directory);
    }
}

fn replacement_staging_path(target: &Path) -> Result<PathBuf> {
    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let leaf = target
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or(LocalError::InvalidPath)?;
    let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        ".qadren-replace-{leaf}-{}-{serial}.stage",
        std::process::id()
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    pub name: String,
    pub is_directory: bool,
    pub size: u64,
    /// Endpoint-local metadata identity. It never proves cross-endpoint
    /// content equality, but lets a Scenario compare a later local scan with
    /// its own confirmed baseline without opening file content.
    pub object_revision: Option<String>,
}

/// Identity for detecting renamed or substituted directory entries.
/// Identifiers are meaningful only within the same live filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalFileIdentity {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
}

/// Identity of the pinned Local Filesystem root. It is metadata only and is
/// durable evidence that a later reconciliation opened the same directory.
/// It does not grant access to the root or authorize a filesystem mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalRootIdentity {
    pub device: u64,
    pub inode: u64,
}

/// Metadata-only indication of local content residency.
/// NotDatalessFlagged is NOT authorization to read or a hydration guarantee.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalContentResidency {
    DatalessPlaceholder,
    NotDatalessFlagged,
    Unknown,
}

/// Metadata-only file record for a preflight inspection.
/// Identity and residency are observations, never content-read permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalContentInspection {
    pub identity: LocalFileIdentity,
    pub residency: LocalContentResidency,
    /// Modification and status-change timestamps (seconds, nanoseconds).
    /// Observational: these do not guarantee content immutability.
    pub change_stamp: (i64, i64, i64, i64),
}

/// Filesystem capacity reported by the OS for the pinned local root.
/// This is informational: other processes may consume space immediately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalStorageSpace {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// Modification time as the bits of a double of epoch seconds. iCloud Drive
/// keeps mtime as a double: a download restores the nearest nanosecond of that
/// double (observed -56..+102 ns). Both values map to the same double, so a
/// download or eviction never changes this value. A real edit does.
pub(crate) fn provider_stable_mtime(seconds: i64, nanoseconds: i64) -> u64 {
    (seconds as f64 + nanoseconds as f64 / 1e9).to_bits()
}

/// True when two object revisions identify the same version. A Local
/// revision `local:<dev>:<ino>:<mtime>` is compared without `<dev>`: macOS
/// gives an SMB share a new device number at each mount, so with `<dev>`
/// every file looked changed after a remount (found on 2026-11-15). The
/// root identity check binds the revision to its volume. Other revisions
/// must be equal.
pub fn same_object_revision(left: Option<&str>, right: Option<&str>) -> bool {
    fn without_device(revision: &str) -> Option<(&str, &str)> {
        let mut fields = revision.splitn(4, ':');
        (fields.next()? == "local").then_some(())?;
        let _device = fields.next()?;
        let inode = fields.next()?;
        let modified = fields.next()?;
        Some((inode, modified))
    }
    match (left, right) {
        (Some(left), Some(right)) => match (without_device(left), without_device(right)) {
            (Some(left), Some(right)) => left == right,
            _ => left == right,
        },
        _ => false,
    }
}

/// Exact mtime match, except for a source that the read downloaded, where the
/// provider's double representation must match.
#[cfg(unix)]
fn same_modification_time(before: (i64, i64), after: (i64, i64), materialized: bool) -> bool {
    if materialized {
        provider_stable_mtime(before.0, before.1) == provider_stable_mtime(after.0, after.1)
    } else {
        before == after
    }
}

#[cfg(unix)]
fn validate_copy_source(
    before: &std::fs::Metadata,
    after: &std::fs::Metadata,
    bytes: u64,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    // Compare the opened inode, not the source pathname. Nanosecond mtime
    // and ctime catch more same-length mutations than modified() alone.
    // This remains best-effort detection, not an immutable snapshot.
    // Reading a macOS dataless placeholder makes the OS download it. That
    // clears SF_DATALESS and changes ctime, but not the content identity.
    #[cfg(target_os = "macos")]
    let materialized = {
        use std::os::macos::fs::MetadataExt as _;
        const SF_DATALESS: u32 = 0x4000_0000;
        before.st_flags() & SF_DATALESS != 0 && after.st_flags() & SF_DATALESS == 0
    };
    #[cfg(not(target_os = "macos"))]
    let materialized = false;
    let ctime_changed =
        before.ctime() != after.ctime() || before.ctime_nsec() != after.ctime_nsec();
    if bytes != before.len()
        || before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.len() != after.len()
        || !same_modification_time(
            (before.mtime(), before.mtime_nsec()),
            (after.mtime(), after.mtime_nsec()),
            materialized,
        )
        || (ctime_changed && !materialized)
    {
        return Err(LocalError::OutcomeUnknown(io::Error::other(
            "source metadata changed during local copy",
        )));
    }
    Ok(())
}

/// Reject a short or oversized stream before the atomic writer publishes it.
struct ExactSizeReader<'a, R: io::Read> {
    inner: &'a mut R,
    remaining: u64,
}

impl<R: io::Read> io::Read for ExactSizeReader<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut extra = [0u8; 1];
            return match self.inner.read(&mut extra)? {
                0 => Ok(0),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "source exceeds declared content length",
                )),
            };
        }
        let max = usize::try_from(self.remaining).unwrap_or(usize::MAX);
        let limit = output.len().min(max);
        let read = self.inner.read(&mut output[..limit])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source is shorter than declared content length",
            ));
        }
        self.remaining -= read as u64;
        Ok(read)
    }
}

/// Validate the opened source descriptor at EOF, before the atomic
/// writer can publish its temporary output. The source remains pinned.
#[cfg(target_os = "linux")]
struct VerifiedCopyReader<'a> {
    inner: ExactSizeReader<'a, std::fs::File>,
    baseline: std::fs::Metadata,
}

#[cfg(target_os = "linux")]
impl io::Read for VerifiedCopyReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(output)?;
        if count == 0 && !output.is_empty() {
            let current = self.inner.inner.metadata()?;
            let actual = self.baseline.len();
            validate_copy_source(&self.baseline, &current, actual)
                .map_err(|_| io::Error::other("source changed before copy publication"))?;
        }
        Ok(count)
    }
}

pub struct LocalFilesystem {
    #[cfg(not(unix))]
    root: PathBuf,
    #[cfg(unix)]
    root_fd: File,
}

impl LocalFilesystem {
    /// Describe only implemented operations; successful opening establishes
    /// the local root prerequisite, not consent for any content transfer.
    pub fn capabilities(&self) -> CapabilityDeclaration {
        let _ = self;
        CapabilityDeclaration {
            supported_platforms: vec![
                #[cfg(target_os = "macos")]
                Platform::MacOS,
                #[cfg(target_os = "linux")]
                Platform::Linux,
            ],
            operations: Operations {
                list_metadata: cfg!(unix),
                read_content: cfg!(unix),
                write_content: cfg!(unix),
                streaming: cfg!(unix),
                create_directory: cfg!(unix),
                delete: cfg!(unix),
                trash: cfg!(target_os = "macos"),
                ..Operations::default()
            },
            prerequisites_verified: cfg!(unix),
            metadata_confidence: MetadataConfidence::LocallyVerified,
        }
    }
    /// Detect identical or nested local roots using pinned directory inodes.
    /// Cross-root jobs must reject overlap unless specifically designed for it.
    pub fn overlaps_root(&self, other: &Self) -> Result<bool> {
        #[cfg(unix)]
        {
            secure::roots_overlap(&self.root_fd, &other.root_fd)
        }
        #[cfg(not(unix))]
        {
            let _ = other;
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Return POSIX mode bits without reading content. This is advisory:
    /// ACLs, effective user identity and filesystem policy can still deny access.
    pub fn mode_bits(&self, path: &Path) -> Result<u32> {
        Self::relative(path)?;
        #[cfg(unix)]
        {
            secure::file_mode(&self.root_fd, path)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Query filesystem capacity without reading any file contents.
    /// This must not be interpreted as a reservation of free space.
    pub fn storage_space(&self) -> Result<LocalStorageSpace> {
        #[cfg(unix)]
        {
            let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            let status = unsafe { libc::fstatvfs(self.root_fd.as_raw_fd(), info.as_mut_ptr()) };
            if status != 0 {
                return Err(LocalError::Io(io::Error::last_os_error()));
            }
            let info = unsafe { info.assume_init() };
            let block_size = info.f_frsize as u128;
            let total = (info.f_blocks as u128).saturating_mul(block_size);
            let available = (info.f_bavail as u128).saturating_mul(block_size);
            Ok(LocalStorageSpace {
                total_bytes: u64::try_from(total).unwrap_or(u64::MAX),
                available_bytes: u64::try_from(available).unwrap_or(u64::MAX),
            })
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Enforce a conservative capacity preflight before starting a transfer.
    /// This is not a space reservation; the write path must still handle ENOSPC.
    pub fn require_free_space(&self, incoming_bytes: u64, reserve_bytes: u64) -> Result<()> {
        let required = incoming_bytes
            .checked_add(reserve_bytes)
            .ok_or(LocalError::UnsafeEntry)?;
        let space = self.storage_space()?;
        if space.available_bytes < required {
            return Err(LocalError::Io(io::Error::new(
                io::ErrorKind::StorageFull,
                "insufficient free space for requested transfer and reserve",
            )));
        }
        Ok(())
    }

    pub fn open(root: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            // Pin the requested directory immediately. Checking a pathname,
            // canonicalizing it and opening it later leaves a root-swap race.
            let root_fd = secure::root(root)?;
            if !root_fd.metadata()?.is_dir() {
                return Err(LocalError::NotDirectory);
            }
            Ok(Self { root_fd })
        }
        #[cfg(not(unix))]
        {
            let meta = fs::symlink_metadata(root)?;
            if meta.file_type().is_symlink() {
                return Err(LocalError::UnsafeEntry);
            }
            if !meta.is_dir() {
                return Err(LocalError::NotDirectory);
            }
            let canonical = fs::canonicalize(root)?;
            Ok(Self { root: canonical })
        }
    }

    /// Return the identity of this already pinned root without reading user
    /// content. A controller persists it before an effect and must require an
    /// exact match before read-only reconciliation can resolve that effect.
    pub fn root_identity(&self) -> Result<LocalRootIdentity> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = self.root_fd.metadata()?;
            if !metadata.is_dir() {
                return Err(LocalError::NotDirectory);
            }
            Ok(LocalRootIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// True when this root is on smbfs. There the root inode number follows
    /// the path name and the device number changes on each mount, so a stored
    /// root identity cannot prove the same root without other evidence.
    pub fn root_on_smb_share(&self) -> bool {
        #[cfg(unix)]
        {
            secure::inode_follows_name(&self.root_fd)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    fn relative(path: &Path) -> Result<()> {
        if path.as_os_str().is_empty() {
            return Err(LocalError::InvalidPath);
        }
        if !path.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(LocalError::InvalidPath);
        }
        Ok(())
    }

    // No symlink traversal, including intermediate components.
    #[cfg(not(unix))]
    fn checked(&self, path: &Path) -> Result<PathBuf> {
        Self::relative(path)?;
        let mut current = self.root.clone();
        for component in path.components() {
            current.push(component.as_os_str());
            match fs::symlink_metadata(&current) {
                Ok(meta) if meta.file_type().is_symlink() => return Err(LocalError::UnsafeEntry),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(LocalError::Io(err)),
            }
        }
        Ok(current)
    }

    pub fn stat(&self, path: &Path) -> Result<LocalEntry> {
        Self::relative(path)?;
        #[cfg(unix)]
        {
            secure::stat(&self.root_fd, path)
        }
        #[cfg(not(unix))]
        {
            let path = self.checked(path)?;
            let m = fs::symlink_metadata(&path)?;
            if m.file_type().is_symlink() {
                return Err(LocalError::UnsafeEntry);
            }
            Ok(LocalEntry {
                name: path.file_name().unwrap().to_string_lossy().into_owned(),
                is_directory: m.is_dir(),
                size: m.len(),
                object_revision: None,
            })
        }
    }

    /// List regular files and directories and the names of skipped symbolic
    /// links and special files. On non-Unix platforms nothing is skipped.
    pub fn list_with_skipped(&self, path: &Path) -> Result<(Vec<LocalEntry>, Vec<String>)> {
        if !path.as_os_str().is_empty() {
            Self::relative(path)?;
        }
        #[cfg(unix)]
        {
            let (mut entries, mut skipped) = secure::list_with_skipped(&self.root_fd, path)?;
            // smbfs lists names in NFD. Report them in NFC, the form that
            // QADREN and providers use; smbfs opens a name in either form.
            if secure::inode_follows_name(&self.root_fd) {
                for entry in &mut entries {
                    entry.name = secure::nfc(&entry.name);
                }
                for name in &mut skipped {
                    *name = secure::nfc(name);
                }
            }
            Ok((entries, skipped))
        }
        #[cfg(not(unix))]
        {
            self.list(path).map(|entries| (entries, Vec::new()))
        }
    }

    /// The names in one folder that start with `prefix`, without the
    /// metadata of each entry.
    pub fn names_with_prefix(&self, path: &Path, prefix: &str) -> Result<Vec<String>> {
        if !path.as_os_str().is_empty() {
            Self::relative(path)?;
        }
        #[cfg(unix)]
        {
            secure::names_with_prefix(&self.root_fd, path, prefix)
        }
        #[cfg(not(unix))]
        {
            Ok(self
                .list(path)?
                .into_iter()
                .map(|entry| entry.name)
                .filter(|name| name.starts_with(prefix))
                .collect())
        }
    }

    pub fn list(&self, path: &Path) -> Result<Vec<LocalEntry>> {
        if !path.as_os_str().is_empty() {
            Self::relative(path)?;
        }
        #[cfg(unix)]
        {
            secure::list(&self.root_fd, path)
        }
        #[cfg(not(unix))]
        {
            let dir = if path.as_os_str().is_empty() {
                self.root.clone()
            } else {
                self.checked(path)?
            };
            if !fs::symlink_metadata(&dir)?.is_dir() {
                return Err(LocalError::NotDirectory);
            }
            let mut items = Vec::new();
            for item in fs::read_dir(dir)? {
                let item = item?;
                let meta = fs::symlink_metadata(item.path())?;
                if meta.file_type().is_symlink() {
                    return Err(LocalError::UnsafeEntry);
                }
                items.push(LocalEntry {
                    name: item.file_name().to_string_lossy().into_owned(),
                    is_directory: meta.is_dir(),
                    size: meta.len(),
                    object_revision: None,
                });
            }
            items.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(items)
        }
    }

    /// Traverse a local subtree using metadata only, with a hard entry limit.
    /// Paths are relative to the adapter root. No file content is opened.
    /// A symlink or unsafe entry anywhere in the subtree fails closed.
    pub fn list_tree(
        &self,
        path: &Path,
        max_entries: usize,
    ) -> Result<Vec<(std::path::PathBuf, LocalEntry)>> {
        self.list_tree_with_skipped(path, max_entries)
            .map(|(entries, _)| entries)
    }

    /// Like `list_tree`, and also return the relative paths of symbolic links
    /// and special files that were skipped. They are never followed.
    #[allow(clippy::type_complexity)]
    pub fn list_tree_with_skipped(
        &self,
        path: &Path,
        max_entries: usize,
    ) -> Result<(
        Vec<(std::path::PathBuf, LocalEntry)>,
        Vec<std::path::PathBuf>,
    )> {
        if !path.as_os_str().is_empty() {
            Self::relative(path)?;
        }
        let mut pending = vec![(path.to_path_buf(), 0usize)];
        let mut result = Vec::new();
        let mut skipped = Vec::new();
        // An inode can be reached via more than one directory entry on some
        // filesystems. Never revisit it and accidentally scan a cycle.
        #[cfg(unix)]
        let mut visited = std::collections::HashSet::new();
        // A malicious or unexpectedly deep tree should never trigger
        // unbounded traversal work even if the entry limit is very high.
        const MAX_DIRECTORY_DEPTH: usize = 256;
        while let Some((directory, depth)) = pending.pop() {
            #[cfg(unix)]
            {
                let identity = secure::directory_identity(&self.root_fd, &directory)?;
                if !visited.insert(identity) {
                    return Err(LocalError::UnsafeEntry);
                }
            }
            let (entries, skipped_names) = self.list_with_skipped(&directory)?;
            for name in skipped_names {
                if result.len() + skipped.len() >= max_entries {
                    return Err(LocalError::UnsafeEntry);
                }
                skipped.push(directory.join(name));
            }
            for entry in entries {
                if result.len() >= max_entries {
                    return Err(LocalError::UnsafeEntry);
                }
                let relative = directory.join(&entry.name);
                Self::relative(&relative)?;
                if entry.is_directory {
                    let next_depth = depth.checked_add(1).ok_or(LocalError::UnsafeEntry)?;
                    if next_depth > MAX_DIRECTORY_DEPTH {
                        return Err(LocalError::UnsafeEntry);
                    }
                    pending.push((relative.clone(), next_depth));
                }
                result.push((relative, entry));
            }
        }
        result.sort_by(|a, b| a.0.cmp(&b.0));
        skipped.sort();
        Ok((result, skipped))
    }

    /// Stable lexical pagination over a snapshot of directory metadata.
    /// Callers must rescan if the directory changes between page requests.
    pub fn list_page(&self, path: &Path, offset: usize, limit: usize) -> Result<Vec<LocalEntry>> {
        if !path.as_os_str().is_empty() {
            Self::relative(path)?;
        }
        // Even an empty page must validate the directory and its confinement.
        // Otherwise callers can mistake a missing or unsafe path for success.
        let entries = self.list(path)?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        Ok(entries.into_iter().skip(offset).take(limit).collect())
    }

    /// Stream requested content. On macOS this can materialize the selected
    /// File Provider item. Callers must not use this to prefetch unrelated content.
    pub fn read_to_writer<W: io::Write>(&self, path: &Path, output: &mut W) -> Result<u64> {
        Self::relative(path)?;
        #[cfg(unix)]
        {
            let mut input = secure::open_content(&self.root_fd, path)?;
            #[cfg(target_os = "linux")]
            let before = input.metadata()?;
            // Streaming may have already written to the destination when it
            // fails. Never classify that as safely retryable without inspection.
            let bytes = io::copy(&mut input, output).map_err(LocalError::OutcomeUnknown)?;
            #[cfg(target_os = "linux")]
            {
                let after = input.metadata().map_err(LocalError::OutcomeUnknown)?;
                validate_copy_source(&before, &after, bytes)?;
            }
            Ok(bytes)
        }
        #[cfg(not(unix))]
        {
            let _ = output;
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Copy a local regular file to a new destination without overwriting.
    /// macOS can materialize the selected File Provider source while it is read.
    pub fn copy_file_new(&self, from: &Path, to: &Path) -> Result<u64> {
        Self::relative(from)?;
        Self::relative(to)?;
        #[cfg(unix)]
        {
            let mut source = secure::open_content(&self.root_fd, from)?;
            let before = source.metadata()?;
            let bytes = self.create_from_reader(to, &mut source)?;
            let after = source.metadata().map_err(LocalError::OutcomeUnknown)?;
            // This detects a source changing during transfer, but is not a
            // transactional snapshot: a same-size rewrite may evade metadata.
            // The destination may exist, so do not retry automatically.
            validate_copy_source(&before, &after, bytes)?;
            Ok(bytes)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Copy a regular file from this root into a different Local Filesystem
    /// root. Both roots are pinned descriptors. The destination publish is
    /// no-overwrite; a source mutation after publication becomes UNKNOWN.
    pub fn copy_file_to_new(&self, from: &Path, destination: &Self, to: &Path) -> Result<u64> {
        Self::relative(from)?;
        Self::relative(to)?;
        if self.overlaps_root(destination)? {
            return Err(LocalError::UnsafeEntry);
        }
        #[cfg(unix)]
        {
            let mut source = secure::open_content(&self.root_fd, from)?;
            let before = source.metadata()?;
            let bytes = destination.create_from_reader(to, &mut source)?;
            let after = source.metadata().map_err(LocalError::OutcomeUnknown)?;
            validate_copy_source(&before, &after, bytes)?;
            Ok(bytes)
        }
        #[cfg(not(unix))]
        {
            let _ = destination;
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Copy one regular source file to a new private staging name in the
    /// destination root, then atomically replace the existing destination.
    /// The previous version goes into the Trash when the volume has one.
    /// A staging or publish error after the content stream starts is UNKNOWN:
    /// callers must not retry or remove a possible staging artifact blindly.
    pub fn copy_file_to_replace(&self, from: &Path, destination: &Self, to: &Path) -> Result<u64> {
        Self::relative(from)?;
        Self::relative(to)?;
        if self.overlaps_root(destination)? {
            return Err(LocalError::UnsafeEntry);
        }
        if matches!(destination.stat(to), Ok(entry) if entry.is_directory) {
            return Err(LocalError::UnsafeEntry);
        }
        let staging = replacement_staging_path(to)?;
        let bytes = self.copy_file_to_new(from, destination, &staging)?;
        match destination.rename_file_replace_keeping_previous(&staging, to) {
            Ok(()) => Ok(bytes),
            Err(LocalError::OutcomeUnknown(error)) => Err(LocalError::OutcomeUnknown(error)),
            Err(error) => Err(LocalError::OutcomeUnknown(io::Error::other(format!(
                "replacement publish did not complete safely: {error:?}"
            )))),
        }
    }

    /// Write `input` to a private staging name, then atomically replace the
    /// existing regular file `to`, keeping the previous version in the Trash
    /// when the volume has one. An error before the staging file is
    /// published leaves `to` unchanged. A publish error is UNKNOWN.
    pub fn create_from_reader_to_replace<R: io::Read>(
        &self,
        to: &Path,
        input: &mut R,
    ) -> Result<u64> {
        Self::relative(to)?;
        if matches!(self.stat(to), Ok(entry) if entry.is_directory) {
            return Err(LocalError::UnsafeEntry);
        }
        let staging = replacement_staging_path(to)?;
        let bytes = self.create_from_reader(&staging, input)?;
        match self.rename_file_replace_keeping_previous(&staging, to) {
            Ok(()) => Ok(bytes),
            Err(LocalError::OutcomeUnknown(error)) => Err(LocalError::OutcomeUnknown(error)),
            Err(error) => Err(LocalError::OutcomeUnknown(io::Error::other(format!(
                "replacement publish did not complete safely: {error:?}"
            )))),
        }
    }

    /// Linux-only safe-scope copy with free-space reserve and exact-length
    /// publication. macOS stays closed to avoid File Provider hydration.
    pub fn copy_file_new_with_reserve(
        &self,
        from: &Path,
        to: &Path,
        reserve_bytes: u64,
    ) -> Result<u64> {
        Self::relative(from)?;
        Self::relative(to)?;
        #[cfg(target_os = "linux")]
        {
            let mut source = secure::open_content(&self.root_fd, from)?;
            let before = source.metadata()?;
            let bytes =
                self.create_with_space_reserve(to, &mut source, before.len(), reserve_bytes)?;
            let after = source.metadata().map_err(LocalError::OutcomeUnknown)?;
            validate_copy_source(&before, &after, bytes)?;
            Ok(bytes)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = reserve_bytes;
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Create a non-destructive copy for an anticipated move. Never deletes
    /// the source; post-publication source changes yield OutcomeUnknown.
    pub fn prepare_move_copy_new(
        &self,
        from: &Path,
        to: &Path,
        expected: LocalContentInspection,
    ) -> Result<u64> {
        Self::relative(from)?;
        Self::relative(to)?;
        #[cfg(target_os = "linux")]
        {
            if !self.revalidate_content_inspection(from, expected)? {
                return Err(LocalError::UnsafeEntry);
            }
            self.preview_move_new(from, to)?;
            // Pin the actual source inode before writing any destination.
            // Path-only revalidation cannot guarantee that open_content did
            // not race with a rename by another process.
            use std::os::unix::fs::MetadataExt;
            let mut source = secure::open_content(&self.root_fd, from)?;
            let before = source.metadata()?;
            let opened_identity = LocalFileIdentity {
                device: before.dev(),
                inode: before.ino(),
                size: before.len(),
            };
            let opened_stamp = (
                before.mtime(),
                before.mtime_nsec(),
                before.ctime(),
                before.ctime_nsec(),
            );
            if opened_identity != expected.identity
                || opened_stamp != expected.change_stamp
                || before.nlink() != 1
            {
                return Err(LocalError::UnsafeEntry);
            }
            // Reject short or growing streams before publishing the staged
            // destination; metadata after publication remains a second guard.
            let mut verified = VerifiedCopyReader {
                inner: ExactSizeReader {
                    inner: &mut source,
                    remaining: before.len(),
                },
                baseline: before.clone(),
            };
            let bytes = self.create_from_reader(to, &mut verified)?;
            let after = source.metadata().map_err(LocalError::OutcomeUnknown)?;
            validate_copy_source(&before, &after, bytes)?;
            if !self
                .revalidate_content_inspection(from, expected)
                .unwrap_or(false)
            {
                return Err(LocalError::OutcomeUnknown(io::Error::other(
                    "source changed during non-destructive move preparation",
                )));
            }
            Ok(bytes)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = expected;
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Reconcile a non-destructive prepared copy after an uncertain result.
    /// This checks names and source metadata only; it cannot prove byte equality.
    /// A true result means both entries are present with matching sizes and
    /// the source still matches its earlier observation. Neither is deleted.
    pub fn reconcile_move_copy(
        &self,
        from: &Path,
        to: &Path,
        expected: LocalContentInspection,
    ) -> Result<bool> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::AlreadyExists);
        }
        if !self.revalidate_content_inspection(from, expected)? {
            return Ok(false);
        }
        let destination = match self.file_identity(to) {
            Ok(identity) => identity,
            Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        Ok(destination.size == expected.identity.size)
    }

    /// Linux-only byte verification of a prepared, non-destructive copy.
    /// Both files are opened with no-follow from the pinned root. Returns
    /// false on content mismatch; a concurrent mutation yields an error.
    /// Does not delete or rename either path.
    pub fn verify_move_copy_bytes(
        &self,
        from: &Path,
        to: &Path,
        expected: LocalContentInspection,
    ) -> Result<bool> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::UnsafeEntry);
        }
        #[cfg(target_os = "linux")]
        {
            use std::io::Read;
            use std::os::unix::fs::MetadataExt;
            if !self.revalidate_content_inspection(from, expected)? {
                return Err(LocalError::UnsafeEntry);
            }
            let mut source = secure::open_content(&self.root_fd, from)?;
            let mut destination = secure::open_content(&self.root_fd, to)?;
            let source_before = source.metadata()?;
            let destination_before = destination.metadata()?;
            let source_signature = (
                source_before.dev(),
                source_before.ino(),
                source_before.len(),
                source_before.mtime(),
                source_before.mtime_nsec(),
                source_before.ctime(),
                source_before.ctime_nsec(),
            );
            let expected_signature = (
                expected.identity.device,
                expected.identity.inode,
                expected.identity.size,
                expected.change_stamp.0,
                expected.change_stamp.1,
                expected.change_stamp.2,
                expected.change_stamp.3,
            );
            if source_signature != expected_signature {
                return Err(LocalError::UnsafeEntry);
            }
            if destination_before.len() != source_before.len() {
                return Ok(false);
            }
            let mut left = [0u8; 65536];
            let mut right = [0u8; 65536];
            let mut equal = true;
            loop {
                let count = source.read(&mut left).map_err(LocalError::OutcomeUnknown)?;
                if count == 0 {
                    break;
                }
                destination
                    .read_exact(&mut right[..count])
                    .map_err(LocalError::OutcomeUnknown)?;
                if left[..count] != right[..count] {
                    equal = false;
                }
            }
            let source_after = source.metadata().map_err(LocalError::OutcomeUnknown)?;
            let destination_after = destination.metadata().map_err(LocalError::OutcomeUnknown)?;
            validate_copy_source(&source_before, &source_after, source_before.len())?;
            validate_copy_source(
                &destination_before,
                &destination_after,
                destination_before.len(),
            )?;
            if !self
                .revalidate_content_inspection(from, expected)
                .unwrap_or(false)
            {
                return Err(LocalError::OutcomeUnknown(io::Error::other(
                    "source pathname changed during copy verification",
                )));
            }
            Ok(equal)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = expected;
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Read-only preview for a proposed no-overwrite move. This does not
    /// authorize execution: a different process may change either entry
    /// immediately after inspection, so move_file_new stays fail-closed.
    pub fn preview_move_new(&self, from: &Path, to: &Path) -> Result<LocalEntry> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::AlreadyExists);
        }
        let source = self.stat(from)?;
        if source.is_directory {
            // Recursive directory moves need separate cycle checks.
            return Err(LocalError::UnsafeEntry);
        }
        match self.stat(to) {
            Ok(_) => Err(LocalError::AlreadyExists),
            Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => {
                // Also verify the destination parent exists and is a real
                // directory, without opening file contents.
                let parent = to.parent().ok_or(LocalError::InvalidPath)?;
                if !parent.as_os_str().is_empty() {
                    let entry = self.stat(parent)?;
                    if !entry.is_directory {
                        return Err(LocalError::NotDirectory);
                    }
                }
                #[cfg(unix)]
                {
                    let leaf = to
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or(LocalError::UnsafeEntry)?;
                    if secure::has_case_collision(&self.root_fd, parent, leaf)? {
                        return Err(LocalError::AlreadyExists);
                    }
                }
                Ok(source)
            }
            Err(error) => Err(error),
        }
    }

    /// Return the stable inode identity of a local file for reconciliation.
    /// Does not read file contents. Unix only; not an authorization to move.
    pub fn file_identity(&self, path: &Path) -> Result<LocalFileIdentity> {
        Self::relative(path)?;
        #[cfg(unix)]
        {
            secure::file_identity(&self.root_fd, path)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Query content-residency hints without opening content. macOS reports
    /// SF_DATALESS; other OSes return Unknown rather than assuming availability.
    /// Read permission remains independent of this observation.
    pub fn content_residency(&self, path: &Path) -> Result<LocalContentResidency> {
        Self::relative(path)?;
        #[cfg(target_os = "macos")]
        {
            if secure::is_dataless(&self.root_fd, path)? {
                Ok(LocalContentResidency::DatalessPlaceholder)
            } else {
                Ok(LocalContentResidency::NotDatalessFlagged)
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = self.file_identity(path)?;
            Ok(LocalContentResidency::Unknown)
        }
    }

    /// Inspect identity and residency without opening content. An inode
    /// replacement between the two queries is reported as unsafe.
    pub fn inspect_content(&self, path: &Path) -> Result<LocalContentInspection> {
        Self::relative(path)?;
        let before = self.file_identity(path)?;
        #[cfg(unix)]
        let prior_stamp = secure::file_change_stamp(&self.root_fd, path)?;
        let residency = self.content_residency(path)?;
        #[cfg(unix)]
        let change_stamp = secure::file_change_stamp(&self.root_fd, path)?;
        let after = self.file_identity(path)?;
        #[cfg(not(unix))]
        let change_stamp = (0, 0, 0, 0);
        if before != after {
            return Err(LocalError::UnsafeEntry);
        }
        #[cfg(unix)]
        if prior_stamp != change_stamp {
            return Err(LocalError::UnsafeEntry);
        }
        Ok(LocalContentInspection {
            identity: after,
            residency,
            change_stamp,
        })
    }

    /// Inspect several local files in one metadata-only batch. A failure
    /// aborts the batch instead of returning an incomplete success list.
    pub fn inspect_content_batch(&self, paths: &[&Path]) -> Result<Vec<LocalContentInspection>> {
        let mut seen_paths = std::collections::HashSet::new();
        let mut seen_inodes = std::collections::HashSet::new();
        let mut inspected = Vec::with_capacity(paths.len());
        for path in paths {
            Self::relative(path)?;
            // Reject duplicate requests even before inspecting their metadata.
            // Fold only ASCII: non-ASCII filesystem case rules are platform-
            // specific, so inode identity below remains the decisive guard.
            let folded = path.to_string_lossy().to_ascii_lowercase();
            if !seen_paths.insert(folded) {
                return Err(LocalError::AlreadyExists);
            }
            let item = self.inspect_content(path)?;
            if !seen_inodes.insert((item.identity.device, item.identity.inode)) {
                return Err(LocalError::AlreadyExists);
            }
            inspected.push(item);
        }
        Ok(inspected)
    }

    /// Recheck a previously observed file without reading its content.
    /// This is a point-in-time observation, never authorization to hydrate.
    pub fn revalidate_content_inspection(
        &self,
        path: &Path,
        expected: LocalContentInspection,
    ) -> Result<bool> {
        match self.inspect_content(path) {
            Ok(current) => Ok(current == expected),
            Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Revalidate a whole batch against earlier observations. An index
    /// corresponds to the same index in paths; mismatched lengths fail.
    /// Each item is checked again and no file content is opened.
    pub fn revalidate_content_batch(
        &self,
        paths: &[&Path],
        expected: &[LocalContentInspection],
    ) -> Result<bool> {
        if paths.len() != expected.len() {
            return Err(LocalError::InvalidPath);
        }
        // Inspect every entry even after a mismatch; failures must propagate.
        let mut all_match = true;
        for (path, previous) in paths.iter().zip(expected.iter()) {
            if !self.revalidate_content_inspection(path, *previous)? {
                all_match = false;
            }
        }
        Ok(all_match)
    }

    /// Confirm that a previewed regular-file inode is still at its original
    /// path and that the destination remains absent. This is observational:
    /// no filesystem mutation is authorized by this method.
    pub fn revalidate_move_new(
        &self,
        from: &Path,
        to: &Path,
        expected: LocalFileIdentity,
    ) -> Result<()> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::AlreadyExists);
        }
        if self.file_identity(from)? != expected {
            return Err(LocalError::UnsafeEntry);
        }
        match self.preview_move_new(from, to) {
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Atomically relocate a regular file only when the destination is absent.
    /// The operation never overwrites another entry. A concurrent source swap
    /// may still lead to OutcomeUnknown; callers MUST reconcile rather than retry.
    pub fn rename_file_new(&self, from: &Path, to: &Path) -> Result<()> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::AlreadyExists);
        }
        #[cfg(unix)]
        {
            self.preview_move_new(from, to)?;
            secure::rename_file_noreplace(&self.root_fd, from, to)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Replace the regular file `to` with the staged file `from` and keep the
    /// previous version in the system Trash of the volume (D-025). The Trash
    /// gets a hard link first, so the replace stays atomic and an interrupted
    /// replace loses nothing. A volume without hard links moves the previous
    /// version first; `to` is then absent until the rename. A volume without
    /// a Trash replaces permanently. The caller must persist an attempt first.
    pub fn rename_file_replace_keeping_previous(&self, from: &Path, to: &Path) -> Result<()> {
        Self::relative(from)?;
        Self::relative(to)?;
        #[cfg(target_os = "macos")]
        {
            if from == to {
                return Err(LocalError::AlreadyExists);
            }
            if matches!(self.stat(to), Ok(entry) if entry.is_directory) {
                return Err(LocalError::UnsafeEntry);
            }
            let Some(trash) = self.trash_directory(to)? else {
                return secure::rename_file_replace(&self.root_fd, from, to);
            };
            if secure::link_file_into_trash(&self.root_fd, to, &trash)? {
                return secure::rename_file_replace_linked(&self.root_fd, from, to);
            }
            secure::trash_file_into(&self.root_fd, to, &trash)?;
            secure::rename_file_noreplace(&self.root_fd, from, to).map_err(|error| match error {
                LocalError::OutcomeUnknown(error) => LocalError::OutcomeUnknown(error),
                error => LocalError::OutcomeUnknown(io::Error::other(format!(
                    "the destination is in the Trash, the new version was not published: {error:?}"
                ))),
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.rename_file_replace(from, to)
        }
    }

    /// Atomically replace an existing regular file with a staged regular file.
    /// The caller must persist a durable attempt and reconcile an uncertain
    /// post-effect result. This is not a no-overwrite creation primitive.
    pub fn rename_file_replace(&self, from: &Path, to: &Path) -> Result<()> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::AlreadyExists);
        }
        #[cfg(unix)]
        {
            if matches!(self.stat(to), Ok(entry) if entry.is_directory) {
                return Err(LocalError::UnsafeEntry);
            }
            secure::rename_file_replace(&self.root_fd, from, to)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Checked rename for a previously previewed source. Refuses an already
    /// stale preview, but concurrent writers may still replace the source
    /// after the check. Not exposed to automatic jobs.
    pub fn rename_file_new_checked(
        &self,
        from: &Path,
        to: &Path,
        expected: LocalFileIdentity,
    ) -> Result<()> {
        self.revalidate_move_new(from, to, expected)?;
        self.rename_file_new(from, to)
    }

    /// Recheck the source inode and destination vacancy before a proposed
    /// move. This does not authorize deletion or close the rename race.
    pub fn preview_move_identity(&self, from: &Path, to: &Path) -> Result<LocalFileIdentity> {
        self.preview_move_new(from, to)?;
        self.file_identity(from)
    }

    /// Observe the outcome of an ambiguous rename without changing files.
    /// Returns true only when the source name is missing and destination has
    /// the expected inode. This is not proof against subsequent mutations.
    pub fn reconcile_renamed_file(
        &self,
        from: &Path,
        to: &Path,
        expected: LocalFileIdentity,
    ) -> Result<bool> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::AlreadyExists);
        }
        let current = match self.file_identity(to) {
            Ok(identity) => identity,
            Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        if current != expected {
            return Ok(false);
        }
        match self.file_identity(from) {
            Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Ok(_) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Non-destructive hard-link staging for a future move. The source stays
    /// untouched; do not confuse this with a completed move or delete.
    pub fn stage_move_link_new(&self, from: &Path, to: &Path) -> Result<()> {
        Self::relative(from)?;
        Self::relative(to)?;
        if from == to {
            return Err(LocalError::AlreadyExists);
        }
        #[cfg(unix)]
        {
            let source = self.file_identity(from)?;
            let parent = to.parent().ok_or(LocalError::InvalidPath)?;
            let leaf = to
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(LocalError::UnsafeEntry)?;
            if secure::has_case_collision(&self.root_fd, parent, leaf)? {
                return Err(LocalError::AlreadyExists);
            }
            secure::link_file_new(&self.root_fd, from, to)?;
            match self.file_identity(to) {
                Ok(found) if found.device == source.device && found.inode == source.inode => Ok(()),
                _ => Err(LocalError::OutcomeUnknown(io::Error::other(
                    "staged hard link requires reconciliation",
                ))),
            }
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Inspect an ambiguous hard-link publication without changing any files.
    /// A matching inode indicates both names currently reference the same file;
    /// it does not prove a completed move or permit source deletion.
    pub fn reconcile_staged_link(
        &self,
        from: &Path,
        to: &Path,
        expected: LocalFileIdentity,
    ) -> Result<bool> {
        Self::relative(from)?;
        Self::relative(to)?;
        #[cfg(unix)]
        {
            // A missing name is a negative reconciliation result, not an
            // exceptional I/O failure. Never recreate either name here.
            let source = match self.file_identity(from) {
                Ok(identity) => identity,
                Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            };
            let staged = match self.file_identity(to) {
                Ok(identity) => identity,
                Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(false);
                }
                Err(error) => return Err(error),
            };
            Ok(source == expected && staged == expected)
        }
        #[cfg(not(unix))]
        {
            let _ = expected;
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Moving by pathname cannot guarantee source identity under concurrent mutation.
    /// Reject until an identity-preserving platform implementation is available.
    pub fn move_file_new(&self, from: &Path, to: &Path) -> Result<()> {
        Self::relative(from)?;
        Self::relative(to)?;
        Err(LocalError::UnsafeEntry)
    }

    /// Delete one regular file after an explicit operation-specific decision.
    /// The caller records a durable attempt and handles an uncertain syscall
    /// result as UNKNOWN rather than retrying the delete.
    pub fn delete_file(&self, path: &Path) -> Result<()> {
        Self::relative(path)?;
        #[cfg(unix)]
        {
            secure::delete_file(&self.root_fd, path)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    #[cfg(target_os = "macos")]
    fn trash_directory(&self, path: &Path) -> Result<Option<File>> {
        // The Trash serves the volume of the entry: a file or a folder.
        let device = match secure::file_identity(&self.root_fd, path) {
            Ok(identity) => identity.device,
            Err(LocalError::UnsafeEntry) => secure::directory_identity(&self.root_fd, path)?.0,
            Err(error) => return Err(error),
        };
        #[cfg(test)]
        if let Some(directory) = tests::TEST_TRASH.with(|value| value.borrow().clone()) {
            return secure::root(&directory).map(Some);
        }
        #[cfg(any(debug_assertions, test, feature = "ui-test-fixtures"))]
        if let Some(directory) = TRASH_OVERRIDE.read().ok().and_then(|value| value.clone()) {
            return secure::root(&directory).map(Some);
        }
        // Native macOS tests link a release build. With the test-only feature
        // they name their own Trash, so they never touch the real Trash of
        // the user. The production app never enables this feature.
        #[cfg(feature = "ui-test-fixtures")]
        if let Some(directory) = std::env::var_os("QADREN_TEST_TRASH_DIR") {
            return secure::root(Path::new(&directory)).map(Some);
        }
        // Unit tests must never use the real Trash of the user.
        #[cfg(test)]
        {
            let _ = device;
            Ok(None)
        }
        #[cfg(not(test))]
        secure::system_trash_directory(&self.root_fd, device)
    }

    /// Whether the volume of this regular file or folder has a usable system Trash.
    /// This has no effect on the file; `trash_file` checks it again.
    pub fn trash_available(&self, path: &Path) -> Result<bool> {
        Self::relative(path)?;
        #[cfg(target_os = "macos")]
        {
            Ok(self.trash_directory(path)?.is_some())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Ok(false)
        }
    }

    /// Move one checked regular file into the system Trash of its volume.
    /// Returns `Ok(false)` before any effect when this volume has no usable
    /// Trash; the caller then decides whether a permanent delete is allowed.
    pub fn trash_file(&self, path: &Path) -> Result<bool> {
        Self::relative(path)?;
        #[cfg(target_os = "macos")]
        {
            match self.trash_directory(path)? {
                Some(trash) => secure::trash_file_into(&self.root_fd, path, &trash).map(|()| true),
                None => Ok(false),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Ok(false)
        }
    }

    /// Move one checked folder with all its content into the system Trash
    /// of its volume as one entry (D-027 section 5.6b). Returns `Ok(false)`
    /// before any effect when this volume has no usable Trash.
    pub fn trash_directory_tree(&self, path: &Path) -> Result<bool> {
        Self::relative(path)?;
        #[cfg(target_os = "macos")]
        {
            match self.trash_directory(path)? {
                Some(trash) => {
                    secure::trash_directory_into(&self.root_fd, path, &trash).map(|()| true)
                }
                None => Ok(false),
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Ok(false)
        }
    }

    /// Delete one checked folder with all its content (D-027 section 5.6b).
    /// The caller records a durable attempt; a partial removal is UNKNOWN.
    pub fn delete_directory_tree(&self, path: &Path) -> Result<()> {
        Self::relative(path)?;
        #[cfg(unix)]
        {
            secure::delete_directory_tree(&self.root_fd, path)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Creates one child directory; fails closed on unsupported platforms.
    pub fn create_directory(&self, path: &Path) -> Result<()> {
        Self::relative(path)?;
        #[cfg(unix)]
        {
            secure::create_directory(&self.root_fd, path)
        }
        #[cfg(not(unix))]
        {
            Err(LocalError::UnsafeEntry)
        }
    }

    /// Create missing directories within this root, one component at a time.
    /// Existing real directories are accepted; symlinks are never followed.
    /// If any directory was created before an error, return OutcomeUnknown:
    /// the caller must inspect partial effects rather than blindly retry.
    pub fn create_directory_tree(&self, path: &Path) -> Result<usize> {
        Self::relative(path)?;
        let mut prefix = std::path::PathBuf::new();
        let mut created = 0;
        for component in path.components() {
            prefix.push(component.as_os_str());
            match self.stat(&prefix) {
                Ok(entry) if entry.is_directory => {
                    // On case-insensitive volumes stat may resolve a different
                    // spelling. Do not silently accept that alias.
                    let parent = prefix.parent().ok_or(LocalError::InvalidPath)?;
                    let expected = prefix
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or(LocalError::UnsafeEntry)?;
                    #[cfg(unix)]
                    let exact = secure::has_exact_directory(&self.root_fd, parent, expected)?;
                    #[cfg(not(unix))]
                    let exact = self.list(parent)?.iter().any(|item| item.name == expected);
                    if !exact {
                        return Err(LocalError::AlreadyExists);
                    }
                    continue;
                }
                Ok(_) => {
                    if created > 0 {
                        return Err(LocalError::OutcomeUnknown(io::Error::other(
                            "partial directory tree exists before a non-directory",
                        )));
                    }
                    return Err(LocalError::NotDirectory);
                }
                Err(LocalError::Io(ref err)) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    if created > 0 {
                        return Err(LocalError::OutcomeUnknown(io::Error::other(
                            "directory tree may be partially created",
                        )));
                    }
                    return Err(err);
                }
            }
            match self.create_directory(&prefix) {
                Ok(()) => created += 1,
                // The parent is a directory (it was checked or created just
                // now), so "not found" means that the volume refuses this
                // name, for example an SMB server with `veto files`. The
                // directories created before stay; they are empty and real.
                Err(LocalError::Io(ref err)) if err.kind() == io::ErrorKind::NotFound => {
                    return Err(LocalError::Io(io::Error::new(
                        io::ErrorKind::InvalidFilename,
                        "the destination volume refuses this name",
                    )));
                }
                // Another writer may have created this directory after stat.
                // Accept only an actual directory within the pinned root;
                // never treat an unexpected file or symlink as success.
                Err(LocalError::AlreadyExists) => {
                    let parent = prefix.parent().ok_or(LocalError::InvalidPath)?;
                    let expected = prefix
                        .file_name()
                        .and_then(|name| name.to_str())
                        .ok_or(LocalError::UnsafeEntry)?;
                    #[cfg(unix)]
                    let same_spelling =
                        secure::has_exact_directory(&self.root_fd, parent, expected)?;
                    #[cfg(not(unix))]
                    let same_spelling = self
                        .list(parent)?
                        .iter()
                        .any(|item| item.name == expected && item.is_directory);
                    if !same_spelling
                        || !matches!(self.stat(&prefix), Ok(entry) if entry.is_directory)
                    {
                        if created > 0 {
                            return Err(LocalError::OutcomeUnknown(io::Error::other(
                                "directory tree partially created after concurrent collision",
                            )));
                        }
                        return Err(LocalError::AlreadyExists);
                    }
                }
                Err(err) => {
                    if created > 0 {
                        return Err(LocalError::OutcomeUnknown(io::Error::other(
                            "directory tree may be partially created",
                        )));
                    }
                    return Err(err);
                }
            }
        }
        Ok(created)
    }

    /// Create a file only if the currently reported free space can cover the
    /// expected payload and the caller's reserve. Capacity is not reserved;
    /// the atomic writer still handles mid-transfer ENOSPC.
    pub fn create_with_space_reserve<R: io::Read>(
        &self,
        target: &Path,
        input: &mut R,
        expected_bytes: u64,
        reserve_bytes: u64,
    ) -> Result<u64> {
        Self::relative(target)?;
        self.require_free_space(expected_bytes, reserve_bytes)?;
        let mut exact = ExactSizeReader {
            inner: input,
            remaining: expected_bytes,
        };
        self.create_from_reader(target, &mut exact)
    }

    /// Conservative case-collision guard for user-visible file creation.
    /// Checks the destination directory before invoking the atomic no-overwrite
    /// writer. This does not replace the filesystem's final collision check.
    pub fn create_from_reader_case_guarded<R: io::Read>(
        &self,
        target: &Path,
        input: &mut R,
    ) -> Result<u64> {
        self.create_from_reader(target, input)
    }

    /// Create a new file through directory descriptors, without following
    /// symlinks or replacing an existing target. Unsupported platforms fail closed.
    /// Reading cloud-backed local placeholders remains prohibited until guarded.
    pub fn create_from_reader<R: io::Read>(&self, target: &Path, input: &mut R) -> Result<u64> {
        Self::relative(target)?;
        #[cfg(unix)]
        {
            // Every write entry point must reject case aliases before reading
            // data. The atomic linkat check remains authoritative for races.
            let parent = target.parent().ok_or(LocalError::InvalidPath)?;
            let leaf = target
                .file_name()
                .ok_or(LocalError::InvalidPath)?
                .to_str()
                .ok_or(LocalError::UnsafeEntry)?
                .to_lowercase();
            if secure::has_case_collision(&self.root_fd, parent, &leaf)? {
                return Err(LocalError::AlreadyExists);
            }
        }
        #[cfg(unix)]
        {
            let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            secure::create(&self.root_fd, target, input, serial)
        }
        #[cfg(not(unix))]
        {
            let _ = (target, input);
            Err(LocalError::UnsafeEntry)
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    // Unit tests must never move files into the real Trash of the user.
    #[cfg(target_os = "macos")]
    thread_local! {
        pub(crate) static TEST_TRASH: std::cell::RefCell<Option<std::path::PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    use super::*;
    use std::io::{Cursor, Read};

    fn sandbox() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        // macOS commonly exposes /var as a symlink to /private/var.
        // Exercise confinement using a physical sandbox root, not that alias.
        let temp_root = fs::canonicalize(std::env::temp_dir()).unwrap();
        let p = temp_root.join(format!(
            "qadren-local-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&p).unwrap();
        p
    }

    // macOS rejects invalid UTF-8 path bytes with EILSEQ before listing.
    #[cfg(target_os = "linux")]
    #[test]
    fn lossy_name_collisions_fail_instead_of_conflating_distinct_files() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let root = sandbox();
        let first = OsStr::from_bytes(b"invalid-\xff");
        let second = OsStr::from_bytes(b"invalid-\xfe");
        fs::write(root.join(first), b"one").unwrap();
        fs::write(root.join(second), b"two").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.list(Path::new("")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(matches!(
            adapter.list_page(Path::new(""), 0, 10),
            Err(LocalError::UnsafeEntry)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn local_capabilities_advertise_confirmed_delete_only_on_unix() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let capabilities = adapter.capabilities();
        assert!(capabilities.operations.list_metadata);
        assert!(!capabilities.operations.rename);
        assert_eq!(capabilities.operations.delete, cfg!(unix));
        assert_eq!(capabilities.operations.read_content, cfg!(unix));
        assert_eq!(capabilities.operations.write_content, cfg!(unix));
        assert_eq!(capabilities.operations.create_directory, cfg!(unix));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zero_limit_pagination_does_not_bypass_path_validation() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.list_page(Path::new("../escape"), 0, 0),
            Err(LocalError::InvalidPath)
        ));
        assert!(matches!(
            adapter.list_page(Path::new("/absolute"), 0, 0),
            Err(LocalError::InvalidPath)
        ));
        assert!(adapter.list_page(Path::new(""), 0, 0).unwrap().is_empty());
        assert!(adapter.list_page(Path::new("missing"), 0, 0).is_err());
        fs::write(root.join("file.txt"), b"file").unwrap();
        assert!(adapter.list_page(Path::new("file.txt"), 0, 0).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("file.txt", root.join("alias")).unwrap();
            assert!(adapter.list_page(Path::new("alias"), 0, 0).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unverified_move_is_rejected_without_changes() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        fs::write(root.join("from.txt"), b"data").unwrap();
        fs::write(root.join("occupied.txt"), b"existing").unwrap();
        assert!(matches!(
            adapter.move_file_new(Path::new("from.txt"), Path::new("occupied.txt")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(matches!(
            adapter.move_file_new(Path::new("from.txt"), Path::new("to.txt")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(root.join("from.txt").exists());
        assert!(!root.join("to.txt").exists());
        assert_eq!(fs::read(root.join("occupied.txt")).unwrap(), b"existing");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn root_listing_uses_pinned_directory_and_stable_pagination() {
        let root = sandbox();
        fs::write(root.join("z.txt"), b"last").unwrap();
        fs::write(root.join("a.txt"), b"first").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let entries = adapter.list(Path::new("")).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[1].name, "z.txt");
        assert_eq!(
            adapter.list_page(Path::new(""), 1, 1).unwrap(),
            vec![entries[1].clone()]
        );
        assert!(matches!(
            adapter.stat(Path::new("")),
            Err(LocalError::InvalidPath)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn metadata_rejects_symlinks_without_opening_contents() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        fs::create_dir(root.join("entries")).unwrap();
        fs::write(root.join("entries").join("file"), b"metadata").unwrap();
        symlink("file", root.join("entries").join("alias")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stat(Path::new("entries/alias")),
            Err(LocalError::UnsafeEntry)
        ));
        // A listing skips the link and reports it; stat still refuses it.
        let (entries, skipped) = adapter.list_with_skipped(Path::new("entries")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(skipped, vec!["alias".to_owned()]);
        fs::remove_file(root.join("entries").join("alias")).unwrap();
        let entries = adapter.list(Path::new("entries")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].size, 8);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_swap_after_publish_preserves_foreign_file() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let serial = 940004;
        let staging = root.join(format!(".qadren-{}-{serial}.tmp", std::process::id()));
        let moved = root.join("original-staging");
        let result = secure::create_with_post_link_check(
            &adapter.root_fd,
            Path::new("published.bin"),
            &mut Cursor::new(b"original"),
            serial,
            || {
                fs::rename(&staging, &moved)?;
                fs::write(&staging, b"foreign")
            },
        );
        assert!(matches!(result, Err(LocalError::OutcomeUnknown(_))));
        assert_eq!(fs::read(root.join("published.bin")).unwrap(), b"original");
        assert_eq!(fs::read(staging).unwrap(), b"foreign");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn destination_swap_after_publish_preserves_foreign_file() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let serial = 940005;
        let destination = root.join("published.bin");
        let displaced = root.join("displaced-published.bin");
        let result = secure::create_with_post_link_check(
            &adapter.root_fd,
            Path::new("published.bin"),
            &mut Cursor::new(b"original"),
            serial,
            || {
                fs::rename(&destination, &displaced)?;
                fs::write(&destination, b"foreign")
            },
        );
        assert!(matches!(result, Err(LocalError::OutcomeUnknown(_))));
        assert_eq!(fs::read(&destination).unwrap(), b"foreign");
        assert_eq!(fs::read(&displaced).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_hardlink_injected_during_stream_blocks_publication() {
        struct HardlinkReader {
            staging: PathBuf,
            alias: PathBuf,
            done: bool,
        }
        impl io::Read for HardlinkReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.done {
                    return Ok(0);
                }
                self.done = true;
                fs::hard_link(&self.staging, &self.alias)?;
                buf[0] = b'x';
                Ok(1)
            }
        }
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let serial = 940006;
        let staging = root.join(format!(".qadren-{}-{serial}.tmp", std::process::id()));
        let alias = root.join("foreign-hardlink");
        let result = secure::create_with_post_link_check(
            &adapter.root_fd,
            Path::new("destination.bin"),
            &mut HardlinkReader {
                staging: staging.clone(),
                alias: alias.clone(),
                done: false,
            },
            serial,
            || Ok(()),
        );
        assert!(matches!(result, Err(LocalError::UnsafeEntry)));
        assert!(!root.join("destination.bin").exists());
        assert_eq!(fs::read(&alias).unwrap(), b"x");
        assert_eq!(fs::read(&staging).unwrap(), b"x");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_name_replacement_is_rejected_without_publishing() {
        struct SwapReader {
            root: PathBuf,
            serial: u64,
            done: bool,
        }
        impl io::Read for SwapReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.done {
                    return Ok(0);
                }
                self.done = true;
                let temporary = self.root.join(format!(
                    ".qadren-{}-{}.tmp",
                    std::process::id(),
                    self.serial
                ));
                fs::rename(&temporary, self.root.join("moved-staging")).unwrap();
                fs::write(&temporary, b"foreign contents").unwrap();
                buf[0] = b'x';
                Ok(1)
            }
        }
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let serial = 940003;
        let mut reader = SwapReader {
            root: root.clone(),
            serial,
            done: false,
        };
        assert!(matches!(
            secure::create_with_post_link_check(
                &adapter.root_fd,
                Path::new("destination"),
                &mut reader,
                serial,
                || Ok(())
            ),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("destination").exists());
        assert_eq!(
            fs::read(root.join(format!(".qadren-{}-{serial}.tmp", std::process::id()))).unwrap(),
            b"foreign contents"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_creates_of_same_target_never_overwrite() {
        use std::sync::{Arc, Barrier};
        let root = sandbox();
        let adapter = Arc::new(LocalFilesystem::open(&root).unwrap());
        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = [b"first".as_slice(), b"second".as_slice()]
            .into_iter()
            .map(|payload| {
                let adapter = Arc::clone(&adapter);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    adapter.create_from_reader(Path::new("shared.bin"), &mut Cursor::new(payload))
                })
            })
            .collect();
        barrier.wait();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|r| matches!(r, Err(LocalError::AlreadyExists)))
                .count(),
            1
        );
        let bytes = fs::read(root.join("shared.bin")).unwrap();
        assert!(bytes == b"first" || bytes == b"second");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn filesystem_root_remains_pinned_after_path_is_replaced() {
        let parent = sandbox();
        let original = parent.join("original");
        let moved = parent.join("moved");
        fs::create_dir(&original).unwrap();
        fs::write(original.join("original.txt"), b"first").unwrap();
        let adapter = LocalFilesystem::open(&original).unwrap();
        fs::rename(&original, &moved).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("replacement.txt"), b"second").unwrap();
        let entries = adapter.list(Path::new("")).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "original.txt");
        adapter
            .create_from_reader(Path::new("created.txt"), &mut Cursor::new(b"pinned"))
            .unwrap();
        assert_eq!(fs::read(moved.join("created.txt")).unwrap(), b"pinned");
        assert!(!original.join("created.txt").exists());
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn intermediate_symlink_in_root_path_is_rejected() {
        use std::os::unix::fs::symlink;
        let parent = sandbox();
        let actual = parent.join("actual");
        fs::create_dir(&actual).unwrap();
        fs::create_dir(actual.join("nested")).unwrap();
        symlink("actual", parent.join("alias")).unwrap();
        assert!(LocalFilesystem::open(&actual.join("nested")).is_ok());
        assert!(matches!(
            LocalFilesystem::open(&parent.join("alias").join("nested")),
            Err(LocalError::UnsafeEntry)
        ));
        fs::remove_dir_all(parent).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlink_root_is_rejected_before_any_content_access() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        let parent = sandbox();
        let alias = parent.join("linked-root");
        symlink(&root, &alias).unwrap();
        assert!(matches!(
            LocalFilesystem::open(&alias),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(LocalFilesystem::open(&root).is_ok());
        fs::remove_dir_all(parent).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn temporary_name_collision_does_not_modify_existing_file() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let serial = 730001_u64;
        let temp = root.join(format!(".qadren-{}-{serial}.tmp", std::process::id()));
        fs::write(&temp, b"another operation").unwrap();
        let result = secure::create_with_post_link_check(
            &adapter.root_fd,
            Path::new("destination.bin"),
            &mut Cursor::new(b"replacement"),
            serial,
            || Ok(()),
        );
        assert!(matches!(
            result,
            Err(LocalError::AlreadyExists) | Err(LocalError::Io(_))
        ));
        assert_eq!(fs::read(&temp).unwrap(), b"another operation");
        assert!(!root.join("destination.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mkdir_after_creation_failure_is_unknown_and_preserves_directory() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = secure::create_directory_with_post_mkdir_check(
            &adapter.root_fd,
            Path::new("created-before-failure"),
            || Err(io::Error::other("simulated durability failure")),
        );
        assert!(matches!(result, Err(LocalError::OutcomeUnknown(_))));
        assert!(root.join("created-before-failure").is_dir());
        assert!(matches!(
            adapter.create_directory(Path::new("created-before-failure")),
            Err(LocalError::AlreadyExists)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mkdir_existing_directory_is_not_treated_as_new_success() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        adapter.create_directory(Path::new("new-folder")).unwrap();
        assert!(matches!(
            adapter.create_directory(Path::new("new-folder")),
            Err(LocalError::AlreadyExists)
        ));
        assert!(root.join("new-folder").is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn disk_full_during_stream_stays_before_publication() {
        struct DiskFullAfterFirstChunk(bool);
        impl io::Read for DiskFullAfterFirstChunk {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::from_raw_os_error(libc::ENOSPC));
                }
                self.0 = true;
                buf[0] = b'a';
                Ok(1)
            }
        }
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = adapter.create_from_reader(
            Path::new("disk-full.bin"),
            &mut DiskFullAfterFirstChunk(false),
        );
        assert!(matches!(
            result,
            Err(LocalError::Io(ref e)) if e.raw_os_error() == Some(libc::ENOSPC)
        ));
        assert!(!root.join("disk-full.bin").exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn post_publication_failure_is_unknown_and_requires_reconciliation() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = secure::create_with_post_link_check(
            &adapter.root_fd,
            Path::new("published.txt"),
            &mut Cursor::new(b"committed"),
            9001,
            || Err(io::Error::other("simulated sync failure after link")),
        );
        assert!(matches!(result, Err(LocalError::OutcomeUnknown(_))));
        assert_eq!(fs::read(root.join("published.txt")).unwrap(), b"committed");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert!(matches!(
            adapter.create_from_reader(Path::new("published.txt"), &mut Cursor::new(b"retry")),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("published.txt")).unwrap(), b"committed");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_partial_stream_removes_temp_and_never_publishes_target() {
        struct PartialThenFailure(bool);
        impl io::Read for PartialThenFailure {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::other("injected interrupted stream"));
                }
                self.0 = true;
                buf[..4].copy_from_slice(b"part");
                Ok(4)
            }
        }
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = adapter
            .create_from_reader(Path::new("interrupted.bin"), &mut PartialThenFailure(false));
        assert!(result.is_err());
        assert!(!root.join("interrupted.bin").exists());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn streaming_large_file_and_retry_preserve_committed_contents() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let length = 8 * 1024 * 1024_u64 + 19;
        let bytes = adapter
            .create_from_reader(Path::new("large.bin"), &mut io::repeat(0x5a).take(length))
            .unwrap();
        assert_eq!(bytes, length);
        assert_eq!(adapter.stat(Path::new("large.bin")).unwrap().size, length);
        assert!(matches!(
            adapter.create_from_reader(Path::new("large.bin"), &mut Cursor::new(b"replacement"),),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::metadata(root.join("large.bin")).unwrap().len(), length);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn changed_copy_source_requires_reconciliation() {
        let root = sandbox();
        let source = root.join("mutable.bin");
        fs::write(&source, b"old").unwrap();
        let before = fs::metadata(&source).unwrap();
        fs::write(&source, b"new and longer").unwrap();
        let after = fs::metadata(&source).unwrap();
        assert!(matches!(
            validate_copy_source(&before, &after, 3),
            Err(LocalError::OutcomeUnknown(_))
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn copy_source_verification_rejects_truncated_transfer() {
        let root = sandbox();
        let source = root.join("stable.bin");
        fs::write(&source, b"stable-data").unwrap();
        let metadata = fs::metadata(&source).unwrap();
        assert!(validate_copy_source(&metadata, &metadata, 11).is_ok());
        assert!(matches!(
            validate_copy_source(&metadata, &metadata, 4),
            Err(LocalError::OutcomeUnknown(_))
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_rejects_unsafe_sources_and_destination_paths() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.copy_file_new(Path::new("../source.bin"), Path::new("escaped.bin"),),
            Err(LocalError::InvalidPath)
        ));
        assert!(matches!(
            adapter.copy_file_new(Path::new("source.bin"), Path::new("../escaped.bin"),),
            Err(LocalError::InvalidPath)
        ));
        assert!(!root.join("escaped.bin").exists());
        assert!(matches!(
            adapter.copy_file_new(Path::new("missing.bin"), Path::new("missing-copy.bin"),),
            Err(LocalError::Io(_)) | Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("missing-copy.bin").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink("source.bin", root.join("source-link")).unwrap();
            assert!(matches!(
                adapter.copy_file_new(Path::new("source-link"), Path::new("linked-copy.bin"),),
                Err(LocalError::Io(_)) | Err(LocalError::UnsafeEntry)
            ));
            assert!(!root.join("linked-copy.bin").exists());
        }
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_stream_reports_unknown_on_source_mutation() {
        struct MutatingWriter {
            source: PathBuf,
            bytes: Vec<u8>,
            changed: bool,
        }
        impl io::Write for MutatingWriter {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                if !self.changed {
                    self.changed = true;
                    fs::write(&self.source, b"changed and longer")?;
                }
                self.bytes.extend_from_slice(buffer);
                Ok(buffer.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let root = sandbox();
        let source = root.join("source.bin");
        fs::write(&source, b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let mut output = MutatingWriter {
            source: source.clone(),
            bytes: Vec::new(),
            changed: false,
        };
        assert!(matches!(
            adapter.read_to_writer(Path::new("source.bin"), &mut output,),
            Err(LocalError::OutcomeUnknown(_))
        ));
        assert!(output.changed);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reserved_creation_rejects_mismatched_length_before_publish() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        for (name, source, length) in [
            ("short.bin", b"abc".as_slice(), 4),
            ("long.bin", b"abc".as_slice(), 2),
        ] {
            let result = adapter.create_with_space_reserve(
                Path::new(name),
                &mut io::Cursor::new(source),
                length,
                0,
            );
            assert!(matches!(result, Err(LocalError::Io(_))));
            assert!(!root.join(name).exists());
        }
        let result = adapter.create_with_space_reserve(
            Path::new("exact.bin"),
            &mut io::Cursor::new(b"abc"),
            3,
            0,
        );
        assert_eq!(result.unwrap(), 3);
        assert_eq!(fs::read(root.join("exact.bin")).unwrap(), b"abc");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn reserved_creation_rejects_before_reading_or_publishing() {
        struct PanicReader;
        impl io::Read for PanicReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("reader must not be called when capacity check fails")
            }
        }
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = adapter.create_with_space_reserve(
            Path::new("must-not-exist"),
            &mut PanicReader,
            u64::MAX,
            1,
        );
        assert!(matches!(result, Err(LocalError::UnsafeEntry)));
        assert!(!root.join("must-not-exist").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn capacity_preflight_rejects_unfulfillable_transfer() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(adapter.require_free_space(0, 0).is_ok());
        assert!(matches!(
            adapter.require_free_space(u64::MAX, 1),
            Err(LocalError::UnsafeEntry)
        ));
        // Capacity is an advisory live OS observation. Do not compare a value
        // sampled before this call with a later statvfs result: concurrent
        // allocations can legitimately make that assertion flaky.
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn storage_space_is_metadata_only_and_uses_open_root() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let space = adapter.storage_space().unwrap();
        assert!(space.total_bytes > 0);
        assert!(space.available_bytes <= space.total_bytes);
        fs::remove_dir_all(root).unwrap();
        // The pinned descriptor remains valid even after the directory
        // pathname disappears; capacity inspection never opens content.
        let pinned = adapter.storage_space().unwrap();
        assert!(pinned.total_bytes > 0);
    }

    #[cfg(unix)]
    #[test]
    fn directory_tree_creates_missing_parents_without_replacing_entries() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert_eq!(
            adapter
                .create_directory_tree(Path::new("one/two/three"))
                .unwrap(),
            3
        );
        assert!(root.join("one/two/three").is_dir());
        assert_eq!(
            adapter
                .create_directory_tree(Path::new("one/two/three"))
                .unwrap(),
            0
        );
        fs::write(root.join("one/file"), b"protected").unwrap();
        assert!(matches!(
            adapter.create_directory_tree(Path::new("one/file/child")),
            Err(LocalError::NotDirectory) | Err(LocalError::UnsafeEntry)
        ));
        assert_eq!(fs::read(root.join("one/file")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_tree_rejects_symlink_and_preserves_external_directory() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        let external = sandbox();
        symlink(&external, root.join("redirect")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.create_directory_tree(Path::new("redirect/subdirectory")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!external.join("subdirectory").exists());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(external).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_tree_partial_failure_is_unknown_without_rollback() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let too_long = "x".repeat(300);
        let target = format!("first/{too_long}");
        assert!(matches!(
            adapter.create_directory_tree(Path::new(&target)),
            Err(LocalError::OutcomeUnknown(_))
        ));
        assert!(root.join("first").is_dir());
        assert!(matches!(
            adapter.create_directory_tree(Path::new("../escape")),
            Err(LocalError::InvalidPath)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn failed_streaming_read_is_unknown_after_partial_output() {
        struct PartialWriter {
            accepted: usize,
        }
        impl io::Write for PartialWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.accepted > 0 {
                    return Err(io::Error::other("downstream failed"));
                }
                self.accepted += 1;
                Ok(bytes.len().min(1))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let root = sandbox();
        fs::write(root.join("source.bin"), b"multiple bytes").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let mut writer = PartialWriter { accepted: 0 };
        assert!(matches!(
            adapter.read_to_writer(Path::new("source.bin"), &mut writer,),
            Err(LocalError::OutcomeUnknown(_))
        ));
        assert_eq!(writer.accepted, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reserved_copy_keeps_existing_destination_and_mac_content_closed() {
        let root = sandbox();
        fs::write(root.join("origin.bin"), b"original").unwrap();
        fs::write(root.join("occupied.bin"), b"preserved").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let initial = adapter.copy_file_new_with_reserve(
            Path::new("origin.bin"),
            Path::new("untouched.bin"),
            0,
        );
        #[cfg(target_os = "linux")]
        assert!(matches!(initial, Ok(8)));
        #[cfg(not(target_os = "linux"))]
        assert!(matches!(initial, Err(LocalError::UnsafeEntry)));
        let result = adapter.copy_file_new_with_reserve(
            Path::new("origin.bin"),
            Path::new("occupied.bin"),
            0,
        );
        #[cfg(target_os = "linux")]
        assert!(matches!(result, Err(LocalError::AlreadyExists)));
        #[cfg(not(target_os = "linux"))]
        assert!(matches!(result, Err(LocalError::UnsafeEntry)));
        assert_eq!(fs::read(root.join("occupied.bin")).unwrap(), b"preserved");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn file_identity_tracks_inode_without_reading_content() {
        let root = sandbox();
        fs::write(root.join("first.bin"), b"source").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let before = adapter.file_identity(Path::new("first.bin")).unwrap();
        assert_eq!(before.size, 6);
        fs::rename(root.join("first.bin"), root.join("second.bin")).unwrap();
        let after = adapter.file_identity(Path::new("second.bin")).unwrap();
        assert_eq!(before, after);
        assert!(matches!(
            adapter.file_identity(Path::new("../outside")),
            Err(LocalError::InvalidPath)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn move_revalidation_detects_replaced_source_without_mutation() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let expected = adapter.file_identity(Path::new("source.bin")).unwrap();
        assert!(adapter
            .revalidate_move_new(Path::new("source.bin"), Path::new("target.bin"), expected,)
            .is_ok());
        fs::rename(root.join("source.bin"), root.join("old.bin")).unwrap();
        fs::write(root.join("source.bin"), b"replacement").unwrap();
        assert!(matches!(
            adapter
                .revalidate_move_new(Path::new("source.bin"), Path::new("target.bin"), expected,),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("target.bin").exists());
        assert_eq!(fs::read(root.join("old.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn invalid_utf8_filename_is_never_silently_replaced() {
        use std::os::unix::ffi::OsStrExt;

        let root = sandbox();
        let invalid = std::ffi::OsStr::from_bytes(b"bad-\xff");
        if let Err(error) = fs::write(root.join(invalid), b"protected") {
            // APFS/macOS rejects malformed UTF-8 names before QADREN can
            // inspect them; Linux filesystems may permit such raw bytes.
            if cfg!(target_os = "macos") && error.raw_os_error() == Some(92) {
                fs::remove_dir_all(root).unwrap();
                return;
            }
            panic!("failed to prepare invalid UTF-8 filename: {error}");
        }
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.list(Path::new("")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(matches!(
            adapter.stat(Path::new(invalid)),
            Err(LocalError::UnsafeEntry)
        ));
        assert_eq!(fs::read(root.join(invalid)).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directory_identity_is_stable_for_opened_directory() {
        let root = sandbox();
        fs::create_dir(root.join("nested")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let before = secure::directory_identity(&adapter.root_fd, Path::new("nested")).unwrap();
        fs::rename(root.join("nested"), root.join("renamed")).unwrap();
        let after = secure::directory_identity(&adapter.root_fd, Path::new("renamed")).unwrap();
        assert_eq!(before, after);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn list_tree_skips_links_and_special_files_and_reports_them() {
        let root = sandbox();
        fs::create_dir(root.join("nested")).unwrap();
        fs::write(root.join("nested/file.txt"), b"data").unwrap();
        // Owner decision 2026-10-23: skip links and special files, never
        // follow them, and disclose them instead of rejecting the folder.
        std::os::unix::fs::symlink("../nested/file.txt", root.join("nested/alias")).unwrap();
        std::os::unix::fs::symlink("/", root.join("outside-dir")).unwrap();
        std::os::unix::net::UnixListener::bind(root.join("nested/socket")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let (entries, skipped) = adapter.list_tree_with_skipped(Path::new(""), 100).unwrap();
        let names = entries
            .iter()
            .map(|(path, _)| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["nested", "nested/file.txt"]);
        assert_eq!(
            skipped,
            vec![
                std::path::PathBuf::from("nested/alias"),
                std::path::PathBuf::from("nested/socket"),
                std::path::PathBuf::from("outside-dir"),
            ]
        );
        assert_eq!(adapter.list_tree(Path::new(""), 100).unwrap().len(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn list_tree_is_metadata_only_bounded_and_nested() {
        let root = sandbox();
        fs::create_dir(root.join("nested")).unwrap();
        fs::create_dir(root.join("nested/deep")).unwrap();
        fs::write(root.join("nested/deep/file.txt"), b"payload").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let tree = adapter.list_tree(Path::new(""), 3).unwrap();
        let paths: Vec<_> = tree.iter().map(|(path, _)| path.as_path()).collect();
        assert_eq!(
            paths,
            vec![
                Path::new("nested"),
                Path::new("nested/deep"),
                Path::new("nested/deep/file.txt"),
            ]
        );
        assert!(matches!(
            adapter.list_tree(Path::new(""), 2),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(matches!(
            adapter.list_tree(Path::new("../outside"), 100),
            Err(LocalError::InvalidPath)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn occupied_destination_is_rejected_before_streaming() {
        struct PanicReader;
        impl io::Read for PanicReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("existing destination must reject before reading")
            }
        }
        let root = sandbox();
        fs::write(root.join("occupied.bin"), b"protected").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.create_from_reader(Path::new("occupied.bin"), &mut PanicReader),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("occupied.bin")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_revalidation_detects_replacement_and_missing_file() {
        let root = sandbox();
        fs::write(root.join("item.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let path = Path::new("item.bin");
        let observed = adapter.inspect_content(path).unwrap();
        assert!(adapter
            .revalidate_content_inspection(path, observed)
            .unwrap());
        fs::rename(root.join("item.bin"), root.join("retained.bin")).unwrap();
        fs::write(root.join("item.bin"), b"new").unwrap();
        assert!(!adapter
            .revalidate_content_inspection(path, observed)
            .unwrap());
        fs::remove_file(root.join("item.bin")).unwrap();
        assert!(!adapter
            .revalidate_content_inspection(path, observed)
            .unwrap());
        assert_eq!(fs::read(root.join("retained.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_revalidation_detects_stale_entry_and_length_error() {
        let root = sandbox();
        fs::write(root.join("one.bin"), b"one").unwrap();
        fs::write(root.join("two.bin"), b"two").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let paths = [Path::new("one.bin"), Path::new("two.bin")];
        let previous = adapter.inspect_content_batch(&paths).unwrap();
        assert!(adapter.revalidate_content_batch(&paths, &previous).unwrap());
        assert!(matches!(
            adapter.revalidate_content_batch(&paths, &previous[..1]),
            Err(LocalError::InvalidPath)
        ));
        fs::rename(root.join("two.bin"), root.join("old-two.bin")).unwrap();
        fs::write(root.join("two.bin"), b"replaced").unwrap();
        assert!(!adapter.revalidate_content_batch(&paths, &previous).unwrap());
        assert_eq!(fs::read(root.join("old-two.bin")).unwrap(), b"two");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_revalidation_propagates_unsafe_entry() {
        let root = sandbox();
        fs::write(root.join("one.bin"), b"one").unwrap();
        fs::write(root.join("two.bin"), b"two").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let paths = [Path::new("one.bin"), Path::new("two.bin")];
        let previous = adapter.inspect_content_batch(&paths).unwrap();
        fs::remove_file(root.join("two.bin")).unwrap();
        std::os::unix::fs::symlink("one.bin", root.join("two.bin")).unwrap();
        assert!(matches!(
            adapter.revalidate_content_batch(&paths, &previous),
            Err(LocalError::UnsafeEntry)
        ));
        assert_eq!(fs::read(root.join("one.bin")).unwrap(), b"one");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_detects_same_length_content_rewrite() {
        use std::io::{Seek, SeekFrom, Write};
        let root = sandbox();
        fs::write(root.join("item.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let path = Path::new("item.bin");
        let observed = adapter.inspect_content(path).unwrap();
        let item = root.join("item.bin");
        let mut file = fs::OpenOptions::new().write(true).open(&item).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"REPLACED").unwrap();
        file.sync_all().unwrap();
        assert_eq!(adapter.file_identity(path).unwrap(), observed.identity);
        assert!(!adapter
            .revalidate_content_inspection(path, observed)
            .unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_detects_same_size_rewrite() {
        let root = sandbox();
        fs::write(root.join("one.bin"), b"original").unwrap();
        fs::write(root.join("two.bin"), b"second__").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let paths = [Path::new("one.bin"), Path::new("two.bin")];
        let earlier = adapter.inspect_content_batch(&paths).unwrap();
        fs::write(root.join("two.bin"), b"UPDATED_").unwrap();
        assert_eq!(
            adapter.file_identity(paths[1]).unwrap(),
            earlier[1].identity
        );
        assert!(!adapter.revalidate_content_batch(&paths, &earlier).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_returns_identities_without_content_reads() {
        let root = sandbox();
        fs::write(root.join("one.bin"), b"one").unwrap();
        fs::write(root.join("two.bin"), b"two").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let paths = [Path::new("one.bin"), Path::new("two.bin")];
        let result = adapter.inspect_content_batch(&paths).unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].identity.size, 3);
        assert_eq!(result[1].identity.size, 3);
        assert_ne!(result[0].identity.inode, result[1].identity.inode);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pinned_roots_detect_same_and_nested_directories() {
        let root = sandbox();
        fs::create_dir(root.join("nested")).unwrap();
        let a = LocalFilesystem::open(&root).unwrap();
        let b = LocalFilesystem::open(&root).unwrap();
        let nested = LocalFilesystem::open(&root.join("nested")).unwrap();
        assert!(a.overlaps_root(&b).unwrap());
        assert!(a.overlaps_root(&nested).unwrap());
        assert!(nested.overlaps_root(&a).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pinned_root_overlap_survives_directory_rename() {
        let root = sandbox();
        fs::create_dir(root.join("original")).unwrap();
        fs::create_dir(root.join("original/child")).unwrap();
        let parent = LocalFilesystem::open(&root.join("original")).unwrap();
        let child = LocalFilesystem::open(&root.join("original/child")).unwrap();
        fs::rename(root.join("original"), root.join("renamed")).unwrap();
        assert!(parent.overlaps_root(&child).unwrap());
        assert!(child.overlaps_root(&parent).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn pinned_roots_reject_sibling_overlap_without_content_reads() {
        let root = sandbox();
        fs::create_dir(root.join("alpha")).unwrap();
        fs::create_dir(root.join("beta")).unwrap();
        let a = LocalFilesystem::open(&root.join("alpha")).unwrap();
        let b = LocalFilesystem::open(&root.join("beta")).unwrap();
        assert!(!a.overlaps_root(&b).unwrap());
        assert!(!b.overlaps_root(&a).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_rejects_duplicate_paths_and_case_aliases() {
        let root = sandbox();
        fs::write(root.join("Assets.bin"), b"data").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let duplicated = [Path::new("Assets.bin"), Path::new("Assets.bin")];
        assert!(matches!(
            adapter.inspect_content_batch(&duplicated),
            Err(LocalError::AlreadyExists)
        ));
        let aliases = [Path::new("Assets.bin"), Path::new("assets.bin")];
        assert!(matches!(
            adapter.inspect_content_batch(&aliases),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("Assets.bin")).unwrap(), b"data");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_rejects_hardlinked_duplicate_inode() {
        let root = sandbox();
        fs::write(root.join("original.bin"), b"data").unwrap();
        fs::hard_link(root.join("original.bin"), root.join("alias.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let entries = [Path::new("original.bin"), Path::new("alias.bin")];
        assert!(matches!(
            adapter.inspect_content_batch(&entries),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("alias.bin")).unwrap(), b"data");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_aborts_on_missing_file() {
        let root = sandbox();
        fs::write(root.join("one.bin"), b"one").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let paths = [Path::new("one.bin"), Path::new("missing.bin")];
        assert!(matches!(
            adapter.inspect_content_batch(&paths),
            Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound
        ));
        assert_eq!(fs::read(root.join("one.bin")).unwrap(), b"one");
        assert!(!root.join("missing.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn inspection_batch_rejects_symlink_and_traversal() {
        let root = sandbox();
        fs::write(root.join("one.bin"), b"one").unwrap();
        std::os::unix::fs::symlink("one.bin", root.join("alias.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let alias = [Path::new("one.bin"), Path::new("alias.bin")];
        assert!(matches!(
            adapter.inspect_content_batch(&alias),
            Err(LocalError::UnsafeEntry)
        ));
        let traversal = [Path::new("one.bin"), Path::new("../one.bin")];
        assert!(matches!(
            adapter.inspect_content_batch(&traversal),
            Err(LocalError::InvalidPath)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_copy_reads_requested_source_without_consent() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        let to = Path::new("destination.bin");
        assert_eq!(adapter.copy_file_new(from, to).unwrap(), 8);
        assert_eq!(fs::read(root.join("destination.bin")).unwrap(), b"original");
        assert!(matches!(
            adapter.copy_file_new_with_reserve(from, Path::new("reserved.bin"), 1024,),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("reserved.bin").exists());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_content_read_needs_no_separate_consent() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let path = Path::new("source.bin");
        let inspected = adapter.inspect_content(path).unwrap();
        assert_eq!(inspected.identity.size, 8);
        assert_eq!(
            inspected.residency,
            LocalContentResidency::NotDatalessFlagged
        );
        let mut bytes = Vec::new();
        adapter.read_to_writer(path, &mut bytes).unwrap();
        assert_eq!(bytes, b"original");
        assert!(adapter.capabilities().operations.read_content);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn local_residency_inspection_does_not_prefetch_content() {
        let root = sandbox();
        fs::write(root.join("local.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert_eq!(
            adapter.content_residency(Path::new("local.bin")).unwrap(),
            LocalContentResidency::NotDatalessFlagged
        );
        let mut output = Vec::new();
        assert_eq!(
            adapter
                .read_to_writer(Path::new("local.bin"), &mut output)
                .unwrap(),
            8
        );
        assert_eq!(output, b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_content_residency_is_unknown_without_content_access() {
        let root = sandbox();
        fs::write(root.join("local.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert_eq!(
            adapter.content_residency(Path::new("local.bin")).unwrap(),
            LocalContentResidency::Unknown
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_reconciliation_reports_missing_names_without_recreating() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let staged = Path::new("staged.bin");
        let expected = adapter.file_identity(source).unwrap();
        assert!(!adapter
            .reconcile_staged_link(source, staged, expected)
            .unwrap());
        assert!(!root.join("staged.bin").exists());
        fs::rename(root.join("source.bin"), root.join("retained.bin")).unwrap();
        assert!(!adapter
            .reconcile_staged_link(source, staged, expected)
            .unwrap());
        assert_eq!(fs::read(root.join("retained.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_reconciliation_is_read_only_and_detects_replacement() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let expected = adapter.file_identity(Path::new("source.bin")).unwrap();
        adapter
            .stage_move_link_new(Path::new("source.bin"), Path::new("staged.bin"))
            .unwrap();
        let source = Path::new("source.bin");
        let staged = Path::new("staged.bin");
        assert!(adapter
            .reconcile_staged_link(source, staged, expected)
            .unwrap());
        fs::rename(root.join("source.bin"), root.join("old.bin")).unwrap();
        fs::write(root.join("source.bin"), b"replacement").unwrap();
        assert!(!adapter
            .reconcile_staged_link(source, staged, expected)
            .unwrap());
        assert_eq!(fs::read(root.join("old.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("staged.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn metadata_mode_bits_report_file_and_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let root = sandbox();
        fs::write(root.join("file.bin"), b"content").unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        fs::set_permissions(root.join("file.bin"), fs::Permissions::from_mode(0o640)).unwrap();
        fs::set_permissions(root.join("folder"), fs::Permissions::from_mode(0o750)).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert_eq!(
            adapter.mode_bits(Path::new("file.bin")).unwrap() & 0o777,
            0o640
        );
        assert_eq!(
            adapter.mode_bits(Path::new("folder")).unwrap() & 0o777,
            0o750
        );
        assert_eq!(fs::read(root.join("file.bin")).unwrap(), b"content");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn metadata_mode_bits_reject_symlink_and_traversal() {
        let root = sandbox();
        fs::write(root.join("file.bin"), b"content").unwrap();
        std::os::unix::fs::symlink("file.bin", root.join("alias.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.mode_bits(Path::new("alias.bin")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(matches!(
            adapter.mode_bits(Path::new("../file.bin")),
            Err(LocalError::InvalidPath)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_moves_regular_file_without_overwrite() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::create_dir(root.join("target")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        adapter
            .rename_file_new(Path::new("source.bin"), Path::new("target/new.bin"))
            .unwrap();
        assert!(!root.join("source.bin").exists());
        assert_eq!(fs::read(root.join("target/new.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_never_overwrites_existing_destination() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::write(root.join("target.bin"), b"protected").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.rename_file_new(Path::new("source.bin"), Path::new("target.bin")),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("target.bin")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_replace_swaps_regular_destination() {
        let root = sandbox();
        fs::write(root.join("staged.bin"), b"new").unwrap();
        fs::write(root.join("destination.bin"), b"old").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        adapter
            .rename_file_replace(Path::new("staged.bin"), Path::new("destination.bin"))
            .unwrap();
        assert!(!root.join("staged.bin").exists());
        assert_eq!(fs::read(root.join("destination.bin")).unwrap(), b"new");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_replace_rejects_destination_symlink() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        fs::write(root.join("staged.bin"), b"new").unwrap();
        fs::write(root.join("protected.bin"), b"old").unwrap();
        symlink("protected.bin", root.join("destination.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.rename_file_replace(Path::new("staged.bin"), Path::new("destination.bin")),
            Err(LocalError::UnsafeEntry)
        ));
        assert_eq!(fs::read(root.join("staged.bin")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("protected.bin")).unwrap(), b"old");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rename_reconciliation_tracks_expected_inode_without_mutation() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        let to = Path::new("target.bin");
        let expected = adapter.file_identity(from).unwrap();
        assert!(!adapter.reconcile_renamed_file(from, to, expected).unwrap());
        adapter.rename_file_new(from, to).unwrap();
        assert!(adapter.reconcile_renamed_file(from, to, expected).unwrap());
        fs::rename(root.join("target.bin"), root.join("retained.bin")).unwrap();
        fs::write(root.join("target.bin"), b"foreign").unwrap();
        assert!(!adapter.reconcile_renamed_file(from, to, expected).unwrap());
        assert_eq!(fs::read(root.join("retained.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn move_identity_preview_does_not_mutate_file() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let destination = Path::new("destination.bin");
        let observed = adapter.preview_move_identity(source, destination).unwrap();
        assert_eq!(observed, adapter.file_identity(source).unwrap());
        assert!(!root.join("destination.bin").exists());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn prepared_copy_byte_verification_detects_same_size_corruption() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::write(root.join("copy.bin"), b"changed!").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let destination = Path::new("copy.bin");
        let expected = adapter.inspect_content(source).unwrap();
        assert!(!adapter
            .verify_move_copy_bytes(source, destination, expected)
            .unwrap());
        fs::write(root.join("copy.bin"), b"original").unwrap();
        assert!(adapter
            .verify_move_copy_bytes(source, destination, expected)
            .unwrap());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn prepared_copy_byte_verification_never_opens_mac_content() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let expected = adapter.inspect_content(source).unwrap();
        assert!(matches!(
            adapter.verify_move_copy_bytes(source, Path::new("copy.bin"), expected),
            Err(LocalError::UnsafeEntry)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn move_copy_reconciliation_reports_only_metadata_not_integrity() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::write(root.join("copy.bin"), b"changed!").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let expected = adapter.inspect_content(source).unwrap();
        assert!(adapter
            .reconcile_move_copy(source, Path::new("copy.bin"), expected)
            .unwrap());
        fs::remove_file(root.join("copy.bin")).unwrap();
        assert!(!adapter
            .reconcile_move_copy(source, Path::new("copy.bin"), expected)
            .unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn move_copy_preparation_rejects_hardlinked_source() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::hard_link(root.join("source.bin"), root.join("alias.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        let expected = adapter.inspect_content(from).unwrap();
        let result = adapter.prepare_move_copy_new(from, Path::new("copy.bin"), expected);
        assert!(matches!(result, Err(LocalError::UnsafeEntry)));
        assert!(!root.join("copy.bin").exists());
        assert_eq!(fs::read(root.join("alias.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_reader_does_not_publish_changed_source() {
        let root = sandbox();
        let source_path = root.join("source.bin");
        fs::write(&source_path, b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let mut source = fs::File::open(&source_path).unwrap();
        let baseline = source.metadata().unwrap();
        fs::write(&source_path, b"modified").unwrap();
        let mut verified = VerifiedCopyReader {
            inner: ExactSizeReader {
                inner: &mut source,
                remaining: baseline.len(),
            },
            baseline,
        };
        let result = adapter.create_from_reader(Path::new("new.bin"), &mut verified);
        assert!(result.is_err());
        assert!(!root.join("new.bin").exists());
        assert_eq!(fs::read(source_path).unwrap(), b"modified");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn verified_copy_reader_rejects_mutation_before_publication() {
        let root = sandbox();
        let source_path = root.join("source.bin");
        fs::write(&source_path, b"original").unwrap();
        let mut source = fs::File::open(&source_path).unwrap();
        let baseline = source.metadata().unwrap();
        let mut reader = VerifiedCopyReader {
            inner: ExactSizeReader {
                inner: &mut source,
                remaining: baseline.len(),
            },
            baseline,
        };
        let mut output = [0u8; 8];
        reader.read_exact(&mut output).unwrap();
        fs::write(&source_path, b"changed!").unwrap();
        let mut extra = [0u8; 1];
        assert!(reader.read(&mut extra).is_err());
        assert_eq!(&output, b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn exact_size_move_stream_rejects_truncation_and_growth() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let mut short = Cursor::new(b"short".as_slice());
        let mut short_reader = ExactSizeReader {
            inner: &mut short,
            remaining: 6,
        };
        assert!(adapter
            .create_from_reader(Path::new("short.bin"), &mut short_reader)
            .is_err());
        assert!(!root.join("short.bin").exists());
        let mut long = Cursor::new(b"too-long".as_slice());
        let mut long_reader = ExactSizeReader {
            inner: &mut long,
            remaining: 3,
        };
        assert!(adapter
            .create_from_reader(Path::new("long.bin"), &mut long_reader)
            .is_err());
        assert!(!root.join("long.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn move_copy_preparation_keeps_original_and_refuses_overwrite() {
        let root = sandbox();
        fs::write(root.join("src.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let src = Path::new("src.bin");
        let dst = Path::new("new.bin");
        let expected = adapter.inspect_content(src).unwrap();
        let copied = adapter.prepare_move_copy_new(src, dst, expected).unwrap();
        assert_eq!(copied, 8);
        assert_eq!(fs::read(root.join("src.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("new.bin")).unwrap(), b"original");
        assert!(matches!(
            adapter.prepare_move_copy_new(src, dst, expected,),
            Err(LocalError::AlreadyExists)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn move_copy_preparation_rejects_stale_source() {
        let root = sandbox();
        fs::write(root.join("src.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let src = Path::new("src.bin");
        let dst = Path::new("new.bin");
        let expected = adapter.inspect_content(src).unwrap();
        fs::write(root.join("src.bin"), b"replacement").unwrap();
        assert!(matches!(
            adapter.prepare_move_copy_new(src, dst, expected,),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("new.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn move_copy_preparation_rejects_same_size_rewrite_before_publication() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let destination = Path::new("destination.bin");
        let expected = adapter.inspect_content(source).unwrap();
        fs::write(root.join("source.bin"), b"modified").unwrap();
        let actual = adapter.file_identity(source).unwrap();
        assert_eq!(actual, expected.identity);
        let outcome = adapter.prepare_move_copy_new(source, destination, expected);
        assert!(matches!(outcome, Err(LocalError::UnsafeEntry)));
        assert!(!root.join("destination.bin").exists());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"modified");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn move_copy_preparation_fails_closed_on_mac() {
        let root = sandbox();
        fs::write(root.join("src.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let src = Path::new("src.bin");
        let expected = adapter.inspect_content(src).unwrap();
        assert!(matches!(
            adapter.prepare_move_copy_new(src, Path::new("new.bin"), expected,),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("new.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn delete_file_removes_a_regular_entry() {
        let root = sandbox();
        fs::write(root.join("file.bin"), b"keep").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        adapter.delete_file(Path::new("file.bin")).unwrap();
        assert!(!root.join("file.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn trash_moves_a_file_without_replacing_an_existing_trash_entry() {
        let root = sandbox();
        let trash_root = sandbox();
        fs::write(root.join("a.txt"), b"new").unwrap();
        fs::write(trash_root.join("a.txt"), b"older trash entry").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let trash = secure::root(&trash_root).unwrap();
        secure::trash_file_into(&adapter.root_fd, Path::new("a.txt"), &trash).unwrap();
        assert!(!root.join("a.txt").exists());
        assert_eq!(
            fs::read(trash_root.join("a.txt")).unwrap(),
            b"older trash entry"
        );
        assert_eq!(fs::read(trash_root.join("a 2.txt")).unwrap(), b"new");
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(trash_root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_keeps_the_previous_version_in_the_trash() {
        let root = sandbox();
        let source_root = sandbox();
        let trash_root = sandbox();
        fs::write(source_root.join("source.txt"), b"new version").unwrap();
        fs::write(root.join("a.txt"), b"previous").unwrap();
        fs::write(trash_root.join("a.txt"), b"older trash entry").unwrap();
        TEST_TRASH.with(|value| *value.borrow_mut() = Some(trash_root.clone()));
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = LocalFilesystem::open(&source_root).unwrap();
        let bytes = source
            .copy_file_to_replace(Path::new("source.txt"), &adapter, Path::new("a.txt"))
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(bytes, 11);
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"new version");
        assert_eq!(fs::read(trash_root.join("a 2.txt")).unwrap(), b"previous");
        assert_eq!(
            fs::read(trash_root.join("a.txt")).unwrap(),
            b"older trash entry"
        );
        assert_eq!(
            std::os::unix::fs::MetadataExt::nlink(
                &fs::metadata(trash_root.join("a 2.txt")).unwrap()
            ),
            1
        );
        adapter
            .create_from_reader_to_replace(Path::new("a.txt"), &mut io::Cursor::new(b"third"))
            .unwrap();
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"third");
        assert_eq!(
            fs::read(trash_root.join("a 3.txt")).unwrap(),
            b"new version"
        );
        TEST_TRASH.with(|value| *value.borrow_mut() = None);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(source_root).unwrap();
        fs::remove_dir_all(trash_root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn replace_without_a_trash_is_permanent() {
        let root = sandbox();
        fs::write(root.join("staged.txt"), b"new").unwrap();
        fs::write(root.join("a.txt"), b"previous").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        adapter
            .rename_file_replace_keeping_previous(Path::new("staged.txt"), Path::new("a.txt"))
            .unwrap();
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"new");
        assert!(!root.join("staged.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn trash_rejects_links_and_traversal_without_an_effect() {
        let root = sandbox();
        let trash_root = sandbox();
        fs::write(root.join("target.txt"), b"keep").unwrap();
        std::os::unix::fs::symlink(root.join("target.txt"), root.join("link")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let trash = secure::root(&trash_root).unwrap();
        assert!(secure::trash_file_into(&adapter.root_fd, Path::new("link"), &trash).is_err());
        assert!(matches!(
            adapter.trash_file(Path::new("../target.txt")),
            Err(LocalError::InvalidPath)
        ));
        assert!(root.join("link").symlink_metadata().is_ok());
        assert_eq!(fs::read(root.join("target.txt")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&trash_root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(trash_root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn delete_file_rejects_traversal_without_touching_outside() {
        let root = sandbox();
        let outside = sandbox();
        fs::write(outside.join("protected.bin"), b"keep").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.delete_file(Path::new("../protected.bin")),
            Err(LocalError::InvalidPath)
        ));
        assert_eq!(fs::read(outside.join("protected.bin")).unwrap(), b"keep");
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn capabilities_keep_rename_unavailable_and_expose_delete_on_unix() {
        use crate::capabilities::{CapabilityError, RequestedOperation};
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let available = adapter.capabilities();
        assert!(!available.operations.rename);
        assert_eq!(available.operations.delete, cfg!(unix));
        let platform = if cfg!(target_os = "macos") {
            Platform::MacOS
        } else {
            Platform::Linux
        };
        assert_eq!(
            available.allows(platform, RequestedOperation::Rename),
            Err(CapabilityError::UnsupportedOperation)
        );
        assert_eq!(
            available.allows(platform, RequestedOperation::Delete),
            if cfg!(unix) {
                Ok(())
            } else {
                Err(CapabilityError::UnsupportedOperation)
            }
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn checked_rename_rejects_replaced_source_without_moving_it() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"first").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        let to = Path::new("destination.bin");
        let expected = adapter.preview_move_identity(from, to).unwrap();
        fs::rename(root.join("source.bin"), root.join("retained.bin")).unwrap();
        fs::write(root.join("source.bin"), b"second").unwrap();
        assert!(matches!(
            adapter.rename_file_new_checked(from, to, expected),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("destination.bin").exists());
        assert_eq!(fs::read(root.join("retained.bin")).unwrap(), b"first");
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"second");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn checked_rename_moves_unchanged_source_once() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        let to = Path::new("destination.bin");
        let expected = adapter.preview_move_identity(from, to).unwrap();
        adapter.rename_file_new_checked(from, to, expected).unwrap();
        assert!(!root.join("source.bin").exists());
        assert_eq!(fs::read(root.join("destination.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_rejects_source_symlink_without_mutation() {
        let root = sandbox();
        fs::write(root.join("real.bin"), b"protected").unwrap();
        std::os::unix::fs::symlink("real.bin", root.join("source.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(adapter
            .rename_file_new(Path::new("source.bin"), Path::new("destination.bin"))
            .is_err());
        assert_eq!(fs::read(root.join("real.bin")).unwrap(), b"protected");
        assert!(!root.join("destination.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_rejects_stale_source_after_preflight() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let destination = Path::new("destination.bin");
        let previous = adapter.preview_move_identity(source, destination).unwrap();
        fs::rename(root.join("source.bin"), root.join("preserved.bin")).unwrap();
        fs::write(root.join("source.bin"), b"replacement").unwrap();
        assert!(matches!(
            adapter.revalidate_move_new(source, destination, previous),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("destination.bin").exists());
        assert_eq!(fs::read(root.join("preserved.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_rejects_hardlinked_source() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::hard_link(root.join("source.bin"), root.join("alias.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.rename_file_new(Path::new("source.bin"), Path::new("target.bin")),
            Err(LocalError::UnsafeEntry)
        ));
        assert_eq!(fs::read(root.join("alias.bin")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        assert!(!root.join("target.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_rejects_case_collision() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::write(root.join("DEST.bin"), b"protected").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.rename_file_new(Path::new("source.bin"), Path::new("dest.bin")),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("DEST.bin")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_rejects_parent_symlink() {
        let root = sandbox();
        let outside = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("alias")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(adapter
            .rename_file_new(Path::new("source.bin"), Path::new("alias/target.bin"))
            .is_err());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        assert!(!outside.join("target.bin").exists());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn atomic_rename_new_does_not_follow_destination_symlink() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::write(root.join("protected.bin"), b"protected").unwrap();
        std::os::unix::fs::symlink("protected.bin", root.join("target.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(adapter
            .rename_file_new(Path::new("source.bin"), Path::new("target.bin"))
            .is_err());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("protected.bin")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn move_preview_rejects_case_alias_destination() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::write(root.join("TARGET.bin"), b"protected").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        let to = Path::new("target.bin");
        assert!(matches!(
            adapter.preview_move_new(from, to),
            Err(LocalError::AlreadyExists)
        ));
        let expected = adapter.file_identity(from).unwrap();
        assert!(matches!(
            adapter.revalidate_move_new(from, to, expected),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("TARGET.bin")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn move_preview_rejects_symlink_parent_and_missing_parent() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("alias")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        assert!(matches!(
            adapter.preview_move_new(from, Path::new("alias/new.bin")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(adapter
            .preview_move_new(from, Path::new("missing/new.bin"))
            .is_err());
        assert!(!root.join("real/new.bin").exists());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn move_preview_allows_distinct_destination_without_mutation() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::create_dir(root.join("destination")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let from = Path::new("source.bin");
        let to = Path::new("destination/new.bin");
        let preview = adapter.preview_move_new(from, to).unwrap();
        assert_eq!(preview.size, 6);
        let expected = adapter.file_identity(from).unwrap();
        adapter.revalidate_move_new(from, to, expected).unwrap();
        assert!(!root.join("destination/new.bin").exists());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn downloaded_placeholder_tolerates_only_provider_mtime_rounding() {
        // Observed on iCloud Drive: ...570309 ns became ...570325 ns.
        let second = 1_792_777_907;
        assert!(same_modification_time(
            (second, 345_570_309),
            (second, 345_570_325),
            true
        ));
        assert!(!same_modification_time(
            (second, 345_570_309),
            (second, 345_570_325),
            false
        ));
        // A real edit moves mtime by much more than the double spacing.
        assert!(!same_modification_time(
            (second, 345_570_309),
            (second, 345_571_309),
            true
        ));
        assert!(!same_modification_time(
            (second, 345_570_309),
            (second + 1, 345_570_309),
            true
        ));
        // A download never changes the revision value, also at a microsecond
        // or second boundary: the restored nanoseconds map to the same double.
        for nanos in [345_570_309_i64, 345_570_999, 999_999_950, 1] {
            let value = f64::from_bits(provider_stable_mtime(second, nanos));
            let restored = ((value - second as f64) * 1e9).round() as i64;
            assert_eq!(
                provider_stable_mtime(second, nanos),
                provider_stable_mtime(second, restored),
                "{nanos}"
            );
        }
    }

    #[test]
    fn object_revision_ignores_a_metadata_only_ctime_change() {
        use std::os::unix::fs::PermissionsExt;
        let root = sandbox();
        fs::write(root.join("placeholder.txt"), b"content").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let before = adapter.stat(Path::new("placeholder.txt")).unwrap();
        // chmod changes only ctime, like a File Provider download or eviction.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::set_permissions(
            root.join("placeholder.txt"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let after = adapter.stat(Path::new("placeholder.txt")).unwrap();
        assert_eq!(before.object_revision, after.object_revision);
        fs::write(root.join("placeholder.txt"), b"changed").unwrap();
        let edited = adapter.stat(Path::new("placeholder.txt")).unwrap();
        assert_ne!(before.object_revision, edited.object_revision);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn staged_link_post_publish_io_error_keeps_both_names() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = secure::link_file_new_with_post_link_check(
            &adapter.root_fd,
            Path::new("source.bin"),
            Path::new("staged.bin"),
            || Err(io::Error::other("injected post-link failure")),
        );
        assert!(matches!(result, Err(LocalError::OutcomeUnknown(_))));
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("staged.bin")).unwrap(), b"original");
        assert!(matches!(
            adapter.stage_move_link_new(Path::new("source.bin"), Path::new("staged.bin")),
            Err(LocalError::AlreadyExists)
        ));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn staging_reconciliation_detects_destination_inode_swap() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let source = Path::new("source.bin");
        let destination = Path::new("staged.bin");
        let expected = adapter.file_identity(source).unwrap();
        adapter.stage_move_link_new(source, destination).unwrap();
        fs::rename(root.join("staged.bin"), root.join("original-link.bin")).unwrap();
        fs::write(root.join("staged.bin"), b"foreign").unwrap();
        assert!(!adapter
            .reconcile_staged_link(source, destination, expected)
            .unwrap());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("original-link.bin")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("staged.bin")).unwrap(), b"foreign");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_move_rejects_directory_source_without_new_name() {
        let root = sandbox();
        fs::create_dir(root.join("source")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stage_move_link_new(Path::new("source"), Path::new("staged")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("staged").exists());
        assert!(root.join("source").is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_move_rejects_symlink_destination_without_altering_target() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::write(root.join("target.bin"), b"target").unwrap();
        std::os::unix::fs::symlink("target.bin", root.join("destination.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stage_move_link_new(Path::new("source.bin"), Path::new("destination.bin")),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"source");
        assert_eq!(fs::read(root.join("target.bin")).unwrap(), b"target");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn hard_link_source_swap_after_publish_is_unknown_without_cleanup() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = secure::link_file_new_with_post_link_check(
            &adapter.root_fd,
            Path::new("source.bin"),
            Path::new("staged.bin"),
            || {
                fs::rename(root.join("source.bin"), root.join("original.bin"))?;
                fs::write(root.join("source.bin"), b"replacement")?;
                Ok(())
            },
        );
        assert!(matches!(result, Err(LocalError::OutcomeUnknown(_))));
        assert_eq!(fs::read(root.join("original.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("staged.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"replacement");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_move_rejects_existing_hardlinked_source() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::hard_link(root.join("source.bin"), root.join("shared.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stage_move_link_new(Path::new("source.bin"), Path::new("staged.bin")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("staged.bin").exists());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("shared.bin")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_move_rejects_case_alias_without_changing_source() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::write(root.join("TARGET.BIN"), b"protected").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stage_move_link_new(Path::new("source.bin"), Path::new("target.bin")),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("TARGET.BIN")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_move_rejects_symlink_source_without_publishing() {
        let root = sandbox();
        fs::write(root.join("real.bin"), b"protected").unwrap();
        std::os::unix::fs::symlink("real.bin", root.join("alias.bin")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stage_move_link_new(Path::new("alias.bin"), Path::new("staged.bin")),
            Err(LocalError::UnsafeEntry)
        ));
        assert!(!root.join("staged.bin").exists());
        assert_eq!(fs::read(root.join("real.bin")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stage_move_preserves_source_and_never_overwrites() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::write(root.join("occupied.bin"), b"protected").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stage_move_link_new(Path::new("source.bin"), Path::new("occupied.bin")),
            Err(LocalError::AlreadyExists)
        ));
        adapter
            .stage_move_link_new(Path::new("source.bin"), Path::new("staged.bin"))
            .unwrap();
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("staged.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("occupied.bin")).unwrap(), b"protected");
        assert_eq!(
            adapter
                .file_identity(Path::new("source.bin"))
                .unwrap()
                .inode,
            adapter
                .file_identity(Path::new("staged.bin"))
                .unwrap()
                .inode
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mkdir_tree_accepts_existing_directory_with_unrelated_symlink() {
        let root = sandbox();
        fs::create_dir(root.join("existing")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("unrelated")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert_eq!(
            adapter
                .create_directory_tree(Path::new("existing/child"))
                .unwrap(),
            1
        );
        assert!(root.join("existing/child").is_dir());
        assert!(fs::symlink_metadata(root.join("unrelated"))
            .unwrap()
            .file_type()
            .is_symlink());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mkdir_rejects_case_alias_and_preserves_existing_directory() {
        let root = sandbox();
        fs::create_dir(root.join("Assets")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.create_directory(Path::new("assets")),
            Err(LocalError::AlreadyExists)
        ));
        assert!(root.join("Assets").is_dir());
        assert!(matches!(
            adapter.create_directory_tree(Path::new("assets/subdirectory")),
            Err(LocalError::AlreadyExists)
        ));
        assert!(!root.join("Assets/subdirectory").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn default_creation_allows_unrelated_symlink_in_directory() {
        let root = sandbox();
        std::os::unix::fs::symlink("missing-target", root.join("unrelated-link")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert_eq!(
            adapter
                .create_from_reader(Path::new("safe-file.bin"), &mut io::Cursor::new(b"data"),)
                .unwrap(),
            4
        );
        assert_eq!(fs::read(root.join("safe-file.bin")).unwrap(), b"data");
        assert!(fs::symlink_metadata(root.join("unrelated-link"))
            .unwrap()
            .file_type()
            .is_symlink());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn default_creation_rejects_case_collision_before_reading() {
        struct PanicReader;
        impl io::Read for PanicReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("default writer must reject case alias before reading")
            }
        }
        let root = sandbox();
        fs::write(root.join("Archive.DAT"), b"original").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.create_from_reader(Path::new("archive.dat"), &mut PanicReader),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("Archive.DAT")).unwrap(), b"original");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn guarded_create_rejects_case_collision_before_reading() {
        struct PanicReader;
        impl io::Read for PanicReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("case collision must be detected before content is read")
            }
        }
        let root = sandbox();
        fs::write(root.join("Report.TXT"), b"protected").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.create_from_reader_case_guarded(Path::new("report.txt"), &mut PanicReader,),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("Report.TXT")).unwrap(), b"protected");
        assert_eq!(
            adapter
                .create_from_reader_case_guarded(
                    Path::new("new-file.bin"),
                    &mut io::Cursor::new(b"payload"),
                )
                .unwrap(),
            7
        );
        assert_eq!(fs::read(root.join("new-file.bin")).unwrap(), b"payload");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_preview_is_read_only_and_rejects_collisions() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"original").unwrap();
        fs::write(root.join("existing.bin"), b"protected").unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let preview = adapter
            .preview_move_new(Path::new("source.bin"), Path::new("folder/target.bin"))
            .unwrap();
        assert_eq!(preview.size, 8);
        assert!(!preview.is_directory);
        assert!(!root.join("folder/target.bin").exists());
        assert!(matches!(
            adapter.preview_move_new(Path::new("source.bin"), Path::new("existing.bin")),
            Err(LocalError::AlreadyExists)
        ));
        assert!(matches!(
            adapter.preview_move_new(Path::new("source.bin"), Path::new("source.bin")),
            Err(LocalError::AlreadyExists)
        ));
        assert!(matches!(
            adapter.preview_move_new(Path::new("source.bin"), Path::new("../escape")),
            Err(LocalError::InvalidPath)
        ));
        assert!(matches!(
            adapter.preview_move_new(Path::new("source.bin"), Path::new("missing/target")),
            Err(LocalError::Io(_))
        ));
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("existing.bin")).unwrap(), b"protected");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_reads_requested_source_and_never_overwrites() {
        let root = sandbox();
        fs::write(root.join("source.bin"), b"source").unwrap();
        fs::write(root.join("occupied.bin"), b"occupied").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let result = adapter.copy_file_new(Path::new("source.bin"), Path::new("occupied.bin"));
        #[cfg(unix)]
        assert!(matches!(result, Err(LocalError::AlreadyExists)));
        #[cfg(not(unix))]
        assert!(matches!(result, Err(LocalError::UnsafeEntry)));
        assert_eq!(fs::read(root.join("occupied.bin")).unwrap(), b"occupied");
        let result = adapter.copy_file_new(Path::new("source.bin"), Path::new("new.bin"));
        #[cfg(unix)]
        {
            assert_eq!(result.unwrap(), 6);
            assert_eq!(fs::read(root.join("new.bin")).unwrap(), b"source");
        }
        #[cfg(not(unix))]
        {
            assert!(matches!(result, Err(LocalError::UnsafeEntry)));
            assert!(!root.join("new.bin").exists());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copy_to_replace_publishes_staged_source_and_removes_stage() {
        let source_root = sandbox();
        let destination_root = sandbox();
        fs::write(source_root.join("source.bin"), b"new contents").unwrap();
        fs::write(destination_root.join("destination.bin"), b"old contents").unwrap();
        let source = LocalFilesystem::open(&source_root).unwrap();
        let destination = LocalFilesystem::open(&destination_root).unwrap();
        assert_eq!(
            source
                .copy_file_to_replace(
                    Path::new("source.bin"),
                    &destination,
                    Path::new("destination.bin"),
                )
                .unwrap(),
            12
        );
        assert_eq!(
            fs::read(destination_root.join("destination.bin")).unwrap(),
            b"new contents"
        );
        assert!(fs::read_dir(&destination_root).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".qadren-replace-")));
        fs::remove_dir_all(source_root).unwrap();
        fs::remove_dir_all(destination_root).unwrap();
    }

    #[test]
    fn content_read_opens_only_the_requested_file() {
        let root = sandbox();
        fs::write(root.join("local.txt"), b"private").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let mut output = Vec::new();
        #[cfg(unix)]
        {
            assert_eq!(
                adapter
                    .read_to_writer(Path::new("local.txt"), &mut output)
                    .unwrap(),
                7
            );
            assert_eq!(output, b"private");
        }
        #[cfg(not(unix))]
        {
            assert!(adapter
                .read_to_writer(Path::new("local.txt"), &mut output)
                .is_err());
            assert!(output.is_empty());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn create_list_stat_and_refuse_overwrite() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert_eq!(
            adapter
                .create_from_reader(Path::new("пример.txt"), &mut Cursor::new(b"abc"))
                .unwrap(),
            3
        );
        assert_eq!(adapter.stat(Path::new("пример.txt")).unwrap().size, 3);
        assert_eq!(
            adapter.list(Path::new("пример.txt")).err().map(|_| true),
            Some(true)
        );
        assert_eq!(adapter.list(Path::new(".")).err().map(|_| true), Some(true));
        assert!(matches!(
            adapter.create_from_reader(Path::new("пример.txt"), &mut Cursor::new(b"changed")),
            Err(LocalError::AlreadyExists)
        ));
        assert_eq!(fs::read(root.join("пример.txt")).unwrap(), b"abc");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_traversal_and_cleans_up_on_reader_failure() {
        struct Broken;
        impl io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("injected"))
            }
        }
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stat(Path::new("../escape")),
            Err(LocalError::InvalidPath)
        ));
        assert!(adapter
            .create_from_reader(Path::new("bad"), &mut Broken)
            .is_err());
        assert!(adapter.list(Path::new("bad")).is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn list_page_orders_unicode_entries_without_duplicates() {
        let root = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        for name in ["ёж.txt", "alpha.txt", "b.txt"] {
            fs::write(root.join(name), b"x").unwrap();
        }
        let root_items = adapter.list(Path::new("")).unwrap();
        assert_eq!(root_items.len(), 3);
        let first = adapter.list_page(Path::new("alpha.txt"), 0, 10);
        assert!(first.is_err());
        // Root itself is not addressable as a relative file path by design.
        fs::create_dir(root.join("folder")).unwrap();
        for name in ["ёж.txt", "alpha.txt", "b.txt"] {
            fs::write(root.join("folder").join(name), b"x").unwrap();
        }
        let page1 = adapter.list_page(Path::new("folder"), 0, 2).unwrap();
        let page2 = adapter.list_page(Path::new("folder"), 2, 2).unwrap();
        let full = adapter.list(Path::new("folder")).unwrap();
        assert_eq!([page1, page2].concat(), full);
        assert!(adapter
            .list_page(Path::new("folder"), 0, 0)
            .unwrap()
            .is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn list_does_not_follow_swapped_parent_directory() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        let outside = sandbox();
        fs::create_dir(root.join("child")).unwrap();
        fs::write(outside.join("private"), b"secret").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        fs::rename(root.join("child"), root.join("moved")).unwrap();
        symlink(&outside, root.join("child")).unwrap();
        assert!(adapter.list(Path::new("child")).is_err());
        assert_eq!(adapter.list(Path::new("moved")).unwrap().len(), 0);
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn stat_does_not_follow_swapped_parent_directory() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        let outside = sandbox();
        fs::create_dir(root.join("child")).unwrap();
        fs::write(outside.join("private"), b"secret").unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        fs::rename(root.join("child"), root.join("moved")).unwrap();
        symlink(&outside, root.join("child")).unwrap();
        assert!(adapter.stat(Path::new("child/private")).is_err());
        assert_eq!(fs::read(outside.join("private")).unwrap(), b"secret");
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mkdir_is_scoped_and_does_not_follow_parent_symlinks() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        let outside = sandbox();
        let adapter = LocalFilesystem::open(&root).unwrap();
        adapter.create_directory(Path::new("created")).unwrap();
        assert!(root.join("created").is_dir());
        assert!(matches!(
            adapter.create_directory(Path::new("created")),
            Err(LocalError::AlreadyExists)
        ));
        symlink(&outside, root.join("link")).unwrap();
        assert!(adapter.create_directory(Path::new("link/escape")).is_err());
        assert!(!outside.join("escape").exists());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn parent_replaced_during_streaming_write_stays_on_opened_directory() {
        use std::os::unix::fs::symlink;

        struct SwapOnRead {
            child: PathBuf,
            moved: PathBuf,
            outside: PathBuf,
            swapped: bool,
        }
        impl io::Read for SwapOnRead {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if !self.swapped {
                    fs::rename(&self.child, &self.moved)?;
                    symlink(&self.outside, &self.child)?;
                    self.swapped = true;
                    output[0] = b'x';
                    return Ok(1);
                }
                Ok(0)
            }
        }

        let root = sandbox();
        let outside = sandbox();
        fs::create_dir(root.join("child")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        let mut reader = SwapOnRead {
            child: root.join("child"),
            moved: root.join("moved"),
            outside: outside.clone(),
            swapped: false,
        };
        let result = adapter.create_from_reader(Path::new("child/file.txt"), &mut reader);
        assert!(result.is_ok());
        assert!(reader.swapped);
        assert_eq!(fs::read(root.join("moved/file.txt")).unwrap(), b"x");
        assert!(!outside.join("file.txt").exists());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn swapped_parent_symlink_cannot_redirect_creation() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        let outside = sandbox();
        fs::create_dir(root.join("child")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        fs::rename(root.join("child"), root.join("moved")).unwrap();
        symlink(&outside, root.join("child")).unwrap();
        assert!(adapter
            .create_from_reader(Path::new("child/escape.txt"), &mut Cursor::new(b"secret"))
            .is_err());
        assert!(!outside.join("escape.txt").exists());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_inside_scope() {
        use std::os::unix::fs::symlink;
        let root = sandbox();
        symlink(std::env::temp_dir(), root.join("outside")).unwrap();
        let adapter = LocalFilesystem::open(&root).unwrap();
        assert!(matches!(
            adapter.stat(Path::new("outside/any")),
            Err(LocalError::UnsafeEntry)
        ));
        fs::remove_dir_all(root).unwrap();
    }
}
