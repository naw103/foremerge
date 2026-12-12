//! Continuous delivery for one already linked repository. Only safe diagnostics
//! are logged, and the same verified sync/outbox paths serve every invocation.

use crate::{Foremerge, cloud};
use anyhow::Result;
use rusqlite::params;
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::task::JoinHandle;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchUpdate {
    pub project_id: String,
    pub verified_cursor: u64,
    pub applied_cursor: u64,
    pub projection_lag_events: u64,
    pub pending_commands: u64,
    pub high_conflict_ids: Vec<String>,
    pub delivery_error_code: Option<String>,
}

pub async fn cycle(service: &Foremerge, cwd: &Path) -> Result<WatchUpdate> {
    let initial = cloud::sync(service.store(), cwd, cloud::SyncOptions::default()).await?;
    let mut delivery_error_code = None;
    let status = if initial.status.outbox_ready > 0 {
        if let Err(error) =
            cloud::flush_outbox(service.store(), cwd, cloud::DeliveryOptions::default()).await
        {
            delivery_error_code = Some(cloud::error_code(&error));
        }
        // A delivery error must not prevent the first publisher from seeing
        // remote conflicts. The outbox retains its original retry semantics.
        cloud::sync(service.store(), cwd, cloud::SyncOptions::default())
            .await?
            .status
    } else {
        initial.status
    };
    let project_id = status.project_id.clone().unwrap_or_default();
    let conn = service.store().lock()?;
    let mut statement = conn.prepare(
        "SELECT alias.cloud_conflict_id FROM cloud_conflict_aliases alias
         JOIN conflicts c ON c.id=alias.local_conflict_id
         WHERE alias.tenant_id=?1 AND alias.project_id=?2
           AND c.severity='HIGH' AND c.status IN ('OPEN','COORDINATING')
         ORDER BY alias.cloud_conflict_id",
    )?;
    let high_conflict_ids = statement
        .query_map(params![status.tenant_id, project_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(WatchUpdate {
        project_id,
        verified_cursor: status.verified_cache_cursor,
        applied_cursor: status.applied_projection_cursor,
        projection_lag_events: status.projection_lag_events,
        pending_commands: status.outbox_pending_or_in_flight,
        high_conflict_ids,
        delivery_error_code,
    })
}

pub fn retry_delay(interval: u64, consecutive_failures: u32) -> Duration {
    Duration::from_secs(
        interval
            .clamp(1, 60)
            .saturating_mul(1_u64 << consecutive_failures.min(6))
            .min(60),
    )
}

/// Dropping the guard stops background work when its MCP session ends.
pub struct BackgroundSync(JoinHandle<()>);

impl Drop for BackgroundSync {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub fn spawn_background(service: Foremerge, cwd: PathBuf) -> Option<BackgroundSync> {
    if !cloud::status(service.store(), &cwd).ok()?.linked {
        return None;
    }
    Some(BackgroundSync(tokio::spawn(async move {
        let mut failures = 0_u32;
        let mut previous = None;
        loop {
            match cycle(&service, &cwd).await {
                Ok(update) => {
                    failures = 0;
                    if previous.as_ref() != Some(&update) && !update.high_conflict_ids.is_empty() {
                        eprintln!(
                            "Foremerge Cloud: HIGH conflicts {}. Re-check conflicts before continuing.",
                            update.high_conflict_ids.join(", ")
                        );
                    }
                    previous = Some(update);
                }
                Err(error) => {
                    let code = cloud::error_code(&error);
                    if matches!(
                        code.as_str(),
                        "NOT_LINKED" | "INVALID_GRANT" | "CREDENTIAL_REVOKED"
                    ) {
                        break;
                    }
                    if failures == 0 {
                        eprintln!(
                            "Foremerge Cloud background sync degraded: {code}. Local work and the durable outbox are preserved."
                        );
                    }
                    failures = failures.saturating_add(1);
                }
            }
            tokio::time::sleep(retry_delay(5, failures)).await;
        }
    })))
}

/// An attachment for MCP tool results. Query only the active tenant/project;
/// cached records from a retired link must never become current warnings.
pub fn attention(service: &Foremerge) -> Result<Option<serde_json::Value>> {
    use rusqlite::OptionalExtension;
    let conn = service.store().lock()?;
    let state = conn.query_row(
        "SELECT link.project_id, COALESCE(r.cursor,0), COALESCE(p.applied_cursor,0), r.last_error_code
         FROM cloud_link_generations link
         LEFT JOIN cloud_replication_state r ON r.project_id=link.project_id
         LEFT JOIN cloud_projection_state p ON p.project_id=link.project_id
         WHERE link.state='ACTIVE'",
        [],
        |row| Ok((row.get::<_,String>(0)?, row.get::<_,i64>(1)?, row.get::<_,i64>(2)?, row.get::<_,Option<String>>(3)?)),
    ).optional()?;
    let Some((project_id, verified, applied, last_error)) = state else {
        return Ok(None);
    };
    let mut statement = conn.prepare(
        "SELECT alias.cloud_conflict_id FROM cloud_conflict_aliases alias
         JOIN cloud_link_generations link ON link.project_id=alias.project_id AND link.tenant_id=alias.tenant_id
         JOIN conflicts c ON c.id=alias.local_conflict_id
         WHERE link.state='ACTIVE' AND c.severity='HIGH' AND c.status IN ('OPEN','COORDINATING')
         ORDER BY alias.cloud_conflict_id LIMIT 100",
    )?;
    let conflicts = statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if conflicts.is_empty() && verified == applied && last_error.is_none() {
        return Ok(None);
    }
    Ok(Some(serde_json::json!({
        "cloud_coordination_attention": {
            "project_id": project_id,
            "verified_cursor": verified,
            "applied_cursor": applied,
            "last_error_code": last_error,
            "high_conflict_ids": conflicts,
            "instruction": "Re-check conflicts and Cloud freshness before continuing. A degraded or partial projection does not prove work is conflict-free."
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retries_are_bounded_and_recover_to_the_poll_interval() {
        assert_eq!(retry_delay(5, 0), Duration::from_secs(5));
        assert_eq!(retry_delay(5, 1), Duration::from_secs(10));
        assert_eq!(retry_delay(5, 2), Duration::from_secs(20));
        assert_eq!(retry_delay(5, 200), Duration::from_secs(60));
        assert_eq!(retry_delay(0, 0), Duration::from_secs(1));
        assert_eq!(retry_delay(u64::MAX, 0), Duration::from_secs(60));
    }
    #[tokio::test]
    async fn an_unlinked_repository_does_not_spawn_or_sync() {
        let dir = tempfile::tempdir().unwrap();
        std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        let service = Foremerge::new(crate::Store::in_memory().unwrap());
        assert!(spawn_background(service.clone(), dir.path().to_path_buf()).is_none());
        assert!(
            cycle(&service, dir.path())
                .await
                .unwrap_err()
                .to_string()
                .contains("NOT_LINKED")
        );
    }
}
