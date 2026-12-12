use super::*;
use crate::models::S3ObjectInfo;
use rusqlite::OptionalExtension;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MassReview {
    pub revision: String,
    pub source: String,
    pub tracked: usize,
    pub affected: usize,
    pub deletions: usize,
    pub renames: usize,
    pub examples: Vec<String>,
}

// Uma chave pode gerar vários eventos do watcher. Cada chave conta apenas uma vez.
type Changes = BTreeMap<String, Vec<(String, Option<String>, Option<String>)>>;

fn exceeds_limit(affected: usize, tracked: usize) -> bool {
    affected >= 20 || (affected >= 5 && affected * 10 >= tracked * 3)
}

fn db_error(err: impl ToString) -> SyncError {
    SyncError::Queue(err.to_string())
}

fn stale() -> SyncError {
    SyncError::Conflict(
        tr(
            "The batch changed. Review it again.",
            "O lote mudou. Confira as alterações novamente.",
        )
        .into(),
    )
}

impl SyncEngine {
    pub fn mass_review(&self) -> Result<Option<MassReview>, SyncError> {
        let json: Option<String> = self
            .db
            .connection()
            .lock()
            .unwrap()
            .query_row(
                "SELECT value FROM sync_meta WHERE key='mass_review'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        json.map(|value| serde_json::from_str(&value).map_err(db_error))
            .transpose()
    }

    pub(super) fn require_unpaused(&self) -> Result<(), SyncError> {
        if self.mass_review()?.is_some() {
            return Err(SyncError::Conflict(
                tr(
                    "Review the paused batch first.",
                    "Revise o lote pausado antes de continuar.",
                )
                .into(),
            ));
        }
        Ok(())
    }

    fn check_batch(
        &self,
        cfg: &AppConfig,
        source: &str,
        tracked: usize,
        changes: Changes,
        approval: Option<&str>,
    ) -> Result<bool, SyncError> {
        if approval.is_none() && !exceeds_limit(changes.len(), tracked) {
            return Ok(false);
        }
        let bytes = serde_json::to_vec(&(
            config_fingerprint(cfg),
            &cfg.sync_direction,
            source,
            tracked,
            &changes,
        ))
        .map_err(db_error)?;
        let revision = crate::s3_client::compute_md5_bytes(&bytes);
        if approval == Some(&revision) || changes.is_empty() {
            self.db
                .connection()
                .lock()
                .unwrap()
                .execute("DELETE FROM sync_meta WHERE key='mass_review'", [])
                .map_err(db_error)?;
            self.emit_void("sync:health-changed");
            return Ok(false);
        }
        let count = |kind: &str| {
            changes
                .values()
                .filter(|actions| actions.iter().any(|(action, _, _)| action == kind))
                .count()
        };
        let review = MassReview {
            revision,
            source: source.into(),
            tracked,
            affected: changes.len(),
            deletions: count("Delete"),
            renames: count("Rename") + count("Move"),
            examples: changes.keys().take(5).cloned().collect(),
        };
        self.db
            .connection()
            .lock()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO sync_meta(key,value) VALUES ('mass_review',?1)",
                [serde_json::to_string(&review).map_err(db_error)?],
            )
            .map_err(db_error)?;
        self.emit_void("sync:health-changed");
        if approval.is_some() {
            return Err(stale());
        }
        Ok(true)
    }

