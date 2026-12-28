use super::*;
use qadren_core::archive::{ArchiveOmission, ArchiveProgress};
use qadren_core::archive_execution::{ArchiveOutcome, ArchiveRun};
use qadren_core::ispmanager_archive::ArchiveSource;

pub(super) fn advance(
    paths: &WorkerPaths,
    registry: &Registry,
    run: &ScenarioRun,
    needs_sign_in: bool,
) -> Result<bool, String> {
    if run.waiting_reason.as_deref() == Some("archive_stop_requested") {
        return if database_runs()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&run.id)
        {
            Ok(false)
        } else {
            finish_run(registry, run, "cancelled", Some("stopped_by_user"))
        };
    }
    let results = registry
        .backup_object_results(&run.id)
        .map_err(|_| "registry_unavailable".to_string())?;
    if let Some(result) = results.iter().find(|r| r.category == "archive") {
        return match result.result.as_str() {
            "failed" => finish_run(registry, run, "failed", result.error.as_deref()),
            "cancelled" => finish_run(registry, run, "cancelled", result.error.as_deref()),
            _ => finish_run(registry, run, "completed", None),
        };
    }
    if needs_sign_in {
        registry
            .set_scenario_run_waiting(&run.id, Some("needs_sign_in"))
            .map_err(|_| "registry_unavailable".to_string())?;
        return Ok(false);
    }
    if runner().draining() {
        return Ok(false);
    }
    if !database_runs()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(run.id.clone())
    {
        return Ok(false);
    }
    if registry.set_scenario_run_waiting(&run.id, None).is_err() {
        database_runs()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&run.id);
        return Err("registry_unavailable".into());
    }
    runner().active.fetch_add(1, Ordering::SeqCst);
    // Close the race with a prepare_restart request before the thread starts.
    if runner().draining() {
        runner().active.fetch_sub(1, Ordering::SeqCst);
        database_runs()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&run.id);
        return Ok(false);
    }
    let paths = paths.clone();
    let run = run.clone();
    thread::spawn(move || {
        let _active = ActiveArchive;
        set_progress(
            &run,
            ArchiveProgress {
                stage: "connect",
                completed: 0,
                total: None,
            },
        );
        let failed_input = std::cell::RefCell::new(None::<String>);
        let remember_input = |path: &str| *failed_input.borrow_mut() = Some(path.to_owned());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            export(&paths, &run, &remember_input)
        }))
        .unwrap_or(Err("archive_execution_failed"));
        if let Ok(registry) = Registry::open(&paths.registry) {
            let _ = record_result(&registry, &run, result, failed_input.borrow().as_deref());
        }
        database_runs()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&run.id);
        database_progress()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&run.id);
        wake_runs();
    });
    Ok(false)
}

struct ActiveArchive;
impl Drop for ActiveArchive {
    fn drop(&mut self) {
        runner().active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn record_result(
    registry: &Registry,
    run: &ScenarioRun,
    result: Result<ArchiveOutcome, &'static str>,
    failed_input: Option<&str>,
) -> Result<(), &'static str> {
    // A restart is a checkpoint, not a terminal user cancellation. The
    // durable run and prepared publication remain available to the new Worker.
    if matches!(result, Err("archive_restart_requested")) {
        return Ok(());
    }
    let (state, error) = match result {
        Ok(ArchiveOutcome::Published) => ("updated", None),
        Ok(ArchiveOutcome::Unchanged) => ("unchanged", None),
        Err("stopped_by_user") => ("cancelled", Some("stopped_by_user")),
        Err(error) => ("failed", Some(error)),
    };
    if let Some(publication) = registry
        .archive_publication(&run.id)
        .map_err(|_| "registry_unavailable")?
    {
        record_omissions(registry, run, &publication.archive.omissions)?;
    }
    registry
        .record_backup_object_result(
            &run.id,
            &BackupObjectResult {
                category: "archive".into(),
                provider_id: if state == "failed" {
                    failed_input.unwrap_or("all")
                } else {
                    "all"
                }
                .into(),
                result: state.into(),
                error: error.map(str::to_owned),
                bytes: None,
                md5: None,
                finished_at: unix_now(),
            },
        )
        .map_err(|_| "registry_unavailable")
}

fn record_omissions(
    registry: &Registry,
    run: &ScenarioRun,
    omissions: &[ArchiveOmission],
) -> Result<(), &'static str> {
    for omission in omissions {
        registry
            .record_backup_object_result(
                &run.id,
                &BackupObjectResult {
                    category: format!("archive_omission_{}", omission.kind.as_str()),
                    provider_id: omission.path.clone(),
                    result: "unchanged".into(),
                    error: Some(omission.reason.as_str().into()),
                    bytes: None,
                    md5: None,
                    finished_at: unix_now(),
                },
            )
            .map_err(|_| "registry_unavailable")?;
    }
    Ok(())
}

