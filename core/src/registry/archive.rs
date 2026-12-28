use super::*;
use crate::archive::{ArchiveOptions, CompleteArchive};

pub(super) const SCHEMA: &str = "BEGIN IMMEDIATE;
    CREATE TABLE scenario_revision_archives (
        scenario_id TEXT NOT NULL, revision INTEGER NOT NULL,
        volume_bytes INTEGER NOT NULL CHECK(volume_bytes BETWEEN 1048576 AND 1099511627776),
        PRIMARY KEY(scenario_id,revision),
        FOREIGN KEY(scenario_id,revision) REFERENCES scenario_revisions(scenario_id,revision) ON DELETE RESTRICT
    );
    CREATE TABLE backup_archive_publications (
        run_id TEXT PRIMARY KEY, scenario_id TEXT NOT NULL, revision INTEGER NOT NULL,
        root_identity TEXT NOT NULL, manifest TEXT NOT NULL, staging TEXT NOT NULL,
        published INTEGER NOT NULL DEFAULT 0 CHECK(published IN (0,1)),
        cleaned INTEGER NOT NULL DEFAULT 0 CHECK(cleaned IN (0,1)),
        FOREIGN KEY(scenario_id,revision) REFERENCES scenario_revisions(scenario_id,revision) ON DELETE RESTRICT
    );
    CREATE TABLE backup_archive_destination_versions (
        run_id TEXT NOT NULL, path TEXT NOT NULL, version TEXT NOT NULL,
        PRIMARY KEY(run_id,path),
        FOREIGN KEY(run_id) REFERENCES backup_archive_publications(run_id) ON DELETE CASCADE
    );
    CREATE TABLE backup_archive_staging (
        run_id TEXT PRIMARY KEY, scenario_id TEXT NOT NULL, root_identity TEXT NOT NULL,
        path TEXT NOT NULL, identity TEXT NOT NULL
    );
    CREATE INDEX backup_archive_staging_scenario ON backup_archive_staging(scenario_id);
    CREATE INDEX backup_archive_by_scenario ON backup_archive_publications(scenario_id,published,cleaned);
    PRAGMA user_version=39;
    COMMIT;";

// Preserve the old non-destructive Paranoid choice as unlimited retention.
pub(super) const RETENTION_SCHEMA: &str = "BEGIN IMMEDIATE;
    ALTER TABLE scenario_revision_archives ADD COLUMN keep_previous INTEGER
        CHECK(keep_previous IS NULL OR keep_previous BETWEEN 0 AND 4294967295);
    UPDATE scenario_revision_archives SET keep_previous=0 WHERE EXISTS (
        SELECT 1 FROM scenario_revisions r WHERE r.scenario_id=scenario_revision_archives.scenario_id
        AND r.revision=scenario_revision_archives.revision AND r.deletion_mode='simple');
    ALTER TABLE backup_archive_publications ADD COLUMN retiring INTEGER NOT NULL DEFAULT 0 CHECK(retiring IN (0,1));
    PRAGMA user_version=40;
    COMMIT;";

pub(super) const HUMAN_DIRECTORY_SCHEMA: &str = "BEGIN IMMEDIATE;
    ALTER TABLE backup_archive_publications ADD COLUMN set_directory TEXT;
    PRAGMA user_version=41;
    COMMIT;";

