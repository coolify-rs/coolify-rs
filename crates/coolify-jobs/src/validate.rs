//! Port of upstream `App\Actions\Server\ValidateServer` and the `Server`
//! methods it calls (`validateConnection`, `validateOS`,
//! `validatePrerequisites`, `validateDockerEngine`, `validateDockerCompose`,
//! `validateDockerEngineVersion`). The Livewire flow differs only in wording
//! and in what happens after success (proxy start, server details), which
//! coolify-rs does not port.

use coolify_db::servers::{self, ColumnValue, Row};
use coolify_remote::{RunOptions, Target};

use crate::checks::{self, Wording};
use crate::server::ServerInfo as Server;
use crate::server_ops::host_key;
use crate::server_ops::install::DockerEngineState;
use crate::{Jobs, Progress};

/// `Server::setValidationLogsAttribute`: redacted, then purified.
fn stored_logs(message: &str) -> String {
    coolify_compat::purify::validation_logs(&coolify_compat::redact::redact_text(message, &[], &[]))
}

pub(crate) async fn run(
    jobs: &Jobs,
    server_id: i64,
    team_id: i64,
    uuid: &str,
    wording: Wording,
) -> Result<(), String> {
    let db = &jobs.0.db;
    let row = servers::find(db, team_id, uuid)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Server not found.")?;
    if row.id != server_id {
        return Err("Server not found.".into());
    }
    let s = Server::from_row(&row);
    let transferred = s.transferred;
    // v4.7.5 `validateConnection()`: a validation enables a disabled self-hosted server again,
    // but only when the connection works.
    let re_enabling = s.can_be_re_enabled() && !s.has_placeholder_ip();
    let s = if re_enabling { s.force_enabled() } else { s };
    let v = Validation {
        jobs,
        s,
        wording,
        re_enabling,
    };

    if transferred {
        v.server_columns(&[
            (
                "validation_logs",
                ColumnValue::Text(Some(stored_logs(checks::TRANSFERRED))),
            ),
            ("is_validating", ColumnValue::Bool(false)),
        ])
        .await?;
        return v.fail(checks::TRANSFERRED.into());
    }
    v.server_columns(&[("validation_logs", ColumnValue::Text(None))])
        .await?;
    // The provider checks of `ValidateServer::handle`.
    if let Some(message) = crate::cloud::validation_block(jobs, &row).await? {
        return v.log_failure(message).await;
    }
    v.steps().await
}

struct Validation<'a> {
    jobs: &'a Jobs,
    s: Server,
    wording: Wording,
    /// The server was disabled when the validation started (`$isReEnabling`).
    re_enabling: bool,
}

/// `validatePrerequisites()`: the commands missing on the server.
async fn prerequisite_checks(
    remote: &coolify_remote::Remote,
    target: &Target,
) -> Vec<&'static str> {
    let mut missing = Vec::new();
    for cmd in ["git", "curl", "jq"] {
        let script = format!("command -v {cmd}");
        let found = remote
            .run_quiet(
                target,
                &[script.as_str()],
                RunOptions::op("validate.prerequisites"),
            )
            .await;
        if !checks::php_truthy(found.as_deref()) {
            missing.push(cmd);
        }
    }
    missing
}

