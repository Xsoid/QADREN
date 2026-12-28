//! Durable publication of a complete multi-volume archive. Source adapters
//! build private staging files; only this module changes the public copy.
use crate::archive::{ArchiveBuilder, ArchiveOptions, ArchiveProgress};
use crate::ispmanager_execution::{publish_backup_file, BackupPublishMode, DatabaseExportTiming};
use crate::job_execution::{execute_rule_delete_in, local_root_identity_key, valid_job_id};
use crate::jobs::JobStore;
use crate::local_fs::{LocalError, LocalFilesystem};
use crate::model::JobState;
use crate::registry::{
    valid_archive_set_directory, ArchivePublication, ArchiveStaging, Registry, Scenario,
    ScenarioRun,
};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub type Result<T> = std::result::Result<T, &'static str>;

pub struct ArchiveRun<'a> {
    pub registry_path: &'a Path,
    pub jobs_path: &'a Path,
    pub run: &'a ScenarioRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveOutcome {
    Published,
    Unchanged,
}

impl ArchiveRun<'_> {
    /// The callback writes selected source objects only. It never publishes
    /// or deletes a destination. A resumed prepared run does not read sources.
    pub fn execute(
        &self,
        build: impl FnOnce(&mut ArchiveBuilder, &Path) -> Result<()>,
        keep_going: &dyn Fn() -> bool,
    ) -> Result<ArchiveOutcome> {
        self.execute_with_progress(build, keep_going, &|_| {})
    }

    pub fn execute_with_progress(
        &self,
        build: impl FnOnce(&mut ArchiveBuilder, &Path) -> Result<()>,
        keep_going: &dyn Fn() -> bool,
        progress: &dyn Fn(ArchiveProgress),
    ) -> Result<ArchiveOutcome> {
        let registry = Registry::open(self.registry_path).map_err(|_| "registry_unavailable")?;
        let scenario = self.scenario(&registry)?;
        let root = Path::new(&scenario.right_root)
            .parent()
            .ok_or("invalid_archive_root")?;
        let destination = LocalFilesystem::open(root).map_err(|_| "local_root_unavailable")?;
        let identity =
            local_root_identity_key(&destination).map_err(|_| "local_root_unavailable")?;
        let options = registry
            .archive_options(&scenario.id, scenario.revision)
            .map_err(|_| "registry_unavailable")?
            .ok_or("archive_disabled")?;
        let mut store = JobStore::open(self.jobs_path).map_err(|_| "job_store_unavailable")?;
        // Uncertain effects in the archive namespace must be reconciled.
        // A bound, disjoint loose-file copy stays UNKNOWN without blocking it.
        for attempt in store
            .unresolved_attempts()
            .map_err(|_| "job_store_unavailable")?
        {
            let job = store
                .get(&attempt.job_id)
                .map_err(|_| "job_store_unavailable")?
                .ok_or("job_store_unavailable")?;
            if job.scenario_id.as_deref() == Some(&scenario.id)
                && !disjoint_loose_copy(&registry, &scenario, &job, &attempt)?
            {
                return Err("archive_outcome_unknown");
            }
        }
        // A crash during source reads has no public effect. Discard only
        // journaled private directories whose root and inode still match.
        for staging in registry
            .archive_staging(&scenario.id)
            .map_err(|_| "registry_unavailable")?
        {
            if staging.root_identity == identity
                && registry
                    .archive_publication(&staging.run_id)
                    .map_err(|_| "registry_unavailable")?
                    .is_none()
            {
                clear_owned_staging(&registry, &staging, root)?;
            }
        }
        let previous = registry
            .previous_archive_publications(&scenario.id, &self.run.id)
            .map_err(|_| "registry_unavailable")?;
        let mut publication = match registry
            .archive_publication(&self.run.id)
            .map_err(|_| "registry_unavailable")?
        {
            Some(value) => value,
            None => {
                if !keep_going() {
                    return Err("stopped_by_user");
                }
                let staging = create_staging(&destination, root, &self.run.id)?;
                let ownership = ArchiveStaging {
                    run_id: self.run.id.clone(),
                    scenario_id: scenario.id.clone(),
                    root_identity: identity.clone(),
                    path: staging.to_string_lossy().into_owned(),
                    identity: local_root_identity_key(
                        &LocalFilesystem::open(&staging)
                            .map_err(|_| "archive_staging_unavailable")?,
                    )
                    .map_err(|_| "archive_staging_unavailable")?,
                };
                registry
                    .record_archive_staging(&ownership)
                    .map_err(|_| "registry_unavailable")?;
                let mut builder = ArchiveBuilder::new(&staging, options.volume_bytes())
                    .map_err(|_| "archive_write_failed")?;
                if let Err(error) = build(&mut builder, &staging) {
                    drop(builder);
                    clear_owned_staging(&registry, &ownership, root)?;
                    return Err(error);
                }
                let archive = match builder.finish() {
                    Ok(archive) => archive,
                    Err(_) => {
                        clear_owned_staging(&registry, &ownership, root)?;
                        return Err("archive_write_failed");
                    }
                };
                // Known content plus unchanged destination revisions avoids
                // reading the old archive on each run. Metadata alone is not
                // used to establish the original content proof.
                if let Some(old) = previous
                    .iter()
                    .rev()
                    .find(|old| old.published)
                    .filter(|old| {
                        old.published && old.root_identity == identity && old.archive == archive
                    })
                {
                    if destination_unchanged(&destination, old) {
                        let mut current = old.clone();
                        self.preserve_manifests(
                            &registry,
                            &mut store,
                            &destination,
                            &scenario,
                            &mut current,
                            &previous,
                            &staging,
                            options,
                        )?;
                        clear_owned_staging(&registry, &ownership, root)?;
                        self.cleanup(
                            &registry,
                            &mut store,
                            &destination,
                            &scenario,
                            &current,
                            &previous,
                        )?;
                        return Ok(ArchiveOutcome::Unchanged);
                    }
                }
                let value = ArchivePublication {
                    run_id: self.run.id.clone(),
                    scenario_id: scenario.id.clone(),
                    revision: scenario.revision,
                    root_identity: identity.clone(),
                    staging: staging.to_string_lossy().into_owned(),
                    set_directory: Some(archive_set_directory(
                        &destination,
                        chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()),
                    )?),
                    destination_versions: BTreeMap::new(),
                    archive,
                    published: false,
                    cleaned: false,
                    retiring: false,
                };
                registry
                    .prepare_archive_publication(&value)
                    .map_err(|_| "registry_unavailable")?;
                value
            }
        };
        if publication.root_identity != identity
            || publication.scenario_id != scenario.id
            || publication.revision != scenario.revision
        {
            return Err("archive_root_changed");
        }
        if !publication.published {
            let total = publication
                .archive
                .volumes
                .iter()
                .try_fold(0_u64, |sum, volume| sum.checked_add(volume.bytes))
                .ok_or("archive_source_limit")?;
            let mut completed = 0;
            progress(ArchiveProgress {
                stage: "publish",
                completed,
                total: Some(total),
            });
            for (index, volume) in publication.archive.volumes.clone().iter().enumerate() {
                if !keep_going() {
                    return Err("stopped_by_user");
                }
                self.scenario(&registry)?;
                let target = volume_path(&publication, &volume.name)?;
                let job = format!("arc-{}-{index}", self.run.id);
                self.publish(
                    &registry,
                    &mut store,
                    &destination,
                    &scenario,
                    &job,
                    &Path::new(&publication.staging).join(&volume.name),
                    &target,
                    volume.bytes,
                    &volume.md5,
                    false,
                )?;
                let version = verify_file(&destination, &target, volume.bytes, &volume.md5)?;
                publication
                    .destination_versions
                    .insert(target.to_string_lossy().into_owned(), version.clone());
                registry
                    .record_archive_destination_version(
                        &self.run.id,
                        &target.to_string_lossy(),
                        &version,
                    )
                    .map_err(|_| "registry_unavailable")?;
                completed += volume.bytes;
                progress(ArchiveProgress {
                    stage: "publish",
                    completed,
                    total: Some(total),
                });
            }
            progress(ArchiveProgress {
                stage: "finalize",
                completed: 0,
                total: None,
            });
            if !keep_going() {
                return Err("stopped_by_user");
            }
            self.scenario(&registry)?;
            if !volume_versions_unchanged(&destination, &publication) {
                return Err("archive_destination_changed");
            }
            let directory = PathBuf::from(&publication.staging);
            self.preserve_manifests(
                &registry,
                &mut store,
                &destination,
                &scenario,
                &mut publication,
                &previous,
                &directory,
                options,
            )?;
            let bytes = manifest_bytes(&publication)?;
            let staging = directory.join("manifest.json");
            if !staging.exists() {
                write_private(&staging, &bytes)?;
            }
            let hash = format!("{:x}", md5::compute(&bytes));
            self.publish(
                &registry,
                &mut store,
                &destination,
                &scenario,
                &format!("arc-{}-manifest", self.run.id),
                &staging,
                Path::new("manifest.json"),
                bytes.len() as u64,
                &hash,
                true,
            )?;
            let version = verify_file(
                &destination,
                Path::new("manifest.json"),
                bytes.len() as u64,
                &hash,
            )?;
            publication
                .destination_versions
                .insert("manifest.json".into(), version.clone());
            registry
                .record_archive_destination_version(&self.run.id, "manifest.json", &version)
                .map_err(|_| "registry_unavailable")?;
            registry
                .mark_archive_published(&self.run.id)
                .map_err(|_| "registry_unavailable")?;
            publication.published = true;
            clear_run_staging(&registry, &publication, root)?;
        }
        progress(ArchiveProgress {
            stage: "finalize",
            completed: 0,
            total: None,
        });
        self.cleanup(
            &registry,
            &mut store,
            &destination,
            &scenario,
            &publication,
            &previous,
        )?;
        Ok(ArchiveOutcome::Published)
    }

    fn scenario(&self, registry: &Registry) -> Result<Scenario> {
        let reference = &self.run.scenario;
        let active = registry
            .scenario_run(&self.run.id)
            .map_err(|_| "registry_unavailable")?
            .ok_or("scenario_run_unavailable")?;
        if active.scenario != *reference
            || !matches!(active.state.as_str(), "planning" | "executing")
            || active.waiting_reason.as_deref() == Some("archive_stop_requested")
        {
            return Err("stopped_by_user");
        }
        if !registry
            .is_current_scenario_revision(&reference.scenario_id, reference.revision)
            .map_err(|_| "registry_unavailable")?
        {
            return Err("scenario_revision_stale");
        }
        let scenario = registry
            .get_scenario_revision(&reference.scenario_id, reference.revision)
            .map_err(|_| "registry_unavailable")?
            .ok_or("scenario_unavailable")?;
        if !valid_job_id(&self.run.id)
            || !valid_job_id(&scenario.id)
            || registry.scenario_mode(&scenario.id).ok().as_deref() != Some("backup_export")
        {
            return Err("invalid_archive_scope");
        }
        if !registry
            .scenario_source_wins_confirmed(&scenario.id, scenario.revision)
            .map_err(|_| "registry_unavailable")?
        {
            return Err("source_wins_confirmation_required");
        }
        if !crate::storage_access::connection_id_ready(
            registry,
            self.registry_path,
            &scenario.right_connection_id,
        ) {
            return Err("local_scenario_connection_unavailable");
        }
        if !registry
            .get(&scenario.left_connection_id)
            .map_err(|_| "registry_unavailable")?
            .is_some_and(|source| source.enabled && source.adapter == "ispmanager")
        {
            return Err("ispmanager_connection_unavailable");
        }
        Ok(scenario)
    }

    #[allow(clippy::too_many_arguments)]
    fn publish(
        &self,
        registry: &Registry,
        store: &mut JobStore,
        destination: &LocalFilesystem,
        scenario: &Scenario,
        job: &str,
        staging: &Path,
        target: &Path,
        bytes: u64,
        hash: &str,
        replacement: bool,
    ) -> Result<()> {
        if let Some(existing) = store.get(job).map_err(|_| "job_store_unavailable")? {
            return if existing.state == JobState::Completed {
                Ok(())
            } else {
                Err("archive_outcome_unknown")
            };
        }
        if !replacement
            && !matches!(destination.stat(target), Err(LocalError::Io(ref error)) if error.kind() == io::ErrorKind::NotFound)
        {
            return Err("archive_target_exists");
        }
        // Verify the private source before the durable publish. The private
        // directory is not shared with a second producer.
        let parent = staging.parent().ok_or("archive_staging_unavailable")?;
        let local = LocalFilesystem::open(parent).map_err(|_| "archive_staging_unavailable")?;
        verify_file(
            &local,
            Path::new(staging.file_name().ok_or("archive_staging_unavailable")?),
            bytes,
            hash,
        )?;
        publish_backup_file(
            (registry, self.registry_path),
            store,
            destination,
            &scenario.right_connection_id,
            (&scenario.id, scenario.revision),
            job,
            staging,
            (bytes, hash.to_owned()),
            target,
            if replacement {
                BackupPublishMode::ReplaceCurrent
            } else {
                BackupPublishMode::CreateNew
            },
            &mut DatabaseExportTiming::default(),
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn preserve_manifests(
        &self,
        registry: &Registry,
        store: &mut JobStore,
        destination: &LocalFilesystem,
        scenario: &Scenario,
        current: &mut ArchivePublication,
        old: &[ArchivePublication],
        staging: &Path,
        options: ArchiveOptions,
    ) -> Result<()> {
        let retained = retained_publications(options, current, old);
        for previous in retained {
            let mut previous = previous.clone();
            self.preserve_manifest(
                registry,
                store,
                destination,
                scenario,
                &mut previous,
                staging,
            )?;
        }
        self.preserve_manifest(registry, store, destination, scenario, current, staging)
    }

    #[allow(clippy::too_many_arguments)]
    fn preserve_manifest(
        &self,
        registry: &Registry,
        store: &mut JobStore,
        destination: &LocalFilesystem,
        scenario: &Scenario,
        publication: &mut ArchivePublication,
        staging: &Path,
    ) -> Result<()> {
        let target = volume_path(publication, "manifest.json")?;
        let key = target.to_string_lossy().into_owned();
        if let Some(version) = publication.destination_versions.get(&key) {
            return if destination.stat(&target).is_ok_and(|entry| {
                !entry.is_directory && entry.object_revision.as_deref() == Some(version)
            }) {
                Ok(())
            } else {
                Err("archive_destination_changed")
            };
        }
        if !volume_versions_unchanged(destination, publication) {
            return Err("archive_destination_changed");
        }
        let bytes = manifest_bytes(publication)?;
        let source = staging.join(format!("manifest-{}.json", publication.run_id));
        if !source.exists() {
            write_private(&source, &bytes)?;
        }
        let hash = format!("{:x}", md5::compute(&bytes));
        self.publish(
            registry,
            store,
            destination,
            scenario,
            &format!("arc-{}-keep-{}", self.run.id, publication.run_id),
            &source,
            &target,
            bytes.len() as u64,
            &hash,
            false,
        )?;
        let version = verify_file(destination, &target, bytes.len() as u64, &hash)?;
        registry
            .record_archive_destination_version(&publication.run_id, &key, &version)
            .map_err(|_| "registry_unavailable")?;
        publication.destination_versions.insert(key, version);
        Ok(())
    }

    fn cleanup(
        &self,
        registry: &Registry,
        store: &mut JobStore,
        destination: &LocalFilesystem,
        scenario: &Scenario,
        current: &ArchivePublication,
        old: &[ArchivePublication],
    ) -> Result<()> {
        if !destination_unchanged(destination, current) {
            return Err("archive_destination_changed");
        }
        let options = registry
            .archive_options(&scenario.id, scenario.revision)
            .map_err(|_| "registry_unavailable")?
            .ok_or("archive_disabled")?;
        let retained: std::collections::BTreeSet<_> = retained_publications(options, current, old)
            .into_iter()
            .map(|value| value.run_id.as_str())
            .collect();
        for old in old.iter().filter(|old| {
            old.run_id != current.run_id && old.root_identity == current.root_identity
        }) {
            if retained.contains(old.run_id.as_str()) {
                continue;
            }
            // Once eviction starts, a partially deleted copy cannot become a
            // retained copy if a later revision increases the limit.
            registry
                .mark_archive_retiring(&old.run_id)
                .map_err(|_| "registry_unavailable")?;
            let mut artifacts: Vec<_> = old
                .archive
                .volumes
                .iter()
                .enumerate()
                .map(|(index, volume)| {
                    (
                        index.to_string(),
                        volume.name.clone(),
                        volume.bytes,
                        volume.md5.clone(),
                    )
                })
                .collect();
            let manifest = volume_path(old, "manifest.json")?;
            if old
                .destination_versions
                .contains_key(manifest.to_str().ok_or("invalid_archive_scope")?)
            {
                let bytes = manifest_bytes(old)?;
                artifacts.push((
                    "manifest".into(),
                    "manifest.json".into(),
                    bytes.len() as u64,
                    format!("{:x}", md5::compute(&bytes)),
                ));
            }
            for (index, name, bytes, hash) in artifacts {
                self.scenario(registry)?;
                let target = volume_path(old, &name)?;
                match destination.stat(&target) {
                    Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                        continue
                    }
                    Err(_) => return Err("archive_cleanup_failed"),
                    Ok(_) => {}
                }
                verify_file(destination, &target, bytes, &hash)?;
                let trash = destination.capabilities().operations.trash
                    && destination
                        .trash_available(&target)
                        .map_err(|_| "archive_cleanup_failed")?;
                let job = format!("arc-del-{}-{index}", old.run_id);
                let state = execute_rule_delete_in(
                    store,
                    (&scenario.id, scenario.revision),
                    &job,
                    destination,
                    &scenario.right_connection_id,
                    target.to_str().ok_or("invalid_archive_scope")?,
                    bytes,
                    trash,
                    false,
                )
                .map_err(|_| "archive_cleanup_failed")?;
                if state.is_some_and(|state| state != JobState::Completed) {
                    return Err("archive_outcome_unknown");
                }
                // A completed durable receipt must not hide a file recreated
                // after that effect. Keep ownership and stop, without replay.
                match destination.stat(&target) {
                    Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
                    Ok(_) => return Err("archive_destination_changed"),
                    Err(_) => return Err("archive_cleanup_failed"),
                }
            }
            clear_run_staging(
                registry,
                old,
                Path::new(&scenario.right_root)
                    .parent()
                    .ok_or("invalid_archive_root")?,
            )?;
            registry
                .mark_archive_cleaned(&old.run_id)
                .map_err(|_| "registry_unavailable")?;
        }
        Ok(())
    }
}

