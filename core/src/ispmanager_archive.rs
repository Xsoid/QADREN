//! Read-only ISPmanager inputs for the archive executor.
use crate::archive::{ArchiveBuilder, ArchiveOmissionKind, ArchiveOmissionReason, ArchiveProgress};
use crate::archive_execution::Result;
use crate::ispmanager::{self, Session, SiteOptions};
use crate::ispmanager_execution::object_target;
use crate::ispmanager_sftp::{ObjectMeta, SftpConnection, SftpReadError};
use crate::registry::BackupResource;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::Path;

pub struct ArchiveSource<'a> {
    pub root: &'a str,
    pub resources: &'a [BackupResource],
    pub sftp: Option<&'a SftpConnection>,
    pub session: &'a mut Session,
    pub database_password_for_user: &'a dyn Fn(&str) -> Option<String>,
    pub keep_going: &'a dyn Fn() -> bool,
    pub progress: &'a dyn Fn(ArchiveProgress),
    /// Archive-relative input path. Keep it in local run data, never logs.
    pub failed_input: &'a dyn Fn(&str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputStage {
    Files,
    Objects,
}

fn input_stages(has_files: bool) -> Vec<InputStage> {
    if has_files {
        vec![InputStage::Objects, InputStage::Files]
    } else {
        vec![InputStage::Objects]
    }
}