impl Validation<'_> {
    fn progress(&self, f: impl FnOnce(&mut Progress)) {
        self.jobs.set_progress(self.s.id, f);
    }

    async fn server_columns(&self, values: &[(&'static str, ColumnValue)]) -> Result<(), String> {
        servers::update_if_changed(&self.jobs.0.db, Row::Server(self.s.id), values, Jobs::now())
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn settings(&self, values: &[(&'static str, ColumnValue)]) -> Result<(), String> {
        servers::update_if_changed(
            &self.jobs.0.db,
            Row::Settings(self.s.id),
            values,
            Jobs::now(),
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    /// Stores the message in `validation_logs` and fails the job.
    async fn log_failure(&self, message: String) -> Result<(), String> {
        let stored = stored_logs(&message);
        self.server_columns(&[("validation_logs", ColumnValue::Text(Some(stored.clone())))])
            .await?;
        self.fail(stored)
    }

    fn fail(&self, message: String) -> Result<(), String> {
        self.progress(|p| p.error = Some(message.clone()));
        Err(message)
    }

    async fn target(&self) -> Result<Target, String> {
        self.s.target(self.jobs).await
    }

    async fn steps(&self) -> Result<(), String> {
        let remote = self.jobs.remote();

        // validateConnection(): one attempt, so a host that is not the user's
        // does not see repeated failed logins.
        if self.re_enabling {
            // `forceEnableServer()`.
            self.settings(&[("force_disabled", ColumnValue::Bool(false))])
                .await?;
        }
        let (uptime, error, target) = if self.s.skipped() {
            (false, "Server skipped.".to_owned(), None)
        } else {
            host_key::before_validation(self.jobs, &self.s).await;
            match self.target().await {
                Err(e) => (false, e, None),
                Ok(t) => match remote
                    .run(
                        &t,
                        &["ls /"],
                        RunOptions::op("validate.connection").attempts(1),
                    )
                    .await
                {
                    Ok(_) => {
                        host_key::learn_now(self.jobs, &self.s).await;
                        (true, String::new(), Some(t))
                    }
                    Err(e) => (
                        false,
                        host_key::validation_error(self.jobs, &self.s, e.message).await,
                        None,
                    ),
                },
            }
        };
        if self.re_enabling && !uptime {
            // `forceDisableServer()`.
            self.settings(&[("force_disabled", ColumnValue::Bool(true))])
                .await?;
        }
        // A skipped server keeps its flag; any other outcome records it.
        if !self.s.skipped() && self.s.setting_bool("is_reachable") != Some(uptime) {
            // ServerReachabilityChanged only drives notifications, which are not ported.
            self.settings(&[("is_reachable", ColumnValue::Bool(uptime))])
                .await?;
        }
        self.progress(|p| p.uptime = Some(uptime));
        let Some(t) = target.filter(|_| uptime) else {
            return self.log_failure(checks::unreachable_message(&error)).await;
        };

        // validateOS(): this call throws on failure, which fails the job without a log.
        let os_release = remote
            .run(&t, &["cat /etc/os-release"], RunOptions::op("validate.os"))
            .await
            .map_err(|e| e.message)?;
        let os_group = checks::supported_os_from_os_release(os_release.as_deref());
        self.progress(|p| p.supported_os_type = Some(os_group.is_some()));
        let Some(os_group) = os_group else {
            return self.log_failure(checks::os_message(self.wording)).await;
        };

        // ValidatePrerequisites. The UI (`ValidateAndInstall` with install=true) installs them.
        let mut missing = prerequisite_checks(remote, &t).await;
        if !missing.is_empty() && self.wording == Wording::Ui {
            for _ in 0..3 {
                if let Ok(commands) = crate::server_ops::install::prerequisite_commands(os_group) {
                    let refs: Vec<&str> = commands.iter().map(String::as_str).collect();
                    if let Err(e) = remote
                        .run(&t, &refs, RunOptions::op("server.install_prerequisites"))
                        .await
                    {
                        tracing::warn!(
                            server_id = self.s.id,
                            error = %e.message,
                            "installing prerequisites failed"
                        );
                    }
                }
                missing = prerequisite_checks(remote, &t).await;
                if missing.is_empty() {
                    break;
                }
            }
            self.progress(|p| p.prerequisites_installed = Some(missing.is_empty()));
            if !missing.is_empty() {
                return self
                    .log_failure(checks::prerequisites_install_failed_message(&missing))
                    .await;
            }
        }
        self.progress(|p| p.prerequisites_installed = Some(missing.is_empty()));
        if !missing.is_empty() {
            return self
                .log_failure(checks::prerequisites_message(self.wording, &missing))
                .await;
        }

        // validateDockerEngine() and validateDockerCompose(), both always run.
        let mut engine = self.docker_engine(&t).await?;
        let mut compose = match self.compose_ready(&t).await {
            Ok(compose) => compose,
            Err(error) => {
                engine = DockerEngineState::Unavailable(error);
                false
            }
        };
        self.settings(&[(
            "is_usable",
            ColumnValue::Bool(matches!(engine, DockerEngineState::Ready) && compose),
        )])
        .await?;
        if self.wording == Wording::Ui
            && crate::server_ops::install::docker_needs_install(&engine, compose)
        {
            for _ in 0..3 {
                match crate::server_ops::Srv::load(self.jobs, self.s.id).await {
                    Ok(srv) => {
                        if let Err(e) =
                            crate::server_ops::install::install_docker(&srv, os_group).await
                        {
                            tracing::warn!(
                                server_id = self.s.id,
                                error = %e,
                                "installing Docker failed"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!(server_id = self.s.id, error = %e, "installing Docker failed");
                    }
                }
                let probed_engine = self.docker_engine(&t).await?;
                let probed_compose = self.compose_ready(&t).await;
                match probed_compose {
                    Ok(probed_compose) => {
                        engine = probed_engine;
                        compose = probed_compose;
                    }
                    Err(error) => {
                        engine = DockerEngineState::Unavailable(error);
                        compose = false;
                    }
                }
                self.settings(&[(
                    "is_usable",
                    ColumnValue::Bool(matches!(engine, DockerEngineState::Ready) && compose),
                )])
                .await?;
                if !crate::server_ops::install::docker_needs_install(&engine, compose) {
                    break;
                }
            }
        }
        let docker = matches!(engine, DockerEngineState::Ready);
        self.progress(|p| {
            p.docker_installed = Some(docker);
            p.docker_compose_installed = Some(compose);
        });
        if !docker || !compose {
            self.settings(&[("is_usable", ColumnValue::Bool(false))])
                .await?;
            let message = match &engine {
                DockerEngineState::DaemonStopped(_) => checks::docker_daemon_stopped_message(),
                DockerEngineState::Unavailable(error) => checks::docker_check_failed_message(error),
                DockerEngineState::NotInstalled | DockerEngineState::Ready => {
                    if self.wording == Wording::Ui {
                        checks::docker_install_failed_message(self.wording)
                    } else {
                        checks::docker_missing_message(self.wording)
                    }
                }
            };
            return self.log_failure(message).await;
        }

        // validateDockerEngineVersion().
        let raw = remote
            .run_quiet(
                &t,
                &["docker version --format json"],
                RunOptions::op("validate.docker_version"),
            )
            .await;
        let version = checks::docker_engine_version_from_json(raw.as_deref());
        let stored = checks::parse_docker_engine_version(version.as_deref());
        self.settings(&[
            ("docker_version", ColumnValue::Text(stored.clone())),
            ("docker_version_checked_at", ColumnValue::Time(Jobs::now())),
        ])
        .await?;
        let compose_raw = remote
            .run_quiet(
                &t,
                &["docker compose version --short"],
                RunOptions::op("validate.compose_version"),
            )
            .await;
        self.settings(&[
            (
                "compose_version",
                ColumnValue::Text(checks::parse_docker_engine_version(compose_raw.as_deref())),
            ),
            ("compose_version_checked_at", ColumnValue::Time(Jobs::now())),
        ])
        .await?;
        let new_enough = checks::check_minimum_docker_engine_version(version.as_deref()).is_some();
        if new_enough {
            self.settings(&[
                ("is_reachable", ColumnValue::Bool(true)),
                ("is_usable", ColumnValue::Bool(true)),
            ])
            .await?;
        } else {
            self.settings(&[("is_usable", ColumnValue::Bool(false))])
                .await?;
        }
        self.progress(|p| p.docker_version = Some(new_enough));
        if !new_enough {
            return self
                .log_failure(checks::docker_version_message(
                    stored.as_deref(),
                    &self.s.user,
                ))
                .await;
        }
        if self.wording == Wording::Ui {
            // Livewire marks the validation finished.
            self.server_columns(&[("is_validating", ColumnValue::Bool(false))])
                .await?;
        }
        Ok(())
    }

    async fn compose_ready(&self, t: &Target) -> Result<bool, String> {
        crate::server_ops::install::probe_docker_compose(self.jobs.remote(), t).await
    }

    /// `validateDockerEngine()`.
    async fn docker_engine(&self, t: &Target) -> Result<DockerEngineState, String> {
        let remote = self.jobs.remote();
        let engine = crate::server_ops::install::probe_docker_engine(remote, t).await;
        if matches!(engine, DockerEngineState::Ready) && !self.s.is_build_server() {
            remote
                .run_quiet(
                    t,
                    // v4.7.9 `validateCoolifyNetwork()`: `dockerProxyNetworkEnsureCommand('coolify')`.
                    &[
                        crate::server_ops::proxy::docker_proxy_network_ensure_command("coolify")
                            .as_str(),
                    ],
                    RunOptions::op("validate.network"),
                )
                .await;
        }
        Ok(engine)
    }
}