fn set_progress(run: &ScenarioRun, progress: ArchiveProgress) {
    database_progress()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(
            run.id.clone(),
            DatabaseProgress {
                scenario_id: run.scenario.scenario_id.clone(),
                run_id: run.id.clone(),
                stage: "archive",
                category: "archive".into(),
                index: 0,
                total: 0,
                bytes: 0,
                archive: Some(progress),
            },
        );
}

fn export(
    paths: &WorkerPaths,
    run: &ScenarioRun,
    failed_input: &dyn Fn(&str),
) -> Result<ArchiveOutcome, &'static str> {
    let registry = Registry::open(&paths.registry).map_err(|_| "registry_unavailable")?;
    let scenario = registry
        .get_scenario_revision(&run.scenario.scenario_id, run.scenario.revision)
        .map_err(|_| "registry_unavailable")?
        .ok_or("scenario_unavailable")?;
    let connection_id = &scenario.left_connection_id;
    let resources = registry
        .backup_resources(&scenario.id, scenario.revision)
        .map_err(|_| "registry_unavailable")?;
    let last = Mutex::new(std::time::Instant::now() - Duration::from_secs(2));
    let cancelled = std::cell::Cell::new(false);
    let restarting = std::cell::Cell::new(false);
    let keep_going = || {
        if runner().draining() {
            restarting.set(true);
            cancelled.set(true);
        }
        if cancelled.get() {
            return false;
        }
        let mut last = last.lock().unwrap_or_else(|p| p.into_inner());
        if last.elapsed() < Duration::from_secs(1) {
            return true;
        }
        *last = std::time::Instant::now();
        let active = run_still_active(paths, run)
            && registry
                .scenario_run(&run.id)
                .ok()
                .flatten()
                .is_some_and(|r| r.waiting_reason.as_deref() != Some("archive_stop_requested"));
        cancelled.set(!active);
        active
    };
    let last_progress = std::cell::RefCell::new(None::<(&'static str, std::time::Instant)>);
    let progress = |value: ArchiveProgress| {
        let mut last = last_progress.borrow_mut();
        if last.is_some_and(|(stage, at)| {
            stage == value.stage && at.elapsed() < Duration::from_millis(250)
        }) && value.total != Some(value.completed)
        {
            return;
        }
        *last = Some((value.stage, std::time::Instant::now()));
        set_progress(run, value);
    };
    let outcome = ArchiveRun {
        registry_path: &paths.registry,
        jobs_path: &paths.jobs,
        run,
    }
    .execute_with_progress(
        |archive, staging| {
            let (login, password) = runner()
                .ispmanager_login(connection_id)
                .ok_or("needs_sign_in")?;
            let url = registry
                .get(connection_id)
                .ok()
                .flatten()
                .and_then(|c| c.endpoint_url)
                .and_then(|url| qadren_core::ispmanager::PanelUrl::parse(&url).ok())
                .ok_or("ispmanager_connection_unavailable")?;
            let mut session = qadren_core::ispmanager::Session::new(url, login, password)
                .map_err(|_| "ispmanager_network_error")?;
            let sftp = match open_sftp(paths, connection_id) {
                Ok(sftp) => Some(sftp),
                Err("ispmanager_host_key_unconfirmed" | "ispmanager_network_error") => None,
                Err(error) => return Err(error),
            };
            let database_password_for_user =
                |user: &str| runner().database_password(connection_id, user);
            ArchiveSource {
                root: &scenario.left_root,
                resources: &resources,
                sftp: sftp.as_ref(),
                session: &mut session,
                database_password_for_user: &database_password_for_user,
                keep_going: &keep_going,
                progress: &progress,
                failed_input,
            }
            .build(archive, staging)
            .map_err(|error| {
                if keep_going() {
                    error
                } else {
                    "stopped_by_user"
                }
            })
        },
        &keep_going,
        &progress,
    );
    if restarting.get() && outcome.is_err() {
        Err("archive_restart_requested")
    } else {
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn archive_result_preserves_restart_cancellation_and_failed_input() {
        use qadren_core::registry::{BackupResource, BackupScenarioDraft};
        let registry = Registry::in_memory().unwrap();
        let source = registry
            .add_ispmanager("Panel", "https://panel.example.test/ispmgr")
            .unwrap();
        let destination = registry.ensure_local_computer("Mac").unwrap();
        let resources = [BackupResource {
            category: "cron".into(),
            provider_id: "all".into(),
            kind: "object".into(),
            rule: "include".into(),
        }];
        let scenario = registry
            .create_backup_scenario_with_archive(
                BackupScenarioDraft {
                    name: "Archive",
                    source_connection_id: &source,
                    destination_connection_id: &destination,
                    destination_root: "/copy",
                    source_root: "/home/example",
                    resources: &resources,
                    deletion_mode: qadren_core::model::DeletionMode::Simple,
                },
                Some(qadren_core::archive::ArchiveOptions::try_from(1048576).unwrap()),
            )
            .unwrap();
        let id = registry
            .begin_manual_planning_run(&qadren_core::model::ScenarioReference {
                scenario_id: scenario,
                revision: 1,
            })
            .unwrap();
        let run = registry.scenario_run(&id).unwrap().unwrap();
        record_result(&registry, &run, Err("archive_restart_requested"), None).unwrap();
        assert!(registry.backup_object_results(&id).unwrap().is_empty());
        assert_eq!(
            registry.scenario_run(&id).unwrap().unwrap().state,
            "planning"
        );
        record_result(&registry, &run, Err("stopped_by_user"), None).unwrap();
        assert_eq!(
            registry.backup_object_results(&id).unwrap()[0].result,
            "cancelled"
        );
        registry
            .finish_scenario_run(&id, "cancelled", Some("stopped_by_user"))
            .unwrap();
        let next = registry.begin_manual_planning_run(&run.scenario).unwrap();
        let next_run = registry.scenario_run(&next).unwrap().unwrap();
        record_result(
            &registry,
            &next_run,
            Err("archive_source_missing"),
            Some("files/message"),
        )
        .unwrap();
        let results = registry.backup_object_results(&next).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].category, "archive");
        assert_eq!(results[0].provider_id, "files/message");
        assert_eq!(results[0].error.as_deref(), Some("archive_source_missing"));

        registry
            .finish_scenario_run(&next, "failed", Some("archive_source_missing"))
            .unwrap();
        let final_id = registry.begin_manual_planning_run(&run.scenario).unwrap();
        let final_run = registry.scenario_run(&final_id).unwrap().unwrap();
        registry
            .prepare_archive_publication(&qadren_core::registry::ArchivePublication {
                run_id: final_id.clone(),
                scenario_id: final_run.scenario.scenario_id.clone(),
                revision: final_run.scenario.revision,
                root_identity: "test-root".into(),
                staging: "test-staging".into(),
                set_directory: Some("2026-12-28_20-00-00Z".into()),
                destination_versions: std::collections::BTreeMap::new(),
                archive: qadren_core::archive::CompleteArchive {
                    format: "tar+gzip+split/1".into(),
                    volume_bytes: 1_048_576,
                    volumes: vec![],
                    members: vec![],
                    omissions: vec![
                        qadren_core::archive::ArchiveOmission {
                            path: "files/link".into(),
                            kind: qadren_core::archive::ArchiveOmissionKind::Symlink,
                            reason:
                                qadren_core::archive::ArchiveOmissionReason::SymbolicLinkNotFollowed,
                        },
                        qadren_core::archive::ArchiveOmission {
                            path: "files/socket".into(),
                            kind: qadren_core::archive::ArchiveOmissionKind::Special,
                            reason:
                                qadren_core::archive::ArchiveOmissionReason::SpecialFileUnsupported,
                        },
                    ],
                },
                published: false,
                cleaned: false,
                retiring: false,
            })
            .unwrap();
        record_result(&registry, &final_run, Ok(ArchiveOutcome::Published), None).unwrap();
        let results = registry.backup_object_results(&final_id).unwrap();
        assert!(results.iter().any(|result| {
            result.category == "archive_omission_symlink"
                && result.provider_id == "files/link"
                && result.error.as_deref() == Some("symbolic_link_not_followed")
        }));
        assert!(results.iter().any(|result| {
            result.category == "archive_omission_special"
                && result.provider_id == "files/socket"
                && result.error.as_deref() == Some("special_file_unsupported")
        }));
        assert!(results
            .iter()
            .any(|result| result.category == "archive" && result.result == "updated"));
    }
}