impl ArchiveSource<'_> {
    pub fn build(&mut self, archive: &mut ArchiveBuilder, staging: &Path) -> Result<()> {
        let has_files = self
            .resources
            .iter()
            .any(|r| r.category == "files" && r.rule == "include");
        let mut objects: BTreeSet<(String, String)> = self
            .resources
            .iter()
            .filter(|r| {
                r.rule == "include"
                    && !matches!(r.category.as_str(), "files" | "site_ssl" | "site_ftp")
            })
            .map(|r| (r.category.clone(), r.provider_id.clone()))
            .collect();
        if objects.remove(&("sites".into(), "all".into())) {
            for name in ispmanager::object_names(self.session, "sites")
                .map_err(|_| "ispmanager_network_error")?
            {
                objects.insert(("sites".into(), name));
            }
        }
        for stage in input_stages(has_files) {
            match stage {
                InputStage::Files => {
                    let sftp = self.sftp.ok_or("ispmanager_sftp_unavailable")?;
                    append_files(
                        archive,
                        sftp,
                        self.root,
                        self.resources,
                        self.keep_going,
                        self.progress,
                        self.failed_input,
                    )?;
                }
                InputStage::Objects => {
                    let total = objects.len() as u64;
                    (self.progress)(ArchiveProgress {
                        stage: "objects",
                        completed: 0,
                        total: Some(total),
                    });
                    for (index, (category, provider)) in objects.iter().enumerate() {
                        if !(self.keep_going)() {
                            return Err("stopped_by_user");
                        }
                        if category == "databases" {
                            self.append_database(archive, staging, provider)?;
                        } else {
                            self.append_object(archive, category, provider)?;
                        }
                        (self.progress)(ArchiveProgress {
                            stage: "objects",
                            completed: index as u64 + 1,
                            total: Some(total),
                        });
                    }
                }
            }
        }
        Ok(())
    }

    fn append_object(
        &mut self,
        archive: &mut ArchiveBuilder,
        category: &str,
        provider: &str,
    ) -> Result<()> {
        let option = |kind: &str| {
            self.resources.iter().any(|r| {
                r.category == kind
                    && r.rule == "include"
                    && (r.provider_id == provider || r.provider_id == "all")
            })
        };
        let content = ispmanager::export_object(
            self.session,
            category,
            provider,
            SiteOptions {
                ssl: option("site_ssl"),
                ftp: option("site_ftp"),
            },
        )?;
        append_object_bytes(archive, category, provider, &content)?;
        if category == "dns" {
            let zone = ispmanager::dns_zone_file(&content).ok_or("ispmanager_dns_export_failed")?;
            append_object_bytes(archive, "dns_zone", provider, &zone)?;
        }
        if category == "ssl" {
            for (name, pem) in ispmanager::ssl_certificate_files(self.session)? {
                append_object_bytes(archive, "ssl_pem", &name, &pem)?;
            }
        }
        Ok(())
    }

    fn append_database(
        &mut self,
        archive: &mut ArchiveBuilder,
        staging: &Path,
        database: &str,
    ) -> Result<()> {
        let prefix = format!("{database}/");
        let structure: Vec<String> = self
            .resources
            .iter()
            .filter(|r| r.category == "databases" && r.rule == "structure_only")
            .filter_map(|r| r.provider_id.strip_prefix(&prefix).map(str::to_owned))
            .collect();
        let file_path = staging.join("database.sql");
        let directory =
            crate::archive::PrivateDirectory::open(staging).map_err(|_| "archive_write_failed")?;
        let file = directory
            .create("database.sql")
            .map_err(|_| "archive_write_failed")?;
        let mut writer = DumpWriter {
            file: io::BufWriter::new(file),
            bytes: 0,
            hash: md5::Context::new(),
            failed: false,
        };
        let dump = if let Some(sftp) = self.sftp {
            match ispmanager::mysql_access(self.session, database, &self.database_password_for_user)
            {
                Ok((access, _)) => sftp
                    .mysql_dump(&access, &structure, sftp.gzip_pipe_available(), |data| {
                        writer.accept(data) && (self.keep_going)()
                    })
                    .map(|_| ())
                    .map_err(|_| "ispmanager_database_dump_failed"),
                Err(error) => Err(error.code),
            }
        } else {
            Err("ispmanager_sftp_unavailable")
        };
        if dump.is_err() {
            if writer.failed {
                return Err("archive_write_failed");
            }
            if !(self.keep_going)() {
                return Err("stopped_by_user");
            }
            if !structure.is_empty() {
                return Err("ispmanager_database_structure_only_needs_ssh");
            }
            // Same panel fallback as the loose-file exporter. Discard only
            // this unpublished SQL staging file before the new read.
            writer.file.flush().map_err(|_| "archive_write_failed")?;
            writer
                .file
                .get_mut()
                .set_len(0)
                .map_err(|_| "archive_write_failed")?;
            use std::io::Seek;
            writer.file.rewind().map_err(|_| "archive_write_failed")?;
            writer.bytes = 0;
            writer.hash = md5::Context::new();
            let key = ispmanager::database_key(self.session, database)?;
            self.session
                .database_dump(&key, |data| writer.accept(data) && (self.keep_going)())
                .map_err(|_| {
                    if writer.failed {
                        "archive_write_failed"
                    } else {
                        "ispmanager_database_dump_failed"
                    }
                })?;
        }
        writer
            .file
            .flush()
            .and_then(|_| crate::local_fs::sync_file(writer.file.get_ref()))
            .map_err(|_| "archive_write_failed")?;
        let bytes = writer.bytes;
        let hash = format!("{:x}", writer.hash.compute());
        drop(writer.file);
        let mut file = std::fs::File::open(&file_path).map_err(|_| "archive_write_failed")?;
        let mut cancellable = Cancellable {
            reader: &mut file,
            keep_going: self.keep_going,
            bytes: 0,
            on_read: &|_| {},
        };
        archive
            .append(
                &format!("databases/{database}.sql"),
                bytes,
                &hash,
                &mut cancellable,
            )
            .map_err(|error| crate::archive::append_error_code(&error))?;
        std::fs::remove_file(file_path).map_err(|_| "archive_write_failed")?;
        Ok(())
    }
}

fn append_object_bytes(
    archive: &mut ArchiveBuilder,
    category: &str,
    provider: &str,
    content: &[u8],
) -> Result<()> {
    let path = object_target(category, provider).ok_or("invalid_archive_selection")?;
    archive
        .append(
            path.to_str().ok_or("invalid_archive_selection")?,
            content.len() as u64,
            &format!("{:x}", md5::compute(content)),
            &mut &content[..],
        )
        .map_err(|error| crate::archive::append_error_code(&error))
}

struct DumpWriter {
    file: io::BufWriter<std::fs::File>,
    bytes: u64,
    hash: md5::Context,
    failed: bool,
}
impl DumpWriter {
    fn accept(&mut self, data: &[u8]) -> bool {
        if self.file.write_all(data).is_err() {
            self.failed = true;
            return false;
        }
        self.hash.consume(data);
        self.bytes += data.len() as u64;
        true
    }
}