pub(super) fn insert_options(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    revision: u64,
    options: Option<ArchiveOptions>,
) -> Result<()> {
    if let Some(options) = options {
        tx.execute("INSERT INTO scenario_revision_archives(scenario_id,revision,volume_bytes,keep_previous) VALUES(?1,?2,?3,?4)",
            params![id, revision as i64, options.volume_bytes() as i64, options.keep_previous()])?;
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ArchivePublication {
    pub run_id: String,
    pub scenario_id: String,
    pub revision: u64,
    pub root_identity: String,
    pub staging: String,
    /// Human-readable leaf below `archives/`. `None` is reserved for
    /// publications created before schema 41 and keeps their legacy path.
    pub set_directory: Option<String>,
    pub destination_versions: std::collections::BTreeMap<String, String>,
    pub archive: CompleteArchive,
    pub published: bool,
    pub cleaned: bool,
    pub retiring: bool,
}

#[derive(Debug, Clone)]
pub struct ArchiveStaging {
    pub run_id: String,
    pub scenario_id: String,
    pub root_identity: String,
    pub path: String,
    pub identity: String,
}

impl Registry {
    pub fn record_archive_staging(&self, value: &ArchiveStaging) -> Result<()> {
        self.db.execute("INSERT INTO backup_archive_staging(run_id,scenario_id,root_identity,path,identity) VALUES(?1,?2,?3,?4,?5)",
            params![value.run_id, value.scenario_id, value.root_identity, value.path, value.identity])?;
        Ok(())
    }
    pub fn archive_staging(&self, scenario: &str) -> Result<Vec<ArchiveStaging>> {
        let mut stmt = self.db.prepare("SELECT run_id,scenario_id,root_identity,path,identity FROM backup_archive_staging WHERE scenario_id=?1")?;
        let rows = stmt.query_map([scenario], |row| {
            Ok(ArchiveStaging {
                run_id: row.get(0)?,
                scenario_id: row.get(1)?,
                root_identity: row.get(2)?,
                path: row.get(3)?,
                identity: row.get(4)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }
    pub fn forget_archive_staging(&self, run: &str) -> Result<()> {
        self.db
            .execute("DELETE FROM backup_archive_staging WHERE run_id=?1", [run])?;
        Ok(())
    }

    pub fn archive_options(&self, id: &str, revision: u64) -> Result<Option<ArchiveOptions>> {
        let row: Option<(u64, Option<u32>)> = self.db.query_row(
            "SELECT volume_bytes,keep_previous FROM scenario_revision_archives WHERE scenario_id=?1 AND revision=?2",
            params![id, revision as i64], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        row.map(|(bytes, keep)| {
            ArchiveOptions::try_from(bytes)
                .map(|options| options.with_retention(keep))
                .map_err(|_| RegistryError::InvalidSelection)
        })
        .transpose()
    }

    pub fn prepare_archive_publication(&self, value: &ArchivePublication) -> Result<()> {
        let options = self
            .archive_options(&value.scenario_id, value.revision)?
            .ok_or(RegistryError::InvalidSelection)?;
        if options.volume_bytes() != value.archive.volume_bytes
            || value.published
            || value.cleaned
            || value.retiring
            || !value
                .set_directory
                .as_deref()
                .is_some_and(valid_archive_set_directory)
        {
            return Err(RegistryError::InvalidSelection);
        }
        let manifest =
            serde_json::to_string(&value.archive).map_err(|_| RegistryError::InvalidSelection)?;
        self.db.execute("INSERT INTO backup_archive_publications(run_id,scenario_id,revision,root_identity,manifest,staging,set_directory) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![value.run_id, value.scenario_id, value.revision as i64, value.root_identity, manifest, value.staging, value.set_directory])?;
        Ok(())
    }

    pub fn archive_publication(&self, run: &str) -> Result<Option<ArchivePublication>> {
        let mut value = self.db.query_row("SELECT run_id,scenario_id,revision,root_identity,manifest,published,cleaned,staging,retiring,set_directory FROM backup_archive_publications WHERE run_id=?1", [run], publication_row).optional()?;
        if let Some(value) = &mut value {
            value.destination_versions = self.archive_destination_versions(run)?;
        }
        Ok(value)
    }

    pub fn previous_archive_publications(
        &self,
        scenario: &str,
        run: &str,
    ) -> Result<Vec<ArchivePublication>> {
        let mut stmt = self.db.prepare("SELECT run_id,scenario_id,revision,root_identity,manifest,published,cleaned,staging,retiring,set_directory FROM backup_archive_publications WHERE scenario_id=?1 AND cleaned=0 AND run_id<>?2 ORDER BY rowid")?;
        let rows = stmt.query_map(params![scenario, run], publication_row)?;
        let mut values = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        for value in &mut values {
            value.destination_versions = self.archive_destination_versions(&value.run_id)?;
        }
        Ok(values)
    }

    pub fn mark_archive_published(&self, run: &str) -> Result<()> {
        self.db.execute(
            "UPDATE backup_archive_publications SET published=1 WHERE run_id=?1",
            [run],
        )?;
        Ok(())
    }
    pub fn mark_archive_retiring(&self, run: &str) -> Result<()> {
        self.db.execute(
            "UPDATE backup_archive_publications SET retiring=1 WHERE run_id=?1",
            [run],
        )?;
        Ok(())
    }
    pub fn mark_archive_cleaned(&self, run: &str) -> Result<()> {
        self.db.execute(
            "DELETE FROM backup_archive_publications WHERE run_id=?1",
            [run],
        )?;
        Ok(())
    }
    pub fn record_archive_destination_version(
        &self,
        run: &str,
        path: &str,
        version: &str,
    ) -> Result<()> {
        self.db.execute("INSERT INTO backup_archive_destination_versions(run_id,path,version) VALUES(?1,?2,?3) ON CONFLICT(run_id,path) DO UPDATE SET version=excluded.version", params![run,path,version])?;
        Ok(())
    }
    fn archive_destination_versions(
        &self,
        run: &str,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let mut statement = self.db.prepare(
            "SELECT path,version FROM backup_archive_destination_versions WHERE run_id=?1",
        )?;
        let rows = statement.query_map([run], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
    }
}

fn publication_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ArchivePublication> {
    let json: String = row.get(4)?;
    let archive = serde_json::from_str(&json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(ArchivePublication {
        run_id: row.get(0)?,
        scenario_id: row.get(1)?,
        revision: row.get(2)?,
        root_identity: row.get(3)?,
        archive,
        published: row.get(5)?,
        cleaned: row.get(6)?,
        staging: row.get(7)?,
        retiring: row.get(8)?,
        set_directory: row.get(9)?,
        destination_versions: Default::default(),
    })
}

pub(crate) fn valid_archive_set_directory(value: &str) -> bool {
    let (timestamp, suffix) = if value.len() == 20 {
        (value, None)
    } else if value.len() >= 23 && value.as_bytes().get(20) == Some(&b'-') {
        (&value[..20], Some(&value[21..]))
    } else {
        return false;
    };
    chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d_%H-%M-%SZ").is_ok()
        && suffix.is_none_or(|suffix| {
            suffix.len() >= 2
                && suffix.bytes().all(|byte| byte.is_ascii_digit())
                && suffix.parse::<u32>().is_ok_and(|number| number >= 2)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recording_one_volume_revision_has_constant_cost() {
        let db = Registry::in_memory().unwrap();
        // Isolate indexed receipt writes from the publication foreign key.
        db.db.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        let measure = || {
            crate::energy_test::vm_steps(&db.db, || {
                db.record_archive_destination_version("run", "measured", "revision")
                    .unwrap()
            })
            .1
        };
        let small = measure();
        for index in 0..10_000 {
            db.record_archive_destination_version("run", &format!("volume-{index}"), "revision")
                .unwrap();
        }
        let large = measure();
        crate::energy_test::assert_flat_cost("one archive volume receipt", small, large);
    }

    #[test]
    fn schema39_retention_migration_preserves_existing_deletion_choices() {
        let db = Registry::in_memory().unwrap();
        let source = db
            .add_ispmanager("Panel", "https://panel.example.test/ispmgr")
            .unwrap();
        let destination = db.ensure_local_computer("Mac").unwrap();
        let resources = [BackupResource {
            category: "cron".into(),
            provider_id: "all".into(),
            kind: "object".into(),
            rule: "include".into(),
        }];
        let mut ids = Vec::new();
        for mode in [DeletionMode::Simple, DeletionMode::Paranoid] {
            ids.push(
                db.create_backup_scenario_with_archive(
                    BackupScenarioDraft {
                        name: "Archive",
                        source_connection_id: &source,
                        destination_connection_id: &destination,
                        destination_root: "/example/copy",
                        source_root: "/home/example",
                        resources: &resources,
                        deletion_mode: mode,
                    },
                    Some(ArchiveOptions::try_from(1048576).unwrap()),
                )
                .unwrap(),
            );
        }
        db.db
            .execute_batch(
                "ALTER TABLE scenario_revision_archives DROP COLUMN keep_previous;
            ALTER TABLE backup_archive_publications DROP COLUMN retiring;
            ALTER TABLE backup_archive_publications DROP COLUMN set_directory;
            PRAGMA user_version=39;",
            )
            .unwrap();
        let migrated = Registry::initialize(db.db).unwrap();
        assert_eq!(
            migrated
                .archive_options(&ids[0], 1)
                .unwrap()
                .unwrap()
                .keep_previous(),
            Some(0)
        );
        assert_eq!(
            migrated
                .archive_options(&ids[1], 1)
                .unwrap()
                .unwrap()
                .keep_previous(),
            None
        );
    }

    #[test]
    fn schema40_migration_keeps_legacy_publications_without_a_named_directory() {
        let db = Registry::in_memory().unwrap();
        db.db
            .execute_batch(
                "ALTER TABLE backup_archive_publications DROP COLUMN set_directory;
                 PRAGMA user_version=40;",
            )
            .unwrap();
        let migrated = Registry::initialize(db.db).unwrap();
        let nullable: i64 = migrated
            .db
            .query_row(
                "SELECT \"notnull\" FROM pragma_table_info('backup_archive_publications') WHERE name='set_directory'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(nullable, 0);
        assert_eq!(
            migrated
                .db
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .unwrap(),
            41
        );
    }

    #[test]
    fn archive_size_is_revision_bound_and_requires_new_consent() {
        let db = Registry::in_memory().unwrap();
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
        let draft = BackupScenarioDraft {
            name: "Archive",
            source_connection_id: &source,
            destination_connection_id: &destination,
            destination_root: "/example/copy",
            source_root: "/home/example",
            resources: &resources,
            deletion_mode: DeletionMode::Simple,
        };
        let first = ArchiveOptions::try_from(1024 * 1024)
            .unwrap()
            .with_retention(Some(2));
        let second = ArchiveOptions::try_from(2 * 1024 * 1024)
            .unwrap()
            .with_retention(None);
        let id = db
            .create_backup_scenario_with_archive(draft, Some(first))
            .unwrap();
        db.confirm_scenario_source_wins(&id, 1).unwrap();
        assert_eq!(
            db.update_backup_scenario_with_archive(&id, draft, Some(second))
                .unwrap(),
            2
        );
        assert_eq!(db.archive_options(&id, 1).unwrap(), Some(first));
        assert_eq!(db.archive_options(&id, 2).unwrap(), Some(second));
        assert!(!db.scenario_source_wins_confirmed(&id, 2).unwrap());
        db.update_backup_scenario(&id, draft).unwrap();
        assert_eq!(db.archive_options(&id, 3).unwrap(), None);
    }
}