fn retained_publications<'a>(
    options: ArchiveOptions,
    current: &ArchivePublication,
    old: &'a [ArchivePublication],
) -> Vec<&'a ArchivePublication> {
    old.iter()
        .rev()
        .filter(|old| {
            old.published
                && !old.retiring
                && old.run_id != current.run_id
                && old.root_identity == current.root_identity
        })
        .take(
            options
                .keep_previous()
                .map_or(usize::MAX, |count| count as usize),
        )
        .collect()
}

/// A legacy file copy can target the copy root or its `files/` child. With
/// unchanged endpoints, a normal path outside reserved top-level names cannot
/// overlap archive publication. Never waive an unbound or active attempt.
fn disjoint_loose_copy(
    registry: &Registry,
    scenario: &Scenario,
    job: &crate::jobs::StoredJob,
    attempt: &crate::jobs::UnresolvedAttempt,
) -> Result<bool> {
    if attempt.status != "unknown"
        || !matches!(
            attempt.operation_kind.as_deref(),
            Some("local_copy_new" | "local_copy_replace")
        )
        || attempt.target_connection_id.as_deref() != Some(&scenario.right_connection_id)
    {
        return Ok(false);
    }
    let (Some(revision), Some(path)) = (job.scenario_revision, attempt.target_path.as_deref())
    else {
        return Ok(false);
    };
    if path.is_empty()
        || path.contains(|c: char| c.is_control() || matches!(c, '\\' | ':'))
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Ok(false);
    }
    let first = crate::scenario_planner::name_key(path.split('/').next().unwrap_or(""));
    if first == "archives" || first == "manifest.json" || first.starts_with(".qadren-") {
        return Ok(false);
    }
    let old = registry
        .get_scenario_revision(&scenario.id, revision)
        .map_err(|_| "registry_unavailable")?;
    Ok(old.is_some_and(|old| {
        old.right_connection_id == scenario.right_connection_id
            && old.right_root == scenario.right_root
    }))
}