trait FileSource {
    fn stat(&self, path: &str) -> Result<Option<ObjectMeta>>;
    fn list(&self, path: &str) -> Result<Vec<(String, ObjectMeta)>>;
    fn hash(&self, path: &str) -> Result<(u64, String)>;
    fn reader(&self, path: &str) -> Result<Box<dyn Read + '_>>;
}
impl FileSource for SftpConnection {
    fn stat(&self, path: &str) -> Result<Option<ObjectMeta>> {
        self.lstat(path)
            .map_err(|_| "ispmanager_source_unavailable")
    }
    fn list(&self, path: &str) -> Result<Vec<(String, ObjectMeta)>> {
        self.read_dir(path)
            .map_err(|_| "ispmanager_source_unavailable")
    }
    fn hash(&self, path: &str) -> Result<(u64, String)> {
        self.md5(path).map_err(source_read_error)
    }
    fn reader(&self, path: &str) -> Result<Box<dyn Read + '_>> {
        self.open_read(path)
            .map(|r| Box::new(r) as Box<dyn Read>)
            .map_err(source_read_error)
    }
}

fn source_read_error(error: SftpReadError) -> &'static str {
    match error {
        SftpReadError::NotFound => "archive_source_missing",
        SftpReadError::PermissionDenied => "archive_source_access_denied",
        SftpReadError::Failed(_) => "ispmanager_source_unavailable",
    }
}

fn append_files(
    archive: &mut ArchiveBuilder,
    source: &impl FileSource,
    root: &str,
    resources: &[BackupResource],
    keep_going: &dyn Fn() -> bool,
    progress: &dyn Fn(ArchiveProgress),
    failed_input: &dyn Fn(&str),
) -> Result<()> {
    progress(ArchiveProgress {
        stage: "scan",
        completed: 0,
        total: None,
    });
    let rules: BTreeMap<&str, &BackupResource> = resources
        .iter()
        .filter(|r| r.category == "files")
        .map(|r| (r.provider_id.as_str(), r))
        .collect();
    let mut pending: BTreeMap<String, Option<ObjectMeta>> = rules
        .values()
        .filter(|r| r.rule == "include")
        .map(|r| (r.provider_id.clone(), None))
        .collect();
    let mut ancestors = BTreeSet::new();
    for path in pending.keys() {
        let relative = path
            .strip_prefix(root.trim_end_matches('/'))
            .ok_or("invalid_archive_selection")?;
        if !relative.is_empty()
            && (!relative.starts_with('/')
                || relative[1..]
                    .split('/')
                    .any(|p| p.is_empty() || p == "." || p == ".."))
        {
            return Err("invalid_archive_selection");
        }
        let mut parent = path.as_str();
        while let Some((next, _)) = parent.rsplit_once('/') {
            if next.len() < root.trim_end_matches('/').len() {
                break;
            }
            ancestors.insert(next.to_owned());
            parent = next;
        }
    }
    for parent in ancestors {
        if source
            .stat(&parent)?
            .is_none_or(|entry| entry.kind != "dir")
        {
            return Err("archive_source_special_file");
        }
    }
    let mut visited = BTreeSet::new();
    let mut files = BTreeMap::new();
    let mut directories = Vec::new();
    if source.stat(root)?.is_none_or(|entry| entry.kind != "dir") {
        return Err("ispmanager_source_unavailable");
    }
    while let Some((path, listed)) = pending.pop_first() {
        if !keep_going() {
            return Err("stopped_by_user");
        }
        if !visited.insert(path.clone()) || !included(&path, &rules) {
            continue;
        }
        progress(ArchiveProgress {
            stage: "scan",
            completed: visited.len() as u64,
            total: None,
        });
        if visited.len() > 1_000_000 || path.split('/').count() > 256 {
            return Err("archive_source_limit");
        }
        // READDIR already supplies file type and size. Keep fresh lstat for
        // directories and direct selections; file contents are checked below.
        let entry = match listed {
            Some(entry) if entry.kind == "file" => entry,
            _ => source.stat(&path)?.ok_or("ispmanager_object_missing")?,
        };
        match entry.kind {
            "file" => {
                files.insert(path, entry.size);
            }
            "dir" => {
                for (name, metadata) in source.list(&path)? {
                    if name.is_empty()
                        || name == "."
                        || name == ".."
                        || name.contains(['/', '\\'])
                        || name.chars().any(char::is_control)
                    {
                        return Err("invalid_archive_source_name");
                    }
                    pending
                        .entry(format!("{}/{name}", path.trim_end_matches('/')))
                        .or_insert(Some(metadata));
                }
                directories.push(path);
            }
            "symlink" => archive
                .omit(
                    &archive_file_member(root, &path)?,
                    ArchiveOmissionKind::Symlink,
                    ArchiveOmissionReason::SymbolicLinkNotFollowed,
                )
                .map_err(|error| crate::archive::append_error_code(&error))?,
            _ => archive
                .omit(
                    &archive_file_member(root, &path)?,
                    ArchiveOmissionKind::Special,
                    ArchiveOmissionReason::SpecialFileUnsupported,
                )
                .map_err(|error| crate::archive::append_error_code(&error))?,
        }
    }
    for path in &directories {
        archive
            .append_directory(&archive_file_member(root, path)?)
            .map_err(|error| crate::archive::append_error_code(&error))?;
    }
    let mut total = files
        .values()
        .try_fold(0_u64, |sum, size| sum.checked_add(*size))
        .ok_or("archive_source_limit")?;
    let mut completed = 0;
    progress(ArchiveProgress {
        stage: "files",
        completed,
        total: Some(total),
    });
    for (path, expected_size) in files {
        let member = archive_file_member(root, &path)?;
        let input_error = |error| {
            failed_input(&member);
            error
        };
        let (size, hash) = source.hash(&path).map_err(input_error)?;
        if size != expected_size {
            // Listing is not a content snapshot. Bind this member to its
            // current verified read, while retaining the second-read hash check.
            total = total
                .checked_sub(expected_size)
                .and_then(|remaining| remaining.checked_add(size))
                .ok_or("archive_source_limit")?;
            progress(ArchiveProgress {
                stage: "files",
                completed,
                total: Some(total),
            });
        }
        let mut reader = source.reader(&path).map_err(input_error)?;
        let mut cancellable = Cancellable {
            reader: &mut reader,
            keep_going,
            bytes: 0,
            on_read: &|bytes| {
                progress(ArchiveProgress {
                    stage: "files",
                    completed: completed + bytes.min(size),
                    total: Some(total),
                })
            },
        };
        archive
            .append(&member, size, &hash, &mut cancellable)
            .map_err(|error| input_error(crate::archive::append_error_code(&error)))?;
        completed += size;
        progress(ArchiveProgress {
            stage: "files",
            completed,
            total: Some(total),
        });
    }
    // A disappearing selected tree is not an empty archive.
    for path in directories {
        if source.stat(&path)?.is_none_or(|entry| entry.kind != "dir") {
            return Err("ispmanager_source_unavailable");
        }
    }
    Ok(())
}