    pub(super) fn guard_scan(
        &self,
        cfg: &AppConfig,
        entries: &HashMap<String, FileEntry>,
        objects: &[S3ObjectInfo],
        active_deletes: &HashSet<String>,
        approval: Option<&str>,
    ) -> Result<bool, SyncError> {
        let direction = SyncDirection::from_config(cfg);
        if approval.is_none() && (direction.is_upload_only() || entries.len() < 5) {
            return Ok(false);
        }
        let remote: HashMap<_, _> = objects
            .iter()
            .map(|o| (o.key.as_str(), o.etag.as_str()))
            .collect();
        let reviews: HashSet<_> = self
            .deletion_reviews()?
            .into_iter()
            .map(|r| r.s3_key)
            .collect();
        let base = Path::new(&cfg.local_path);
        let mut changes = Changes::new();
        let mut tracked = 0;
        for (key, entry) in entries {
            let path = Path::new(&entry.local_path);
            if key.ends_with('/')
                || scoped_key(key, cfg).is_err()
                || !path_within_sync_folder(path, base)
                || is_excluded(path, &cfg.exclusion_patterns)
            {
                continue;
            }
            tracked += 1;
            if active_deletes.contains(key) || reviews.contains(key) {
                continue;
            }
            let etag = remote.get(key.as_str()).copied();
            let missing = !path
                .try_exists()
                .map_err(|e| SyncError::Io(e.to_string()))?;
            let action = if etag.is_none()
                || (missing && matches!(direction, SyncDirection::Bidirectional))
            {
                "Delete"
            } else if etag != entry.last_sync_etag.as_deref() {
                "Download"
            } else {
                continue;
            };
            changes.insert(
                key.clone(),
                vec![(
                    action.into(),
                    etag.map(str::to_owned),
                    (!missing).then(|| "local".to_owned()),
                )],
            );
        }
        if approval.is_some() || exceeds_limit(changes.len(), tracked) {
            for (key, actions) in &mut changes {
                if actions[0].2.is_some() {
                    actions[0].2 = Some(compute_md5(Path::new(&entries[key].local_path))?);
                }
            }
        }
        self.check_batch(cfg, "scan", tracked, changes, approval)
    }

    pub(super) fn guard_queue(
        &self,
        cfg: &AppConfig,
        approval: Option<&str>,
    ) -> Result<Option<i64>, SyncError> {
        let pending = self.queue_manager.get_all_pending_ordered()?;
        let last = pending.iter().map(|item| item.id).max().unwrap_or(0);
        if pending.len() < 5 && approval.is_none() {
            return Ok(Some(last));
        }
        let entries: HashSet<_> = self
            .db
            .list_file_entries()
            .map_err(db_error)?
            .into_iter()
            .filter(|entry| !entry.s3_key.ends_with('/'))
            .map(|entry| entry.s3_key)
            .collect();
        let mut changes = Changes::new();
        let mut paths = HashMap::new();
        for item in pending {
            let op = item.operation;
            if op.operation_type == SyncOperationType::Download || !entries.contains(&op.s3_key) {
                continue;
            }
            let actions = changes.entry(op.s3_key.clone()).or_default();
            let action = (op.operation_type.as_str().to_owned(), op.extra, None);
            if !actions.contains(&action) {
                actions.push(action);
            }
            paths.insert(op.s3_key, PathBuf::from(op.local_path));
        }
        if approval.is_none() && !exceeds_limit(changes.len(), entries.len()) {
            return Ok(Some(last));
        }
        let base = Path::new(&cfg.local_path);
        fs::read_dir(base).map_err(|e| SyncError::Io(e.to_string()))?;
        for (key, actions) in &mut changes {
            let path = &paths[key];
            require_local_path(path, base)?;
            if path.is_file() {
                actions[0].2 = Some(compute_md5(path)?);
            }
        }
        let blocked = self.check_batch(cfg, "queue", entries.len(), changes, approval)?;
        Ok((!blocked).then_some(last))
    }

    pub async fn approve_mass_review(self: &Arc<Self>, revision: &str) -> Result<(), SyncError> {
        let _reconciliation = self.reconciliation_lock.lock().await;
        let _batch = self.batch_lock.lock().await;
        let review = self
            .mass_review()?
            .filter(|r| r.revision == revision)
            .ok_or_else(stale)?;
        if !self.network_detector.is_online() {
            return Err(SyncError::S3(tr("Offline", "Sem conexão").into()));
        }
        if review.source == "scan" {
            self.reconcile_remote(Some(revision)).await?;
            self.report_check(Verification::Verified);
            self.drain_checked_queue(None).await?;
        } else {
            self.drain_checked_queue(Some(revision)).await?;
        }
        self.emit_void("sync:health-changed");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_count_distinct_tracked_keys() {
        assert!(!exceeds_limit(4, 4));
        assert!(!exceeds_limit(5, 17));
        assert!(exceeds_limit(5, 16));
        assert!(exceeds_limit(6, 20));
        assert!(!exceeds_limit(19, 1000));
        assert!(exceeds_limit(20, 1000));
    }
}