fn volume_path(publication: &ArchivePublication, name: &str) -> Result<PathBuf> {
    if !valid_job_id(&publication.scenario_id)
        || !valid_job_id(&publication.run_id)
        || (name != "manifest.json"
            && !name.strip_prefix("backup.tar.gz.").is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())
            }))
    {
        return Err("invalid_archive_scope");
    }
    match publication.set_directory.as_deref() {
        Some(directory) if valid_archive_set_directory(directory) => {
            Ok(Path::new("archives").join(directory).join(name))
        }
        Some(_) => Err("invalid_archive_scope"),
        None => Ok(Path::new("archives")
            .join(&publication.scenario_id)
            .join(&publication.run_id)
            .join(name)),
    }
}

fn archive_set_directory(
    destination: &LocalFilesystem,
    instant: chrono::DateTime<chrono::Utc>,
) -> Result<String> {
    let base = instant.format("%Y-%m-%d_%H-%M-%SZ").to_string();
    for number in 1_u32.. {
        let candidate = if number == 1 {
            base.clone()
        } else {
            format!("{base}-{number:02}")
        };
        let relative = Path::new("archives").join(&candidate);
        match destination.stat(&relative) {
            Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(candidate);
            }
            Ok(_) => {}
            Err(_) => return Err("local_root_unavailable"),
        }
    }
    Err("archive_source_limit")
}

fn manifest_bytes(publication: &ArchivePublication) -> Result<Vec<u8>> {
    let volumes = publication.archive.volumes.iter().map(|volume| Ok(serde_json::json!({
        "path": volume_path(publication, &volume.name)?, "bytes": volume.bytes, "md5": volume.md5
    }))).collect::<Result<Vec<_>>>()?;
    serde_json::to_vec_pretty(&serde_json::json!({
        "format": "qadren-backup-archive/1", "scenario_id": publication.scenario_id, "revision": publication.revision,
        "archive_format": publication.archive.format, "volume_bytes": publication.archive.volume_bytes,
        "volumes": volumes, "members": publication.archive.members,
        "omissions": publication.archive.omissions,
        "restore": "Concatenate volumes in manifest order, then extract the resulting tar.gz. All volumes are required."
    })).map_err(|_| "archive_manifest_failed")
}