fn archive_file_member(root: &str, path: &str) -> Result<String> {
    let relative = path
        .strip_prefix(root.trim_end_matches('/'))
        .ok_or("invalid_archive_selection")?;
    if relative.is_empty() {
        return Ok("files".into());
    }
    if !relative.starts_with('/') {
        return Err("invalid_archive_selection");
    }
    Ok(format!("files{relative}"))
}

fn included(path: &str, rules: &BTreeMap<&str, &BackupResource>) -> bool {
    let mut at = path;
    loop {
        if let Some(rule) = rules.get(at) {
            if at == path || rule.kind == "dir" {
                return rule.rule == "include";
            }
        }
        let Some((parent, _)) = at.rsplit_once('/') else {
            return false;
        };
        if parent.is_empty() {
            return rules
                .get("/")
                .is_some_and(|r| r.rule == "include" && r.kind == "dir");
        }
        at = parent;
    }
}

struct Cancellable<'a, R> {
    reader: &'a mut R,
    keep_going: &'a dyn Fn() -> bool,
    bytes: u64,
    on_read: &'a dyn Fn(u64),
}
impl<R: Read> Read for Cancellable<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if !(self.keep_going)() {
            return Err(io::Error::other("archive cancelled"));
        }
        let count = self.reader.read(buffer)?;
        self.bytes += count as u64;
        (self.on_read)(self.bytes);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Source(BTreeMap<String, (&'static str, Vec<u8>)>);
    impl FileSource for Source {
        fn stat(&self, path: &str) -> Result<Option<ObjectMeta>> {
            Ok(self.0.get(path).map(|(kind, data)| ObjectMeta {
                kind,
                size: data.len() as u64,
                modified: Some(0),
            }))
        }
        fn list(&self, path: &str) -> Result<Vec<(String, ObjectMeta)>> {
            Ok(self
                .0
                .iter()
                .filter_map(|(name, (kind, data))| {
                    let (parent, leaf) = name.rsplit_once('/')?;
                    (parent == path).then(|| {
                        (
                            leaf.to_owned(),
                            ObjectMeta {
                                kind,
                                size: data.len() as u64,
                                modified: Some(0),
                            },
                        )
                    })
                })
                .collect())
        }
        fn hash(&self, path: &str) -> Result<(u64, String)> {
            let data = &self.0.get(path).ok_or("missing")?.1;
            Ok((data.len() as u64, format!("{:x}", md5::compute(data))))
        }
        fn reader(&self, path: &str) -> Result<Box<dyn Read + '_>> {
            Ok(Box::new(self.0.get(path).ok_or("missing")?.1.as_slice()))
        }
    }
    fn resource(path: &str, kind: &str, rule: &str) -> BackupResource {
        BackupResource {
            category: "files".into(),
            provider_id: path.into(),
            kind: kind.into(),
            rule: rule.into(),
        }
    }

    #[test]
    fn volatile_panel_objects_are_checked_before_large_file_inputs() {
        assert_eq!(
            input_stages(true),
            vec![InputStage::Objects, InputStage::Files]
        );
    }
    fn build(source: &impl FileSource, rules: &[BackupResource]) -> Result<Vec<String>> {
        build_with_progress(source, rules, &|_| {})
    }
    fn build_with_progress(
        source: &impl FileSource,
        rules: &[BackupResource],
        progress: &dyn Fn(ArchiveProgress),
    ) -> Result<Vec<String>> {
        build_with_observers(source, rules, progress, &|_| {})
    }
    fn build_with_observers(
        source: &impl FileSource,
        rules: &[BackupResource],
        progress: &dyn Fn(ArchiveProgress),
        failed_input: &dyn Fn(&str),
    ) -> Result<Vec<String>> {
        Ok(
            build_archive_with_observers(source, rules, progress, failed_input)?
                .members
                .into_iter()
                .map(|member| member.path)
                .collect(),
        )
    }
    fn build_archive_with_observers(
        source: &impl FileSource,
        rules: &[BackupResource],
        progress: &dyn Fn(ArchiveProgress),
        failed_input: &dyn Fn(&str),
    ) -> Result<crate::archive::CompleteArchive> {
        let root = std::env::temp_dir().join(format!(
            "qadren-archive-source-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let result = (|| {
            let mut archive = ArchiveBuilder::new(&root, 1024 * 1024).unwrap();
            append_files(
                &mut archive,
                source,
                "/home",
                rules,
                &|| true,
                progress,
                failed_input,
            )?;
            Ok(archive.finish().unwrap())
        })();
        std::fs::remove_dir_all(&root).unwrap();
        result
    }
    #[test]
    fn archive_failure_identifies_the_input_without_changing_the_error() {
        struct Missing(Source);
        impl FileSource for Missing {
            fn stat(&self, path: &str) -> Result<Option<ObjectMeta>> {
                self.0.stat(path)
            }
            fn list(&self, path: &str) -> Result<Vec<(String, ObjectMeta)>> {
                self.0.list(path)
            }
            fn hash(&self, _path: &str) -> Result<(u64, String)> {
                Err("archive_source_missing")
            }
            fn reader(&self, path: &str) -> Result<Box<dyn Read + '_>> {
                self.0.reader(path)
            }
        }
        let source = Missing(Source(BTreeMap::from([
            ("/home".into(), ("dir", vec![])),
            ("/home/message".into(), ("file", b"message".to_vec())),
        ])));
        let input = std::cell::RefCell::new(None);
        let result = build_with_observers(
            &source,
            &[resource("/home", "dir", "include")],
            &|_| {},
            &|path| {
                *input.borrow_mut() = Some(path.to_owned());
            },
        );
        assert_eq!(result, Err("archive_source_missing"));
        assert_eq!(*input.borrow(), Some("files/message".into()));
    }

    #[test]
    fn archive_failure_preserves_missing_and_access_error_classes() {
        assert_eq!(
            source_read_error(SftpReadError::NotFound),
            "archive_source_missing"
        );
        assert_eq!(
            source_read_error(SftpReadError::PermissionDenied),
            "archive_source_access_denied"
        );
        assert_eq!(
            source_read_error(SftpReadError::Failed("private detail".into())),
            "ispmanager_source_unavailable"
        );
    }

    #[test]
    fn midstream_source_read_failure_is_not_reported_as_a_destination_write_failure() {
        struct BrokenReader;
        impl Read for BrokenReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("private transport detail"))
            }
        }
        struct Broken(Source);
        impl FileSource for Broken {
            fn stat(&self, path: &str) -> Result<Option<ObjectMeta>> {
                self.0.stat(path)
            }
            fn list(&self, path: &str) -> Result<Vec<(String, ObjectMeta)>> {
                self.0.list(path)
            }
            fn hash(&self, path: &str) -> Result<(u64, String)> {
                self.0.hash(path)
            }
            fn reader(&self, _path: &str) -> Result<Box<dyn Read + '_>> {
                Ok(Box::new(BrokenReader))
            }
        }
        let source = Broken(Source(BTreeMap::from([
            ("/home".into(), ("dir", vec![])),
            ("/home/message".into(), ("file", b"message".to_vec())),
        ])));
        assert_eq!(
            build(&source, &[resource("/home", "dir", "include")]),
            Err("archive_source_read_failed")
        );
    }

    #[test]
    fn file_size_can_change_after_listing_before_a_stable_verified_read() {
        struct StaleListing(Source);
        impl FileSource for StaleListing {
            fn stat(&self, path: &str) -> Result<Option<ObjectMeta>> {
                self.0.stat(path)
            }
            fn list(&self, path: &str) -> Result<Vec<(String, ObjectMeta)>> {
                let mut entries = self.0.list(path)?;
                for (_, meta) in &mut entries {
                    if meta.kind == "file" {
                        meta.size = 10;
                    }
                }
                Ok(entries)
            }
            fn hash(&self, path: &str) -> Result<(u64, String)> {
                self.0.hash(path)
            }
            fn reader(&self, path: &str) -> Result<Box<dyn Read + '_>> {
                self.0.reader(path)
            }
        }
        for size in [4, 24] {
            let source = StaleListing(Source(BTreeMap::from([
                ("/home".into(), ("dir", vec![])),
                ("/home/file".into(), ("file", vec![b'x'; size])),
            ])));
            let reports = std::cell::RefCell::new(Vec::new());
            let members =
                build_with_progress(&source, &[resource("/home", "dir", "include")], &|value| {
                    reports.borrow_mut().push(value)
                })
                .expect("a stable read must not fail because listing metadata is old");
            assert!(members.contains(&"files/file".into()));
            assert_eq!(
                reports.borrow().last(),
                Some(&ArchiveProgress {
                    stage: "files",
                    completed: size as u64,
                    total: Some(size as u64),
                })
            );
        }
    }

    #[test]
    fn directory_metadata_avoids_a_remote_stat_for_every_listed_file() {
        struct Counted {
            source: Source,
            stats: std::cell::Cell<usize>,
        }
        impl FileSource for Counted {
            fn stat(&self, path: &str) -> Result<Option<ObjectMeta>> {
                self.stats.set(self.stats.get() + 1);
                self.source.stat(path)
            }
            fn list(&self, path: &str) -> Result<Vec<(String, ObjectMeta)>> {
                self.source.list(path)
            }
            fn hash(&self, path: &str) -> Result<(u64, String)> {
                self.source.hash(path)
            }
            fn reader(&self, path: &str) -> Result<Box<dyn Read + '_>> {
                self.source.reader(path)
            }
        }
        let mut entries = BTreeMap::from([("/home".into(), ("dir", vec![]))]);
        for index in 0..64 {
            entries.insert(
                format!("/home/item-{index:03}"),
                ("file", b"verified".to_vec()),
            );
        }
        let source = Counted {
            source: Source(entries),
            stats: std::cell::Cell::new(0),
        };
        let paths =
            build_with_progress(&source, &[resource("/home", "dir", "include")], &|_| {}).unwrap();
        assert_eq!(paths.len(), 65);
        assert!(
            source.stats.get() <= 3,
            "directory metadata must bound stat round trips independently of file count"
        );
    }

    #[test]
    fn file_progress_has_unknown_scan_total_then_measured_bytes() {
        let source = Source(BTreeMap::from([
            ("/home".into(), ("dir", vec![])),
            ("/home/a".into(), ("file", vec![b'x'; 128 * 1024])),
            ("/home/b".into(), ("file", b"data".to_vec())),
        ]));
        let progress = std::cell::RefCell::new(Vec::new());
        build_with_progress(&source, &[resource("/home", "dir", "include")], &|p| {
            progress.borrow_mut().push(p)
        })
        .unwrap();
        let progress = progress.into_inner();
        assert!(progress
            .iter()
            .any(|p| p.stage == "scan" && p.completed > 0 && p.total.is_none()));
        let files: Vec<_> = progress.iter().filter(|p| p.stage == "files").collect();
        assert!(files
            .iter()
            .any(|p| p.completed > 0 && p.completed < 128 * 1024));
        assert_eq!(
            files.last().copied(),
            Some(&ArchiveProgress {
                stage: "files",
                completed: 128 * 1024 + 4,
                total: Some(128 * 1024 + 4)
            })
        );
    }

    #[test]
    fn nearest_rule_keeps_nested_inclusion_and_hidden_files() {
        let source = Source(BTreeMap::from([
            ("/home".into(), ("dir", vec![])),
            ("/home/.hidden".into(), ("file", b"hidden".to_vec())),
            ("/home/skip".into(), ("dir", vec![])),
            ("/home/skip/yes".into(), ("file", b"yes".to_vec())),
            ("/home/skip/no".into(), ("file", b"no".to_vec())),
            ("/home/empty".into(), ("dir", vec![])),
        ]));
        assert_eq!(
            build(
                &source,
                &[
                    resource("/home", "dir", "include"),
                    resource("/home/skip", "dir", "exclude"),
                    resource("/home/skip/yes", "file", "include")
                ]
            )
            .unwrap(),
            vec!["files", "files/empty", "files/.hidden", "files/skip/yes"]
        );
    }
    #[test]
    fn nested_links_and_special_files_do_not_fail_the_archive() {
        let source = Source(BTreeMap::from([
            ("/home".into(), ("dir", vec![])),
            ("/home/keep".into(), ("file", b"keep".to_vec())),
            ("/home/link".into(), ("symlink", vec![])),
            ("/home/socket".into(), ("other", vec![])),
        ]));
        let archive = build_archive_with_observers(
            &source,
            &[resource("/home", "dir", "include")],
            &|_| {},
            &|_| {},
        )
        .unwrap();
        assert_eq!(
            archive
                .members
                .iter()
                .map(|member| member.path.as_str())
                .collect::<Vec<_>>(),
            vec!["files", "files/keep"]
        );
        assert_eq!(
            archive.omissions,
            vec![
                crate::archive::ArchiveOmission {
                    path: "files/link".into(),
                    kind: ArchiveOmissionKind::Symlink,
                    reason: ArchiveOmissionReason::SymbolicLinkNotFollowed,
                },
                crate::archive::ArchiveOmission {
                    path: "files/socket".into(),
                    kind: ArchiveOmissionKind::Special,
                    reason: ArchiveOmissionReason::SpecialFileUnsupported,
                },
            ]
        );
    }
    #[test]
    fn direct_selection_cannot_traverse_a_symlink_ancestor() {
        let source = Source(BTreeMap::from([
            ("/home".into(), ("dir", vec![])),
            ("/home/link".into(), ("symlink", vec![])),
            (
                "/home/link/secret".into(),
                ("file", b"outside root".to_vec()),
            ),
        ]));
        assert_eq!(
            build(&source, &[resource("/home/link/secret", "file", "include")]),
            Err("archive_source_special_file")
        );
    }
    #[test]
    fn missing_selected_file_is_not_an_empty_success() {
        let source = Source(BTreeMap::from([("/home".into(), ("dir", vec![]))]));
        assert_eq!(
            build(&source, &[resource("/home/missing", "file", "include")]),
            Err("ispmanager_object_missing")
        );
    }
}
