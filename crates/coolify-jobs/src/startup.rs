//! The safe startup tasks of upstream's `app:init`, run at `coolify-rs serve` and `boot` unless
//! `COOLIFY_RS_SKIP_STARTUP_CLEANUP` is set: environment-name slash fix, `cleanup:names`, and the
//! recovery of interrupted deployments, resource starts/imports, scheduled tasks and database
//! backups. Telemetry, CDN reads and other network work of `app:init` are intentionally absent.

use coolify_db::startup as db_startup;

use crate::Jobs;

impl Jobs {
    /// `Init::replaceSlashInEnvironmentName`.
    pub async fn fix_environment_names(&self) -> usize {
        match db_startup::fix_environment_slashes(&self.0.db, Self::now()).await {
            Ok(count) => {
                if count > 0 {
                    tracing::info!(count, "fixed environment names containing slashes");
                }
                usize::try_from(count).unwrap_or(usize::MAX)
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not fix environment names");
                0
            }
        }
    }

    /// `cleanup:names`.
    pub async fn cleanup_names(&self) -> db_startup::NameCleanup {
        match db_startup::cleanup_names(&self.0.db, Self::now()).await {
            Ok(report) => {
                if report.cleaned > 0 || report.skipped > 0 {
                    tracing::info!(
                        cleaned = report.cleaned,
                        skipped = report.skipped,
                        "name cleanup finished"
                    );
                }
                report
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not clean names");
                db_startup::NameCleanup::default()
            }
        }
    }

    /// `Init`: fail the database backup executions this host left running.
    pub async fn fail_interrupted_database_backups(&self) -> usize {
        let host = coolify_db::worker_host::worker_host();
        match db_startup::fail_interrupted_database_backups(&self.0.db, host, Self::now()).await {
            Ok(count) => {
                if count > 0 {
                    tracing::warn!(count, "failed interrupted database backup executions");
                }
                usize::try_from(count).unwrap_or(usize::MAX)
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not fail interrupted database backups");
                0
            }
        }
    }

    /// `ResourceStartActivity::failInterrupted`: fail stale queued or running database starts,
    /// database imports and service starts left behind at startup; fresh or other-host rows stay.
    pub async fn fail_interrupted_resource_activities(&self) -> usize {
        match db_startup::fail_interrupted_resource_activities(&self.0.db, Self::now()).await {
            Ok(count) => {
                if count > 0 {
                    tracing::warn!(
                        count,
                        "failed interrupted database/service starts and database imports"
                    );
                }
                usize::try_from(count).unwrap_or(usize::MAX)
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "could not fail interrupted database/service starts and imports"
                );
                0
            }
        }
    }

    /// The `app:init` startup cleanup, in upstream's order where it matters. Each step logs its
    /// own failure and the next one still runs; none of them touches the network.
    pub async fn run_startup_tasks(&self) {
        self.fix_environment_names().await;
        self.cleanup_names().await;
        self.fail_interrupted_deployments().await;
        self.fail_interrupted_resource_activities().await;
        self.fail_interrupted_scheduled_tasks().await;
        self.fail_interrupted_database_backups().await;
    }
}