fn destination_unchanged(destination: &LocalFilesystem, publication: &ArchivePublication) -> bool {
    let saved_manifest = volume_path(publication, "manifest.json")
        .ok()
        .is_some_and(|path| {
            publication
                .destination_versions
                .contains_key(&path.to_string_lossy().into_owned())
        });
    publication.destination_versions.len()
        == publication.archive.volumes.len() + 1 + usize::from(saved_manifest)
        && publication
            .destination_versions
            .iter()
            .all(|(path, version)| {
                destination.stat(Path::new(path)).is_ok_and(|entry| {
                    !entry.is_directory && entry.object_revision.as_deref() == Some(version)
                })
            })
}

struct DigestWriter {
    context: md5::Context,
    bytes: u64,
}
impl Write for DigestWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.context.consume(data);
        self.bytes += data.len() as u64;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn verify_file(local: &LocalFilesystem, path: &Path, bytes: u64, md5: &str) -> Result<String> {
    let before = local
        .stat(path)
        .map_err(|_| "archive_verification_failed")?;
    if before.is_directory || before.size != bytes {
        return Err("archive_verification_failed");
    }
    let mut digest = DigestWriter {
        context: md5::Context::new(),
        bytes: 0,
    };
    local
        .read_to_writer(path, &mut digest)
        .map_err(|_| "archive_verification_failed")?;
    let after = local
        .stat(path)
        .map_err(|_| "archive_verification_failed")?;
    if digest.bytes != bytes
        || format!("{:x}", digest.context.compute()) != md5
        || after.object_revision != before.object_revision
    {
        return Err("archive_verification_failed");
    }
    after.object_revision.ok_or("archive_verification_failed")
}

fn create_staging(destination: &LocalFilesystem, root: &Path, run: &str) -> Result<PathBuf> {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| "archive_staging_unavailable")?
        .as_nanos();
    let path = root.join(format!(".qadren-archive-{run}-{nonce}"));
    destination
        .create_directory(Path::new(
            path.file_name().ok_or("archive_staging_unavailable")?,
        ))
        .map_err(|_| "archive_staging_unavailable")?;
    if local_root_identity_key(destination).map_err(|_| "archive_staging_unavailable")?
        != local_root_identity_key(
            &LocalFilesystem::open(root).map_err(|_| "archive_staging_unavailable")?,
        )
        .map_err(|_| "archive_staging_unavailable")?
    {
        return Err("archive_root_changed");
    }
    Ok(path)
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let directory =
        crate::archive::PrivateDirectory::open(path.parent().ok_or("archive_write_failed")?)
            .map_err(|_| "archive_write_failed")?;
    let mut file = directory
        .create(
            path.file_name()
                .and_then(|n| n.to_str())
                .ok_or("archive_write_failed")?,
        )
        .map_err(|_| "archive_write_failed")?;
    file.write_all(bytes)
        .and_then(|_| crate::local_fs::sync_file(&file))
        .map_err(|_| "archive_write_failed")
}

fn clear_run_staging(
    registry: &Registry,
    publication: &ArchivePublication,
    root: &Path,
) -> Result<()> {
    for staging in registry
        .archive_staging(&publication.scenario_id)
        .map_err(|_| "registry_unavailable")?
    {
        if staging.run_id == publication.run_id
            && staging.root_identity == publication.root_identity
        {
            clear_owned_staging(registry, &staging, root)?;
        }
    }
    Ok(())
}

fn clear_owned_staging(registry: &Registry, staging: &ArchiveStaging, root: &Path) -> Result<()> {
    let path = Path::new(&staging.path);
    if path.parent() != Some(root)
        || !path.file_name().is_some_and(|name| {
            name.to_string_lossy()
                .starts_with(&format!(".qadren-archive-{}-", staging.run_id))
        })
    {
        return Err("archive_staging_unavailable");
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err("archive_staging_unavailable"),
        Ok(_) => {
            let local = LocalFilesystem::open(path).map_err(|_| "archive_staging_unavailable")?;
            if local_root_identity_key(&local).map_err(|_| "archive_staging_unavailable")?
                != staging.identity
            {
                return Err("archive_staging_unavailable");
            }
            LocalFilesystem::open(root)
                .map_err(|_| "archive_staging_unavailable")?
                .delete_directory_tree(Path::new(
                    path.file_name().ok_or("archive_staging_unavailable")?,
                ))
                .map_err(|_| "archive_staging_unavailable")?;
        }
    }
    forget_archive_staging_after_absence(registry, staging, root)
}

fn forget_archive_staging_after_absence(
    registry: &Registry,
    staging: &ArchiveStaging,
    root: &Path,
) -> Result<()> {
    let path = Path::new(&staging.path);
    if path.parent() != Some(root) {
        return Err("archive_staging_unavailable");
    }
    let leaf = Path::new(path.file_name().ok_or("archive_staging_unavailable")?);
    match LocalFilesystem::open(root)
        .map_err(|_| "archive_staging_unavailable")?
        .stat(leaf)
    {
        Err(LocalError::Io(error)) if error.kind() == io::ErrorKind::NotFound => registry
            .forget_archive_staging(&staging.run_id)
            .map_err(|_| "registry_unavailable"),
        _ => Err("archive_staging_unavailable"),
    }
}

fn volume_versions_unchanged(
    destination: &LocalFilesystem,
    publication: &ArchivePublication,
) -> bool {
    publication.archive.volumes.iter().all(|volume| {
        let Ok(path) = volume_path(publication, &volume.name) else {
            return false;
        };
        let Some(version) = publication
            .destination_versions
            .get(&path.to_string_lossy().into_owned())
        else {
            return false;
        };
        destination.stat(&path).is_ok_and(|entry| {
            !entry.is_directory
                && entry.size == volume.bytes
                && entry.object_revision.as_deref() == Some(version)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::ArchiveOptions;
    use crate::model::{DeletionMode, ScenarioReference};
    use crate::registry::{BackupResource, BackupScenarioDraft};

    struct Fixture {
        directory: PathBuf,
        copy: PathBuf,
        registry: PathBuf,
        jobs: PathBuf,
        scenario: String,
    }
    impl Fixture {
        fn new(mode: DeletionMode) -> Self {
            Self::with_retention(mode, Some(0))
        }
        fn with_retention(mode: DeletionMode, keep: Option<u32>) -> Self {
            Self::with_destination(mode, keep, None)
        }
        fn with_destination(mode: DeletionMode, keep: Option<u32>, root: Option<&Path>) -> Self {
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let directory = std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!(
                    "qadren-archive-execution-{}-{:?}-{nonce}",
                    std::process::id(),
                    std::thread::current().id()
                ));
            std::fs::create_dir_all(&directory).unwrap();
            let copy = root.map_or_else(
                || directory.join("copy"),
                |root| root.join(directory.file_name().unwrap()),
            );
            std::fs::create_dir(&copy).unwrap();
            let registry = directory.join("registry.sqlite3");
            let jobs = directory.join("jobs.sqlite3");
            let db = Registry::open(&registry).unwrap();
            let source = db
                .add_ispmanager("Panel", "https://panel.example.test/ispmgr")
                .unwrap();
            let destination = db.ensure_local_computer("Mac").unwrap();
            let resources = [BackupResource {
                category: "databases".into(),
                provider_id: "example".into(),
                kind: "object".into(),
                rule: "include".into(),
            }];
            let scenario = db
                .create_backup_scenario_with_archive(
                    BackupScenarioDraft {
                        name: "Archive",
                        source_connection_id: &source,
                        destination_connection_id: &destination,
                        destination_root: copy.to_str().unwrap(),
                        source_root: "/home/example",
                        resources: &resources,
                        deletion_mode: mode,
                    },
                    Some(
                        ArchiveOptions::try_from(1024 * 1024)
                            .unwrap()
                            .with_retention(keep),
                    ),
                )
                .unwrap();
            db.confirm_scenario_source_wins(&scenario, 1).unwrap();
            Self {
                directory,
                copy,
                registry,
                jobs,
                scenario,
            }
        }
        fn run(&self) -> ScenarioRun {
            let registry = Registry::open(&self.registry).unwrap();
            let revision = registry
                .list_scenarios()
                .unwrap()
                .into_iter()
                .find(|scenario| scenario.id == self.scenario)
                .unwrap()
                .revision;
            let id = registry
                .begin_manual_planning_run(&ScenarioReference {
                    scenario_id: self.scenario.clone(),
                    revision,
                })
                .unwrap();
            registry.scenario_run(&id).unwrap().unwrap()
        }
        fn execute(&self, run: &ScenarioRun, data: &[u8]) -> Result<ArchiveOutcome> {
            ArchiveRun {
                registry_path: &self.registry,
                jobs_path: &self.jobs,
                run,
            }
            .execute(
                |archive, _| {
                    archive
                        .append(
                            "databases/example.sql",
                            data.len() as u64,
                            &format!("{:x}", md5::compute(data)),
                            &mut &data[..],
                        )
                        .map_err(|_| "archive_input_failed")
                },
                &|| true,
            )
        }
        fn finish(&self, run: &ScenarioRun) {
            Registry::open(&self.registry)
                .unwrap()
                .finish_scenario_run(&run.id, "completed", None)
                .unwrap();
        }
        fn publication(&self, run: &ScenarioRun) -> ArchivePublication {
            Registry::open(&self.registry)
                .unwrap()
                .archive_publication(&run.id)
                .unwrap()
                .unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            if !self.copy.starts_with(&self.directory) {
                let _ = std::fs::remove_dir_all(&self.copy);
            }
            let _ = std::fs::remove_dir_all(&self.directory);
        }
    }

    #[test]
    fn published_manifest_discloses_typed_omissions() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        let outcome = ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run: &run,
        }
        .execute(
            |archive, _| {
                archive
                    .omit(
                        "files/link",
                        crate::archive::ArchiveOmissionKind::Symlink,
                        crate::archive::ArchiveOmissionReason::SymbolicLinkNotFollowed,
                    )
                    .map_err(|_| "archive_input_failed")?;
                archive
                    .append(
                        "files/keep",
                        4,
                        &format!("{:x}", md5::compute(b"keep")),
                        &mut &b"keep"[..],
                    )
                    .map_err(|_| "archive_input_failed")
            },
            &|| true,
        )
        .unwrap();
        assert_eq!(outcome, ArchiveOutcome::Published);
        let manifest: serde_json::Value =
            serde_json::from_slice(&manifest_bytes(&fixture.publication(&run)).unwrap()).unwrap();
        assert_eq!(
            manifest["omissions"],
            serde_json::json!([{
                "path": "files/link",
                "kind": "symlink",
                "reason": "symbolic_link_not_followed"
            }])
        );
    }

    #[test]
    fn interrupted_build_recovers_owned_staging() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        let _ = std::panic::catch_unwind(|| {
            ArchiveRun {
                registry_path: &fixture.registry,
                jobs_path: &fixture.jobs,
                run: &run,
            }
            .execute(
                |_, staging| {
                    write_private(&staging.join("partial.sql"), b"partial").unwrap();
                    panic!("simulated process failure");
                },
                &|| true,
            )
        });
        assert_eq!(
            fixture.execute(&run, b"complete"),
            Ok(ArchiveOutcome::Published)
        );
        assert!(!std::fs::read_dir(&fixture.copy).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".qadren-archive-")));
    }

    #[test]
    fn staging_journal_is_kept_until_the_directory_is_confirmed_absent() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        let registry = Registry::open(&fixture.registry).unwrap();
        let destination = LocalFilesystem::open(&fixture.copy).unwrap();
        let staging_path = create_staging(&destination, &fixture.copy, &run.id).unwrap();
        let staging = ArchiveStaging {
            run_id: run.id.clone(),
            scenario_id: fixture.scenario.clone(),
            root_identity: local_root_identity_key(&destination).unwrap(),
            identity: local_root_identity_key(&LocalFilesystem::open(&staging_path).unwrap())
                .unwrap(),
            path: staging_path.to_string_lossy().into_owned(),
        };
        registry.record_archive_staging(&staging).unwrap();

        assert_eq!(
            forget_archive_staging_after_absence(&registry, &staging, &fixture.copy),
            Err("archive_staging_unavailable")
        );
        assert_eq!(
            registry.archive_staging(&fixture.scenario).unwrap().len(),
            1
        );

        std::fs::remove_dir(&staging_path).unwrap();
        assert_eq!(
            forget_archive_staging_after_absence(&registry, &staging, &fixture.copy),
            Ok(())
        );
        assert!(registry
            .archive_staging(&fixture.scenario)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn new_publication_uses_a_human_readable_utc_directory() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        assert_eq!(
            fixture.execute(&run, b"complete"),
            Ok(ArchiveOutcome::Published)
        );
        let publication = fixture.publication(&run);
        let directory = publication.set_directory.as_deref().unwrap();
        assert!(valid_archive_set_directory(directory));
        let path = volume_path(&publication, "backup.tar.gz.001").unwrap();
        assert_eq!(
            path,
            Path::new("archives")
                .join(directory)
                .join("backup.tar.gz.001")
        );
        assert!(!path.to_string_lossy().contains(&fixture.scenario));
        assert!(!path.to_string_lossy().contains(&run.id));
    }

    #[test]
    fn archive_directory_collision_gets_a_numeric_suffix() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let destination = LocalFilesystem::open(&fixture.copy).unwrap();
        let instant = chrono::DateTime::<chrono::Utc>::from_timestamp(1_798_368_382, 0).unwrap();
        let first = archive_set_directory(&destination, instant).unwrap();
        std::fs::create_dir_all(fixture.copy.join("archives").join(&first)).unwrap();
        let second = archive_set_directory(&destination, instant).unwrap();
        std::fs::create_dir_all(fixture.copy.join("archives").join(&second)).unwrap();
        let third = archive_set_directory(&destination, instant).unwrap();
        assert_eq!(second, format!("{first}-02"));
        assert_eq!(third, format!("{first}-03"));
    }

    #[test]
    fn publication_without_a_set_directory_keeps_the_legacy_path() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        assert_eq!(
            fixture.execute(&run, b"complete"),
            Ok(ArchiveOutcome::Published)
        );
        let mut publication = fixture.publication(&run);
        publication.set_directory = None;
        assert_eq!(
            volume_path(&publication, "manifest.json").unwrap(),
            Path::new("archives")
                .join(&fixture.scenario)
                .join(&run.id)
                .join("manifest.json")
        );
    }

    fn noise() -> Vec<u8> {
        let mut state = 123456789u32;
        (0..3 * 1024 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    fn interrupt_after_first_volume(fixture: &Fixture, run: &ScenarioRun) {
        let data = noise();
        let calls = std::cell::Cell::new(0);
        let result = ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run,
        }
        .execute(
            |archive, _| {
                archive
                    .append(
                        "files/random.bin",
                        data.len() as u64,
                        &format!("{:x}", md5::compute(&data)),
                        &mut data.as_slice(),
                    )
                    .map_err(|_| "input")
            },
            &|| {
                calls.set(calls.get() + 1);
                calls.get() <= 2
            },
        );
        assert_eq!(result, Err("stopped_by_user"));
        assert!(!fixture.copy.join("manifest.json").exists());
        assert!(fixture.publication(run).archive.volumes.len() > 2);
    }

    #[test]
    fn resume_partial_multivolume_publication_does_not_repeat_completed_jobs() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        interrupt_after_first_volume(&fixture, &run);
        let result = ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run: &run,
        }
        .execute(
            |_, _| panic!("prepared sources must not be reread"),
            &|| true,
        );
        assert_eq!(result, Ok(ArchiveOutcome::Published));
        let publication = fixture.publication(&run);
        let mut compressed = Vec::new();
        for volume in &publication.archive.volumes {
            assert!(volume.bytes <= 1024 * 1024);
            compressed.extend(
                std::fs::read(
                    fixture
                        .copy
                        .join(volume_path(&publication, &volume.name).unwrap()),
                )
                .unwrap(),
            );
        }
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(compressed.as_slice()));
        let mut restored = Vec::new();
        use std::io::Read;
        tar.entries()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .read_to_end(&mut restored)
            .unwrap();
        assert_eq!(restored, noise());
        assert_eq!(
            JobStore::open(&fixture.jobs)
                .unwrap()
                .list_jobs()
                .unwrap()
                .len(),
            publication.archive.volumes.len() + 2
        );
    }

    #[test]
    fn next_successful_run_removes_an_abandoned_partial_set() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        interrupt_after_first_volume(&fixture, &run);
        let old = fixture.publication(&run);
        fixture.finish(&run);
        let next = fixture.run();
        assert_eq!(
            fixture.execute(&next, b"new"),
            Ok(ArchiveOutcome::Published)
        );
        assert!(!fixture
            .copy
            .join(volume_path(&old, &old.archive.volumes[0].name).unwrap())
            .exists());
        assert!(!Path::new(&old.staging).exists());
    }

    #[test]
    fn changed_published_volume_cannot_replace_the_manifest() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        let calls = std::cell::Cell::new(0);
        let result = ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run: &run,
        }
        .execute(
            |archive, _| {
                archive
                    .append(
                        "files/item",
                        4,
                        &format!("{:x}", md5::compute(b"data")),
                        &mut &b"data"[..],
                    )
                    .map_err(|_| "input")
            },
            &|| {
                calls.set(calls.get() + 1);
                if calls.get() == 3 {
                    let p = fixture.publication(&run);
                    std::fs::write(
                        fixture
                            .copy
                            .join(volume_path(&p, &p.archive.volumes[0].name).unwrap()),
                        b"tampered",
                    )
                    .unwrap();
                }
                true
            },
        );
        assert_eq!(result, Err("archive_destination_changed"));
        assert!(!fixture.copy.join("manifest.json").exists());
        assert!(!fixture.publication(&run).published);
    }

    #[test]
    fn uncertain_volume_requires_non_mutating_reconciliation_before_resume() {
        use crate::confirmation::Confirmation;
        use crate::job_execution::{reconcile_local_file_copy, LocalFileCopyReconciliationStatus};
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        interrupt_after_first_volume(&fixture, &run);
        let publication = fixture.publication(&run);
        let volume = &publication.archive.volumes[1];
        let target = volume_path(&publication, &volume.name).unwrap();
        let connection = Registry::open(&fixture.registry)
            .unwrap()
            .get_scenario_revision(&fixture.scenario, 1)
            .unwrap()
            .unwrap()
            .right_connection_id;
        let job = format!("arc-{}-1", run.id);
        let mut store = JobStore::open(&fixture.jobs).unwrap();
        store.enqueue(&job, Some((&fixture.scenario, 1))).unwrap();
        store
            .advance(
                &job,
                JobState::Queued,
                JobState::Running,
                Confirmation::Unknown,
            )
            .unwrap();
        store
            .prepare_bound_attempt_with_root_identity(
                &job,
                &format!("{job}-attempt-1"),
                "local_copy_new",
                &connection,
                target.to_str().unwrap(),
                volume.bytes,
                &volume.md5,
                &publication.root_identity,
            )
            .unwrap();
        drop(store);
        assert_eq!(
            fixture.execute(&run, b"ignored"),
            Err("archive_outcome_unknown")
        );
        assert_eq!(
            reconcile_local_file_copy(
                &fixture.jobs,
                &fixture.registry,
                &fixture.copy,
                &connection,
                &job
            )
            .unwrap(),
            LocalFileCopyReconciliationStatus::StillUnknown
        );
        assert!(!fixture.copy.join(&target).exists());
        // Simulate the effect having reached disk, with its receipt lost.
        std::fs::copy(
            Path::new(&publication.staging).join(&volume.name),
            fixture.copy.join(&target),
        )
        .unwrap();
        assert_eq!(
            reconcile_local_file_copy(
                &fixture.jobs,
                &fixture.registry,
                &fixture.copy,
                &connection,
                &job
            )
            .unwrap(),
            LocalFileCopyReconciliationStatus::Completed
        );
        assert_eq!(
            fixture.execute(&run, b"ignored"),
            Ok(ArchiveOutcome::Published)
        );
    }

    #[test]
    fn unrelated_loose_copy_unknown_does_not_block_archive_namespace() {
        use crate::confirmation::Confirmation;
        use crate::model::JobState;
        for target in [
            "databases/old.sql",
            "manifest.json",
            "archives/old/part",
            "../manifest.json",
            "ARCHIVES/old/part",
            "MANIFEST.JSON",
            ".qadren-staging/part",
        ] {
            let fixture = Fixture::new(DeletionMode::Simple);
            let db = Registry::open(&fixture.registry).unwrap();
            let scenario = db
                .get_scenario_revision(&fixture.scenario, 1)
                .unwrap()
                .unwrap();
            let mut store = JobStore::open(&fixture.jobs).unwrap();
            store
                .enqueue("old-copy", Some((&fixture.scenario, 1)))
                .unwrap();
            store
                .advance(
                    "old-copy",
                    JobState::Queued,
                    JobState::Running,
                    Confirmation::Unknown,
                )
                .unwrap();
            store
                .prepare_bound_attempt_with_root_identity(
                    "old-copy",
                    "old-attempt",
                    "local_copy_new",
                    &scenario.right_connection_id,
                    target,
                    4,
                    &format!("{:x}", md5::compute(b"old!")),
                    &local_root_identity_key(&LocalFilesystem::open(&fixture.copy).unwrap())
                        .unwrap(),
                )
                .unwrap();
            drop(store);
            let run = fixture.run();
            let result = fixture.execute(&run, b"new data");
            if target == "databases/old.sql" {
                assert_eq!(result, Ok(ArchiveOutcome::Published));
                assert!(!fixture.copy.join(target).exists());
            } else {
                assert_eq!(result, Err("archive_outcome_unknown"));
                assert!(!fixture.copy.join("manifest.json").exists());
            }
            let store = JobStore::open(&fixture.jobs).unwrap();
            assert_eq!(
                store.get("old-copy").unwrap().unwrap().state,
                JobState::Unknown
            );
            assert_eq!(store.unresolved_attempts().unwrap().len(), 1);
        }
    }

    #[test]
    fn publication_reports_verified_bytes_then_manifest_finalization() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        let progress = std::cell::RefCell::new(Vec::new());
        ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run: &run,
        }
        .execute_with_progress(
            |archive, _| {
                archive
                    .append(
                        "files/item",
                        4,
                        &format!("{:x}", md5::compute(b"data")),
                        &mut b"data".as_slice(),
                    )
                    .unwrap();
                Ok(())
            },
            &|| true,
            &|p| progress.borrow_mut().push(p),
        )
        .unwrap();
        let progress = progress.into_inner();
        let publish: Vec<_> = progress.iter().filter(|p| p.stage == "publish").collect();
        assert_eq!(publish.first().unwrap().completed, 0);
        let last = publish.last().unwrap();
        assert!(last.completed > 0);
        assert_eq!(Some(last.completed), last.total);
        assert_eq!(progress.last().unwrap().stage, "finalize");
    }

    #[test]
    fn disabled_destination_stops_before_public_writes() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        let result = ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run: &run,
        }
        .execute(
            |archive, _| {
                archive
                    .append(
                        "files/item",
                        4,
                        &format!("{:x}", md5::compute(b"data")),
                        &mut &b"data"[..],
                    )
                    .unwrap();
                let registry = Registry::open(&fixture.registry).unwrap();
                let connection = registry
                    .get_scenario_revision(&fixture.scenario, 1)
                    .unwrap()
                    .unwrap()
                    .right_connection_id;
                registry.set_enabled(&connection, false).unwrap();
                Ok(())
            },
            &|| true,
        );
        assert_eq!(result, Err("local_scenario_connection_unavailable"));
        assert!(!fixture.copy.join("manifest.json").exists());
        assert!(!fixture.copy.join("archives").exists());
    }

    #[test]
    fn new_volume_publisher_cannot_upgrade_a_collision_to_replacement() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let registry = Registry::open(&fixture.registry).unwrap();
        let scenario = registry
            .get_scenario_revision(&fixture.scenario, 1)
            .unwrap()
            .unwrap();
        let destination = LocalFilesystem::open(&fixture.copy).unwrap();
        let stage = fixture.directory.join("candidate");
        std::fs::write(&stage, b"new").unwrap();
        std::fs::write(fixture.copy.join("occupied"), b"existing").unwrap();
        let mut jobs = JobStore::open(&fixture.jobs).unwrap();
        let result = publish_backup_file(
            (&registry, &fixture.registry),
            &mut jobs,
            &destination,
            &scenario.right_connection_id,
            (&scenario.id, scenario.revision),
            "volume-collision",
            &stage,
            (3, format!("{:x}", md5::compute(b"new"))),
            Path::new("occupied"),
            BackupPublishMode::CreateNew,
            &mut DatabaseExportTiming::default(),
        );
        assert_eq!(result, Err("target_exists"));
        assert_eq!(
            std::fs::read(fixture.copy.join("occupied")).unwrap(),
            b"existing"
        );
    }

    #[test]
    fn publish_update_and_unchanged_run_preserve_one_current_set() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let first = fixture.run();
        assert_eq!(
            fixture.execute(&first, b"first").unwrap(),
            ArchiveOutcome::Published
        );
        let old = fixture.publication(&first);
        let manifest_before = std::fs::read(fixture.copy.join("manifest.json")).unwrap();
        let jobs_before = JobStore::open(&fixture.jobs)
            .unwrap()
            .list_jobs()
            .unwrap()
            .len();
        fixture.finish(&first);
        let repeat = fixture.run();
        assert_eq!(
            fixture.execute(&repeat, b"first").unwrap(),
            ArchiveOutcome::Unchanged
        );
        assert_eq!(
            std::fs::read(fixture.copy.join("manifest.json")).unwrap(),
            manifest_before
        );
        assert_eq!(
            JobStore::open(&fixture.jobs)
                .unwrap()
                .list_jobs()
                .unwrap()
                .len(),
            jobs_before
        );
        fixture.finish(&repeat);
        let next = fixture.run();
        assert_eq!(
            fixture.execute(&next, b"second").unwrap(),
            ArchiveOutcome::Published
        );
        assert_ne!(
            std::fs::read(fixture.copy.join("manifest.json")).unwrap(),
            manifest_before
        );
        assert!(!fixture
            .copy
            .join(volume_path(&old, &old.archive.volumes[0].name).unwrap())
            .exists());
        let current = fixture.publication(&next);
        let compressed = std::fs::read(
            fixture
                .copy
                .join(volume_path(&current, &current.archive.volumes[0].name).unwrap()),
        )
        .unwrap();
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(compressed.as_slice()));
        let mut restored = Vec::new();
        use std::io::Read;
        tar.entries()
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .read_to_end(&mut restored)
            .unwrap();
        assert_eq!(restored, b"second");
    }

    #[test]
    fn failed_source_leaves_the_previous_manifest_and_volumes() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let first = fixture.run();
        fixture.execute(&first, b"first").unwrap();
        fixture.finish(&first);
        let old = fixture.publication(&first);
        let manifest = std::fs::read(fixture.copy.join("manifest.json")).unwrap();
        let next = fixture.run();
        let result = ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run: &next,
        }
        .execute(|_, _| Err("source_missing"), &|| true);
        assert_eq!(result, Err("source_missing"));
        assert_eq!(
            std::fs::read(fixture.copy.join("manifest.json")).unwrap(),
            manifest
        );
        assert!(fixture
            .copy
            .join(volume_path(&old, &old.archive.volumes[0].name).unwrap())
            .exists());
    }

    #[test]
    fn retention_keeps_whole_previous_copies_and_their_manifests() {
        for keep in [Some(0), Some(1), Some(2), None] {
            let fixture = Fixture::with_retention(DeletionMode::Simple, keep);
            let mut copies = Vec::new();
            for data in [b"first".as_slice(), b"second", b"third", b"fourth"] {
                let run = fixture.run();
                assert_eq!(
                    fixture.execute(&run, data).unwrap(),
                    ArchiveOutcome::Published
                );
                copies.push(fixture.publication(&run));
                fixture.finish(&run);
            }
            for (index, copy) in copies.iter().enumerate() {
                let retained = keep.is_none_or(|n| index + n as usize + 1 >= copies.len());
                for volume in &copy.archive.volumes {
                    assert_eq!(
                        fixture
                            .copy
                            .join(volume_path(copy, &volume.name).unwrap())
                            .exists(),
                        retained
                    );
                }
                let manifest = fixture
                    .copy
                    .join(volume_path(copy, "manifest.json").unwrap());
                assert_eq!(manifest.exists(), retained);
                if retained {
                    assert_eq!(
                        std::fs::read(manifest).unwrap(),
                        manifest_bytes(copy).unwrap()
                    );
                }
            }
            let repeat = fixture.run();
            assert_eq!(
                fixture.execute(&repeat, b"fourth").unwrap(),
                ArchiveOutcome::Unchanged
            );
            assert!(Registry::open(&fixture.registry)
                .unwrap()
                .archive_publication(&repeat.id)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    #[ignore = "requires QADREN_TEST_ARCHIVE_ROOT on an explicitly selected disposable filesystem"]
    fn archive_retention_on_configured_filesystem() {
        let root = std::fs::canonicalize(
            std::env::var_os("QADREN_TEST_ARCHIVE_ROOT").expect("set disposable root"),
        )
        .unwrap();
        let fixture = Fixture::with_destination(DeletionMode::Simple, Some(1), Some(&root));
        let mut data = noise();
        let mut copies = Vec::new();
        for value in 0..3 {
            data[0] = value;
            let run = fixture.run();
            assert_eq!(
                fixture.execute(&run, &data).unwrap(),
                ArchiveOutcome::Published
            );
            copies.push(fixture.publication(&run));
            fixture.finish(&run);
        }
        for (index, copy) in copies.iter().enumerate() {
            assert!(copy.archive.volumes.len() > 1);
            for volume in &copy.archive.volumes {
                assert_eq!(
                    fixture
                        .copy
                        .join(volume_path(copy, &volume.name).unwrap())
                        .exists(),
                    index > 0
                );
            }
            let manifest = fixture
                .copy
                .join(volume_path(copy, "manifest.json").unwrap());
            assert_eq!(manifest.exists(), index > 0);
            if index > 0 {
                assert_eq!(
                    std::fs::read(manifest).unwrap(),
                    manifest_bytes(copy).unwrap()
                );
            }
        }
    }

    #[test]
    fn lowering_retention_prunes_old_copies_on_an_unchanged_run() {
        let fixture = Fixture::with_retention(DeletionMode::Simple, None);
        let mut copies = Vec::new();
        for data in [b"first".as_slice(), b"second", b"third"] {
            let run = fixture.run();
            fixture.execute(&run, data).unwrap();
            copies.push(fixture.publication(&run));
            fixture.finish(&run);
        }
        let db = Registry::open(&fixture.registry).unwrap();
        let scenario = db
            .get_scenario_revision(&fixture.scenario, 1)
            .unwrap()
            .unwrap();
        let resources = db.backup_resources(&fixture.scenario, 1).unwrap();
        let revision = db
            .update_backup_scenario_with_archive(
                &fixture.scenario,
                BackupScenarioDraft {
                    name: "Archive",
                    source_connection_id: &scenario.left_connection_id,
                    destination_connection_id: &scenario.right_connection_id,
                    destination_root: fixture.copy.to_str().unwrap(),
                    source_root: &scenario.left_root,
                    resources: &resources,
                    deletion_mode: DeletionMode::Simple,
                },
                Some(
                    ArchiveOptions::try_from(1048576)
                        .unwrap()
                        .with_retention(Some(0)),
                ),
            )
            .unwrap();
        db.confirm_scenario_source_wins(&fixture.scenario, revision)
            .unwrap();
        let run = fixture.run();
        assert_eq!(
            fixture.execute(&run, b"third").unwrap(),
            ArchiveOutcome::Unchanged
        );
        for (index, copy) in copies.iter().enumerate() {
            for volume in &copy.archive.volumes {
                assert_eq!(
                    fixture
                        .copy
                        .join(volume_path(copy, &volume.name).unwrap())
                        .exists(),
                    index == 2
                );
            }
        }
        assert!(db.archive_publication(&run.id).unwrap().is_none());
    }

    #[test]
    fn completed_deletion_receipt_does_not_hide_a_reappeared_old_volume() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let first = fixture.run();
        fixture.execute(&first, b"first").unwrap();
        fixture.finish(&first);
        let old = fixture.publication(&first);
        let path = volume_path(&old, &old.archive.volumes[0].name).unwrap();
        let bytes = std::fs::read(fixture.copy.join(&path)).unwrap();
        let registry = Registry::open(&fixture.registry).unwrap();
        registry.mark_archive_retiring(&first.id).unwrap();
        let scenario = registry
            .get_scenario_revision(&fixture.scenario, 1)
            .unwrap()
            .unwrap();
        execute_rule_delete_in(
            &mut JobStore::open(&fixture.jobs).unwrap(),
            (&fixture.scenario, 1),
            &format!("arc-del-{}-0", old.run_id),
            &LocalFilesystem::open(&fixture.copy).unwrap(),
            &scenario.right_connection_id,
            path.to_str().unwrap(),
            bytes.len() as u64,
            false,
            false,
        )
        .unwrap();
        std::fs::write(fixture.copy.join(&path), &bytes).unwrap();
        let next = fixture.run();
        assert_eq!(
            fixture.execute(&next, b"second"),
            Err("archive_destination_changed")
        );
        assert!(registry.archive_publication(&first.id).unwrap().is_some());
        assert_eq!(std::fs::read(fixture.copy.join(path)).unwrap(), bytes);
    }

    #[test]
    fn interrupted_eviction_is_not_retained_when_all_copies_are_requested() {
        let fixture = Fixture::with_retention(DeletionMode::Simple, None);
        let first = fixture.run();
        fixture.execute(&first, b"first").unwrap();
        fixture.finish(&first);
        let old = fixture.publication(&first);
        let registry = Registry::open(&fixture.registry).unwrap();
        registry.mark_archive_retiring(&first.id).unwrap();
        std::fs::remove_file(
            fixture
                .copy
                .join(volume_path(&old, &old.archive.volumes[0].name).unwrap()),
        )
        .unwrap();
        let next = fixture.run();
        assert_eq!(
            fixture.execute(&next, b"second").unwrap(),
            ArchiveOutcome::Published
        );
        assert!(registry.archive_publication(&first.id).unwrap().is_none());
        assert!(!fixture
            .copy
            .join(volume_path(&old, "manifest.json").unwrap())
            .exists());
        assert!(fixture.publication(&next).published);
    }

    #[test]
    fn unlimited_retention_keeps_old_copies_without_cleanup_failure() {
        let fixture = Fixture::with_retention(DeletionMode::Paranoid, None);
        let first = fixture.run();
        fixture.execute(&first, b"first").unwrap();
        fixture.finish(&first);
        let old = fixture.publication(&first);
        let next = fixture.run();
        assert_eq!(
            fixture.execute(&next, b"second").unwrap(),
            ArchiveOutcome::Published
        );
        assert!(fixture
            .copy
            .join(volume_path(&old, &old.archive.volumes[0].name).unwrap())
            .exists());
        assert!(fixture.publication(&next).published);
    }

    #[test]
    fn archive_retention_replaces_the_loose_file_deletion_mode() {
        let fixture = Fixture::with_retention(DeletionMode::Paranoid, Some(0));
        let first = fixture.run();
        fixture.execute(&first, b"first").unwrap();
        fixture.finish(&first);
        let old = fixture.publication(&first);

        let next = fixture.run();
        assert_eq!(
            fixture.execute(&next, b"second").unwrap(),
            ArchiveOutcome::Published
        );
        for volume in &old.archive.volumes {
            assert!(!fixture
                .copy
                .join(volume_path(&old, &volume.name).unwrap())
                .exists());
        }
        assert!(!fixture
            .copy
            .join(volume_path(&old, "manifest.json").unwrap())
            .exists());
    }

    #[test]
    fn resume_published_run_does_not_read_sources_or_repeat_effects() {
        let fixture = Fixture::new(DeletionMode::Simple);
        let run = fixture.run();
        fixture.execute(&run, b"first").unwrap();
        let before = JobStore::open(&fixture.jobs)
            .unwrap()
            .list_jobs()
            .unwrap()
            .len();
        let result = ArchiveRun {
            registry_path: &fixture.registry,
            jobs_path: &fixture.jobs,
            run: &run,
        }
        .execute(|_, _| panic!("must not read source again"), &|| true);
        assert_eq!(result.unwrap(), ArchiveOutcome::Published);
        assert_eq!(
            JobStore::open(&fixture.jobs)
                .unwrap()
                .list_jobs()
                .unwrap()
                .len(),
            before
        );
    }
}
