//! Private key rotation (upstream v4.7.5): `RotatePrivateKeyJob`,
//! `RemoveRotatedAuthorizedKeyJob` and the state `Livewire\Security\PrivateKey\Rotate` reads.
//!
//! Upstream keeps the result in the cache and the jobs in the queue. Here the result is in the
//! process (`MARKS`), and the removal of the old key waits in a task. A small spool file in the
//! data directory records a pending removal (server id, server uuid and team, old key ids and
//! uuid, old public key body, due time and a marker token) before the server moves, so
//! `resume_pending_removals` schedules it again after a restart without shortening the grace
//! period or acting on a newer marker. If the old key still cannot be removed,
//! it stays in `authorized_keys`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use coolify_compat::sshkey;
use coolify_db::private_keys::{self, KeyRow, NewKey};
use coolify_db::servers::{self, ColumnValue};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::authorized_keys::{self, KeyEditError, OLD_KEY_NOT_FOUND};
use super::{MARKS, Srv, install};
use crate::Jobs;

/// `RotatePrivateKeyJob::RESULT_TTL_SECONDS`.
pub const RESULT_TTL_SECONDS: u64 = 86400;
/// `RotatePrivateKeyJob::OLD_KEY_PENDING`: the server moved; the old key is removed later.
pub const OLD_KEY_PENDING: &str = "moved_old_pending";
/// `RemoveRotatedAuthorizedKeyJob::GRACE_SECONDS`: the shortest wait before the old key is
/// removed. A server waits at least its deployment timeout.
const GRACE_SECONDS: i64 = 3600;
/// `RotatePrivateKeyJob::$timeout`.
const ROTATION_TIMEOUT_SECONDS: u64 = 1800;
/// `RemoveRotatedAuthorizedKeyJob::$backoff`.
const REMOVE_BACKOFF_SECONDS: [u64; 2] = [300, 1800];

/// `RotatePrivateKeyJob::cacheKey()`.
pub fn cache_key(private_key_uuid: &str) -> String {
    format!("private-key-rotation:{private_key_uuid}")
}

/// `Cache::get(RotatePrivateKeyJob::cacheKey($key))`.
pub fn state(private_key_uuid: &str) -> Option<Map<String, Value>> {
    let stored = MARKS.get(&cache_key(private_key_uuid))?;
    match serde_json::from_str(&stored).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn store_state(private_key_uuid: &str, state: &Map<String, Value>) {
    MARKS.put(
        cache_key(private_key_uuid),
        Value::Object(state.clone()).to_string(),
        Duration::from_secs(RESULT_TTL_SECONDS),
    );
}

/// A server moved to the new key; the old key is removed from `authorized_keys` at `due_at`.
/// Only public data is stored: ids, the server identity (uuid and team), the old key uuid and
/// the old public key body already in `authorized_keys` (never the private key). `marker_id`
/// fences a recorded removal from older timers/retries after rotations such as A->B->A->C.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRemoval {
    pub marker_id: String,
    pub server_id: i64,
    pub server_uuid: String,
    pub team_id: i64,
    pub old_key_id: i64,
    pub old_key_uuid: String,
    pub old_public_key_body: String,
    /// Unix timestamp in seconds: the end of the grace period (`delaySeconds()`).
    pub due_at: i64,
}

impl PendingRemoval {
    fn is_valid(&self) -> bool {
        !self.marker_id.trim().is_empty()
            && self.server_id >= 0
            && !self.server_uuid.trim().is_empty()
            && self.team_id >= 0
            && self.old_key_id >= 0
            && !self.old_key_uuid.trim().is_empty()
            && sshkey::public_key_fingerprint(&self.old_public_key_body).is_some()
    }
}

/// A unique token for one spool entry. A new rotation of the same server/old key replaces the
/// entry with a new token, so an older timer or retry cannot remove the new key or its marker.
fn new_marker_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "{}-{}-{sequence}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    )
}

fn same_identity(
    pending: &PendingRemoval,
    server_id: i64,
    server_uuid: &str,
    team_id: i64,
) -> bool {
    pending.server_id == server_id
        && pending.server_uuid == server_uuid
        && pending.team_id == team_id
}

fn spool_dir_for(data_dir: &Path) -> PathBuf {
    data_dir.join("private-key-removals")
}

fn spool_file_name(server_id: i64, old_key_id: i64) -> String {
    format!("{server_id}-{old_key_id}.json")
}

fn ensure_private_dir(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("could not protect {}: {e}", dir.display()))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Lock a stable sibling, not the JSON inode replaced by rename. Keep the empty lock file:
/// unlinking it would let another process lock a different inode for the same server/key.
async fn lock_pending_removal(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path.with_extension("lock"))?;
    // Only wait on contention. Never block a Tokio worker waiting for another process.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Writes the pending removal atomically in `dir`. A crash after this returns leaves a file that
/// `resume_pending_removals` picks up; it never removes a key the server uses again. A valid
/// entry for another server identity or key is never overwritten, and a later rotation of the
/// same old key keeps the later of the two due times.
async fn record_pending_removal_in(
    dir: &Path,
    pending: &PendingRemoval,
) -> Result<PendingRemoval, String> {
    if !pending.is_valid() {
        return Err("the pending removal has no valid old public key".to_owned());
    }
    ensure_private_dir(dir)?;
    let name = spool_file_name(pending.server_id, pending.old_key_id);
    let path = dir.join(&name);
    let _guard = lock_pending_removal(&path)
        .await
        .map_err(|e| format!("could not lock {}: {e}", path.display()))?;
    let mut stored = pending.clone();
    if let Some(existing) = read_pending_removal(&path) {
        let same_server = same_identity(
            &existing,
            pending.server_id,
            &pending.server_uuid,
            pending.team_id,
        );
        let same_key = existing.old_key_id == pending.old_key_id
            && existing.old_key_uuid == pending.old_key_uuid
            && existing.old_public_key_body == pending.old_public_key_body;
        if !same_server || !same_key {
            return Err(format!(
                "{} belongs to another server identity or key; keeping it",
                path.display()
            ));
        }
        stored.due_at = stored.due_at.max(existing.due_at);
    }
    let bytes = serde_json::to_vec(&stored).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!(
        "{name}.tmp-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    if let Err(e) = write_private_file(&tmp, &bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("could not write {}: {e}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("could not store {}: {e}", path.display()));
    }
    Ok(stored)
}

fn read_pending_removal(path: &Path) -> Option<PendingRemoval> {
    let bytes = fs::read(path).ok()?;
    let pending = serde_json::from_slice::<PendingRemoval>(&bytes).ok()?;
    pending.is_valid().then_some(pending)
}

fn pending_removal_is_current(path: &Path, expected: &PendingRemoval) -> bool {
    read_pending_removal(path).is_some_and(|current| current == *expected)
}

fn pending_removals_in(dir: &Path) -> Vec<(PathBuf, PendingRemoval)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(pending) = serde_json::from_slice::<PendingRemoval>(&bytes) else {
            tracing::warn!(path = %path.display(), "ignoring an unreadable pending key removal");
            continue;
        };
        if !pending.is_valid() {
            tracing::warn!(path = %path.display(), "ignoring an invalid pending key removal");
            continue;
        }
        out.push((path, pending));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

async fn clear_pending_removal_with(
    path: &Path,
    expected: &PendingRemoval,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) {
    let _guard = match lock_pending_removal(path).await {
        Ok(guard) => guard,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "could not lock pending key removal; keeping it");
            return;
        }
    };
    if !pending_removal_is_current(path, expected) {
        return;
    }
    match remove(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "could not remove a finished pending key removal");
        }
    }
}

/// Removes the spool entry only when it still is the exact removal this task owns. An older
/// timer or retry must not delete the entry a newer rotation recorded for the same server/key.
async fn clear_pending_removal_if_current(path: &Path, expected: &PendingRemoval) {
    clear_pending_removal_with(path, expected, |p| fs::remove_file(p)).await;
}

fn remaining_wait_seconds(due_at: i64, now: i64) -> u64 {
    u64::try_from(due_at.saturating_sub(now)).unwrap_or(0)
}

async fn record_pending_removal(
    jobs: &Jobs,
    pending: &PendingRemoval,
) -> Result<(PathBuf, PendingRemoval), String> {
    let dir = spool_dir_for(jobs.remote().data_dir());
    let path = dir.join(spool_file_name(pending.server_id, pending.old_key_id));
    match record_pending_removal_in(&dir, pending).await {
        Ok(stored) => Ok((path, stored)),
        Err(e) => {
            tracing::warn!(
                server_id = pending.server_id,
                old_key_id = pending.old_key_id,
                error = %e,
                "private key rotation: could not persist the removal of the old key"
            );
            Err(e)
        }
    }
}

fn removal_allowed(jobs: &Jobs) -> bool {
    match jobs.0.db.ensure_writable() {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "private key rotation: read-only mode, keeping the pending removal"
            );
            false
        }
    }
}

/// `RemoveRotatedAuthorizedKeyJob` entries a restart left in the data directory: schedules each
/// one for the remaining part of its grace period. Never shortens the wait. Read-only mode does
/// not resume any removal, and each task checks again before acting.
pub fn resume_pending_removals(jobs: &Jobs) {
    if !removal_allowed(jobs) {
        return;
    }
    let dir = spool_dir_for(jobs.remote().data_dir());
    for (path, pending) in pending_removals_in(&dir) {
        let wait = remaining_wait_seconds(pending.due_at, chrono::Utc::now().timestamp());
        spawn_remove_rotated_key(jobs, pending, path, Duration::from_secs(wait));
    }
}

/// `config('app.id') ?: config('app.url')`: what the comment of an added key names.
fn instance() -> String {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    var("APP_ID")
        .or_else(|| var("APP_URL"))
        .unwrap_or_else(|| "http://localhost".to_owned())
}

/// `RemoveRotatedAuthorizedKeyJob::delaySeconds()`.
pub fn delay_seconds(dynamic_timeout: Option<i64>) -> i64 {
    GRACE_SECONDS.max(dynamic_timeout.unwrap_or(0) + 300)
}

/// `CarbonInterval::seconds($delay)->cascade()->forHumans(['parts' => 2])`.
pub fn interval_for_humans(seconds: i64) -> String {
    let units = [
        ("week", 604_800),
        ("day", 86_400),
        ("hour", 3_600),
        ("minute", 60),
        ("second", 1),
    ];
    let mut rest = seconds.max(0);
    let mut parts = Vec::new();
    for (name, size) in units {
        let count = rest / size;
        rest %= size;
        if count > 0 && parts.len() < 2 {
            parts.push(format!(
                "{count} {name}{}",
                if count == 1 { "" } else { "s" }
            ));
        }
    }
    if parts.is_empty() {
        return "1 second".to_owned();
    }
    parts.join(" ")
}

/// `RotatePrivateKeyJob::errorWithoutHost()`: the UI shows server names only, so the host
/// address is removed from SSH errors.
pub fn error_without_host(ip: &str, message: &str) -> String {
    let redacted = coolify_compat::redact::redact_text(message, &[], &[]);
    let message = if ip.is_empty() {
        redacted
    } else {
        redacted.replace(ip, "the server")
    };
    let prefix = Regex::new(r"(?i)^ssh: connect to host the server port \d+:\s*")
        .unwrap_or_else(|e| unreachable!("{e}"));
    prefix.replace(&message, "").trim().to_owned()
}

/// `createNewKey()` of the Rotate component: the name of the new key. A second rotation does
/// not stack the suffix.
pub fn rotated_key_name(old_name: &str, today: chrono::NaiveDate) -> String {
    let suffix =
        Regex::new(r"( \(rotated \d{4}-\d{2}-\d{2}\))+$").unwrap_or_else(|e| unreachable!("{e}"));
    let base = suffix.replace(old_name, "");
    // `Str::limit($baseName, 200, '')`.
    let base: String = base.chars().take(200).collect();
    format!("{} (rotated {})", base.trim_end(), today.format("%Y-%m-%d"))
}

fn result(status: &str, message: impl Into<String>) -> (String, String) {
    (status.to_owned(), message.into())
}

/// The result of `add()` failing, by exit code (`rotateServer()`).
fn add_failure(ip: &str, e: &KeyEditError) -> (String, String) {
    match e.code {
        Some(OLD_KEY_NOT_FOUND) => result(
            "old_key_not_found",
            "The old key is not in ~/.ssh/authorized_keys of the SSH user, so Coolify cannot replace it there. Add the new key on the server yourself.",
        ),
        // ssh exits with 255 when it cannot connect or log in.
        Some(255) => result(
            "unreachable",
            format!("Could not connect: {}", error_without_host(ip, &e.message)),
        ),
        _ => result(
            "failed",
            format!(
                "Could not add the new key: {}",
                error_without_host(ip, &e.message)
            ),
        ),
    }
}

/// `auditLog()` outside a request.
async fn audit_log(jobs: &Jobs, team_id: i64, event: &str, context: Value, level: &str) {
    let actor = coolify_db::audit::Actor::default();
    if let Err(e) = coolify_db::audit::record(
        &jobs.0.db,
        Some(team_id),
        event,
        &context,
        level,
        &actor,
        None,
        Jobs::now(),
    )
    .await
    {
        tracing::warn!(event, error = %e, "audit log failed");
    }
}

fn decrypt(jobs: &Jobs, key: &KeyRow) -> Result<String, String> {
    jobs.0
        .encrypter
        .as_ref()
        .ok_or("No application encryption key has been specified.")?
        .decrypt_string(&key.private_key_encrypted)
        .map_err(|_| "The private key cannot be read.".to_owned())
}

/// Why `Rotate::rotate()` did not start a rotation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// `$this->dispatch('error', ...)`.
    Message(&'static str),
    Other(String),
}

/// `Rotate::rotate()` after validation and authorization: creates the new key (or reuses the
/// new key of the previous run, so servers that already moved stay on it) and starts the job.
/// Returns the uuid of the new key.
pub async fn start(
    jobs: &Jobs,
    old_key: &KeyRow,
    rsa: bool,
    started_by_user_id: Option<i64>,
) -> Result<String, StartError> {
    let db = &jobs.0.db;
    let other = |e: coolify_db::DbError| StartError::Other(e.to_string());
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM servers WHERE team_id = $1 AND private_key_id = $2 AND deleted_at IS NULL)",
    )
    .bind(old_key.team_id)
    .bind(old_key.id)
    .fetch_one(db.pool())
    .await
    .map_err(|e| StartError::Other(e.to_string()))?;
    if !used {
        return Err(StartError::Message("No server uses this key."));
    }
    let previous = state(&old_key.uuid).unwrap_or_default();
    let started_recently = previous
        .get("started_at")
        .and_then(Value::as_str)
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| chrono::Utc::now() - chrono::Duration::hours(1) < t);
    if previous.get("status").and_then(Value::as_str) == Some("running") && started_recently {
        return Err(StartError::Message(
            "A rotation of this key is already running.",
        ));
    }
    let reused = match previous.get("new_private_key_id").and_then(Value::as_i64) {
        Some(id) => private_keys::find_by_id(db, old_key.team_id, id)
            .await
            .map_err(other)?,
        None => None,
    };
    let new_key = match reused {
        Some(key) => key,
        None => {
            // `PrivateKey::generateNewKeyPair('rsa', 4096)` or `('ed25519')`.
            let kind = if rsa {
                sshkey::KeyKind::Rsa4096
            } else {
                sshkey::KeyKind::Ed25519
            };
            let pem = sshkey::generate(kind)
                .ok_or_else(|| StartError::Other("Failed to generate new SSH key pair.".into()))?;
            let pem = sshkey::format_private_key(&pem);
            let info = sshkey::inspect(&pem)
                .ok_or_else(|| StartError::Other("The private key is invalid.".into()))?;
            let encrypter = jobs.0.encrypter.as_ref().ok_or_else(|| {
                StartError::Other("No application encryption key has been specified.".into())
            })?;
            let name = rotated_key_name(&old_key.name, chrono::Utc::now().date_naive());
            let uuid = private_keys::create(
                db,
                NewKey {
                    team_id: old_key.team_id,
                    name: &name,
                    description: old_key.description.as_deref().unwrap_or_default(),
                    private_key_encrypted: &encrypter.encrypt_string(&pem),
                    fingerprint: &info.fingerprint,
                },
                Jobs::now(),
            )
            .await
            .map_err(other)?;
            private_keys::find(db, old_key.team_id, &uuid)
                .await
                .map_err(other)?
                .ok_or_else(|| StartError::Other("The new key does not exist anymore.".into()))?
        }
    };
    let mut fresh = Map::new();
    fresh.insert("status".into(), json!("running"));
    fresh.insert(
        "started_at".into(),
        json!(
            chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S+00:00")
                .to_string()
        ),
    );
    fresh.insert("new_private_key_id".into(), json!(new_key.id));
    fresh.insert("servers".into(), json!({}));
    store_state(&old_key.uuid, &fresh);
    let (jobs_for_task, old_id, new_id) = (jobs.clone(), old_key.id, new_key.id);
    tokio::spawn(async move {
        rotate(&jobs_for_task, old_id, new_id, started_by_user_id).await;
    });
    Ok(new_key.uuid)
}

/// `RotatePrivateKeyJob::handle()`: moves every server that uses the old key to the new key. A
/// server moves only after the new key logs in. Servers that fail stay on the old key, so the
/// rotation can run again.
pub async fn rotate(
    jobs: &Jobs,
    old_key_id: i64,
    new_key_id: i64,
    started_by_user_id: Option<i64>,
) {
    let db = &jobs.0.db;
    let Ok(Some(old_uuid)) = private_keys::uuid_by_id(db, old_key_id).await else {
        return;
    };
    // `WithoutOverlapping("rotate-private-key-{id}")->expireAfter($timeout + 60)->dontRelease()`.
    let lock = format!("rotate-private-key-{old_key_id}");
    if !MARKS.add(
        lock.clone(),
        Duration::from_secs(ROTATION_TIMEOUT_SECONDS + 60),
    ) {
        return;
    }
    let run = tokio::time::timeout(
        Duration::from_secs(ROTATION_TIMEOUT_SECONDS),
        rotate_all(jobs, &old_uuid, old_key_id, new_key_id, started_by_user_id),
    )
    .await;
    if run.is_err() {
        // `failed()`.
        let mut failed = state(&old_uuid).unwrap_or_default();
        failed.insert("status".into(), json!("failed"));
        failed.insert(
            "error".into(),
            json!("The rotation stopped. Start it again."),
        );
        store_state(&old_uuid, &failed);
    }
    MARKS.forget(&lock);
}

async fn rotate_all(
    jobs: &Jobs,
    old_uuid: &str,
    old_key_id: i64,
    new_key_id: i64,
    started_by_user_id: Option<i64>,
) {
    let db = &jobs.0.db;
    let team_id: Option<i64> =
        sqlx::query_scalar("SELECT team_id::bigint FROM private_keys WHERE id = $1")
            .bind(old_key_id)
            .fetch_optional(db.pool())
            .await
            .ok()
            .flatten();
    let Some(team_id) = team_id else {
        return;
    };
    let Ok(Some(old_key)) = private_keys::find_by_id(db, team_id, old_key_id).await else {
        return;
    };
    let mut state_now = state(old_uuid).unwrap_or_default();
    let Ok(Some(new_key)) = private_keys::find_by_id(db, team_id, new_key_id).await else {
        state_now.insert("status".into(), json!("failed"));
        state_now.insert("error".into(), json!("The new key does not exist anymore."));
        store_state(old_uuid, &state_now);
        return;
    };
    state_now.insert("status".into(), json!("running"));
    state_now.insert("new_private_key_id".into(), json!(new_key.id));
    state_now.insert("servers".into(), json!({}));
    let server_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id::bigint FROM servers WHERE team_id = $1 AND private_key_id = $2 AND deleted_at IS NULL ORDER BY id",
    )
    .bind(team_id)
    .bind(old_key_id)
    .fetch_all(db.pool())
    .await
    .unwrap_or_default();
    let mut counts: Map<String, Value> = Map::new();
    for server_id in server_ids {
        let Ok(srv) = Srv::load(jobs, server_id).await else {
            continue;
        };
        let name = srv.str_column("name").unwrap_or_default().to_owned();
        let (status, message) = rotate_server(&srv, &old_key, &new_key).await;
        if let Some(Value::Object(servers)) = state_now.get_mut("servers") {
            servers.insert(
                srv.row.uuid.clone(),
                json!({"name": name, "status": status, "message": message}),
            );
        }
        store_state(old_uuid, &state_now);
        let moved = status == "moved" || status == OLD_KEY_PENDING;
        audit_log(
            jobs,
            team_id,
            "system.server.ssh_key_rotated",
            json!({
                "team_id": team_id,
                "server_uuid": srv.row.uuid,
                "server_name": name,
                "old_private_key_uuid": old_key.uuid,
                "new_private_key_uuid": new_key.uuid,
                "result": status,
            }),
            if moved { "info" } else { "warning" },
        )
        .await;
        let count = counts.get(&status).and_then(Value::as_i64).unwrap_or(0);
        counts.insert(status, json!(count + 1));
    }
    state_now.insert("status".into(), json!("finished"));
    store_state(old_uuid, &state_now);
    let all_moved = counts
        .keys()
        .all(|status| status == "moved" || status == OLD_KEY_PENDING);
    audit_log(
        jobs,
        team_id,
        "system.private_key.rotated",
        json!({
            "team_id": team_id,
            "private_key_uuid": old_key.uuid,
            "private_key_name": old_key.name,
            "new_private_key_uuid": new_key.uuid,
            "started_by_user_id": started_by_user_id,
            "servers": counts,
        }),
        if all_moved { "info" } else { "warning" },
    )
    .await;
}

/// `RotatePrivateKeyJob::rotateServer()`.
async fn rotate_server(srv: &Srv, old_key: &KeyRow, new_key: &KeyRow) -> (String, String) {
    if srv.info.transferred {
        return result(
            "skipped",
            "Another Coolify instance manages this server now.",
        );
    }
    if !authorized_keys::can_run_on(srv) {
        return result(
            "unreachable",
            "The server is disabled or has no IP address.",
        );
    }
    let jobs = &srv.jobs;
    let keys = (|| {
        let new_plain = decrypt(jobs, new_key)?;
        let old_plain = decrypt(jobs, old_key)?;
        let new_body = sshkey::public_key_body(&new_plain).ok_or("The private key is invalid.")?;
        let old_body = sshkey::public_key_body(&old_plain).ok_or("The private key is invalid.")?;
        let new_line = sshkey::authorized_keys_line(&new_plain, &new_key.uuid, &instance())
            .ok_or("The private key is invalid.")?;
        Ok::<_, String>((new_line, new_body, old_body))
    })();
    let (new_line, new_body, old_body) = match keys {
        Ok(keys) => keys,
        Err(e) => return result("failed", format!("Could not add the new key: {e}")),
    };
    if let Err(e) = authorized_keys::add(srv, &new_line, &old_body).await {
        return add_failure(&srv.info.ip, &e);
    }
    // `$probe = clone $server` with the new key: `validateConnection(justCheckingNewKey: true)`.
    let mut probe = Srv::from_row(jobs, srv.row.clone());
    probe.info.private_key_id = Some(new_key.id);
    let new_key_works = matches!(install::validate_new_key(&probe).await, Ok((true, _)));
    if !new_key_works {
        // The server stays on the old key. The next rotation adds the same new key again.
        let _ = authorized_keys::undo_add(srv, &new_line, &new_body, new_key.id, &old_body).await;
        return result(
            "failed",
            "The new key could not log in. Check the AuthorizedKeysFile setting of sshd.",
        );
    }
    let delay = delay_seconds(srv.setting_int("dynamic_timeout"));
    let pending = PendingRemoval {
        marker_id: new_marker_id(),
        server_id: srv.id(),
        server_uuid: srv.row.uuid.clone(),
        team_id: srv.info.team_id,
        old_key_id: old_key.id,
        old_key_uuid: old_key.uuid.clone(),
        old_public_key_body: old_body,
        due_at: chrono::Utc::now().timestamp().saturating_add(delay),
    };
    // Persist before moving the server: a crash after this point still removes the old key
    // later, while a crash before the move leaves an entry that only sees the server still on
    // the old key (and keeps it). Without a durable marker, do not move the server: keep the
    // old key working and leave any existing valid marker untouched.
    let (spool, pending) = match record_pending_removal(jobs, &pending).await {
        Ok(recorded) => recorded,
        Err(e) => {
            let _ = authorized_keys::undo_add(
                srv,
                &new_line,
                &new_body,
                new_key.id,
                &pending.old_public_key_body,
            )
            .await;
            return result(
                "failed",
                format!("Could not record the removal of the old key: {e}"),
            );
        }
    };
    if let Err(e) = servers::update_columns(
        srv.db(),
        srv.id(),
        &[("private_key_id", ColumnValue::Int(new_key.id))],
        Jobs::now(),
    )
    .await
    {
        clear_pending_removal_if_current(&spool, &pending).await;
        return result("failed", format!("Could not add the new key: {e}"));
    }
    let wait = remaining_wait_seconds(pending.due_at, chrono::Utc::now().timestamp());
    spawn_remove_rotated_key(jobs, pending, spool, Duration::from_secs(wait));
    result(
        OLD_KEY_PENDING,
        format!(
            "Moved to the new key. The old key is removed from the server in {}, when jobs that started before the rotation have finished.",
            interval_for_humans(delay)
        ),
    )
}

/// `RemoveRotatedAuthorizedKeyJob::dispatch(...)->delay($delay)`: three tries with upstream's
/// backoff. The spool file is removed when the removal ends successfully or definitively keeps
/// the old key. A transient/deferred failure keeps the marker for a later resume.
fn spawn_remove_rotated_key(jobs: &Jobs, pending: PendingRemoval, spool: PathBuf, delay: Duration) {
    let jobs = jobs.clone();
    tokio::spawn(async move {
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        // A newer rotation of the same server/old key may have replaced this marker while the
        // timer slept: the old timer must neither remove the key early nor clear the new marker.
        if !pending_removal_is_current(&spool, &pending) {
            return;
        }
        remove_pending_removal(&jobs, &pending, &spool).await;
    });
}

enum RemoveOutcome {
    /// The old key was removed and reported.
    Removed,
    /// The old key stays for a definitive reason; the marker can be cleared.
    Kept,
    /// Could not verify or run safely now; keep the marker for a later retry/resume.
    Deferred(KeyEditError),
}

fn deferred(message: impl Into<String>) -> RemoveOutcome {
    RemoveOutcome::Deferred(KeyEditError {
        message: message.into(),
        code: None,
    })
}

async fn remove_pending_removal(jobs: &Jobs, pending: &PendingRemoval, spool: &Path) {
    let mut last_error = None;
    for attempt in 0..=REMOVE_BACKOFF_SECONDS.len() {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(REMOVE_BACKOFF_SECONDS[attempt - 1])).await;
        }
        if !pending_removal_is_current(spool, pending) {
            return;
        }
        if !removal_allowed(jobs) {
            return;
        }
        match attempt_remove_rotated_key(jobs, pending).await {
            RemoveOutcome::Removed | RemoveOutcome::Kept => {
                clear_pending_removal_if_current(spool, pending).await;
                return;
            }
            RemoveOutcome::Deferred(e) => last_error = Some(e),
        }
    }
    // `failed()`. A transient load or verification error must not consume the pending removal:
    // the marker stays so a later start can try again.
    if let Some(e) = &last_error
        && let Ok(Some(row)) = servers::find_by_id(&jobs.0.db, pending.server_id).await
        && same_identity(pending, row.id, &row.uuid, row.team_id)
    {
        let srv = Srv::from_row(jobs, row);
        report(
            &srv,
            &pending.old_key_uuid,
            "moved_old_not_removed",
            &format!(
                "The old key was not removed: {}",
                error_without_host(&srv.info.ip, &e.message)
            ),
        )
        .await;
    }
}

/// `RemoveRotatedAuthorizedKeyJob::handle()`: removes the old key from a server some time after
/// a rotation moved the server to the new key. Safe to run again.
pub async fn remove_rotated_key(jobs: &Jobs, pending: &PendingRemoval) -> Result<(), KeyEditError> {
    match attempt_remove_rotated_key(jobs, pending).await {
        RemoveOutcome::Removed | RemoveOutcome::Kept => Ok(()),
        RemoveOutcome::Deferred(e) => Err(e),
    }
}

async fn attempt_remove_rotated_key(jobs: &Jobs, pending: &PendingRemoval) -> RemoveOutcome {
    if jobs.0.db.ensure_writable().is_err() {
        return deferred("read-only mode");
    }
    // A load failure is uncertain: never remove a key and keep the marker for a later resume.
    let row = match servers::find_by_id(&jobs.0.db, pending.server_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            tracing::warn!(
                server_id = pending.server_id,
                "private key rotation: server no longer exists; keeping the old key"
            );
            return RemoveOutcome::Kept;
        }
        Err(e) => return deferred(format!("Could not load the server: {e}")),
    };
    // The marker stores the server uuid and team, not only its numeric id: an id reused by
    // another server must never have this key removed from it.
    if !same_identity(pending, row.id, &row.uuid, row.team_id) {
        tracing::warn!(
            server_id = pending.server_id,
            expected_uuid = %pending.server_uuid,
            found_uuid = %row.uuid,
            "private key rotation: server identity changed; keeping the old key"
        );
        return RemoveOutcome::Kept;
    }
    let srv = Srv::from_row(jobs, row);
    // An empty or invalid body would make `removeCommands()` match lines it must not remove.
    if sshkey::public_key_fingerprint(&pending.old_public_key_body).is_none() {
        report(
            &srv,
            &pending.old_key_uuid,
            "moved_old_not_removed",
            "The old key stays on the server, because its public key could not be read.",
        )
        .await;
        return RemoveOutcome::Kept;
    }
    match server_uses_old_key(&srv, pending.old_key_id, &pending.old_public_key_body).await {
        UsesOldKey::Uses => {
            report(
                &srv,
                &pending.old_key_uuid,
                "moved_old_not_removed",
                "The old key stays on the server, because the server uses it again.",
            )
            .await;
            return RemoveOutcome::Kept;
        }
        UsesOldKey::Unknown => {
            return deferred("the current private key of the server could not be verified");
        }
        UsesOldKey::DoesNotUse => {}
    }
    if !authorized_keys::can_run_on(&srv) {
        report(
            &srv,
            &pending.old_key_uuid,
            "moved_old_not_removed",
            "The old key stays on the server, because Coolify does not run commands on it.",
        )
        .await;
        return RemoveOutcome::Kept;
    }
    match authorized_keys::remove_public_key(
        &srv,
        &pending.old_public_key_body,
        Some(pending.old_key_id),
    )
    .await
    {
        Ok(false) => {
            report(
                &srv,
                &pending.old_key_uuid,
                "moved_old_not_removed",
                "The old key stays on the server, because another server for this host uses it.",
            )
            .await;
            RemoveOutcome::Kept
        }
        Ok(true) => {
            report(
                &srv,
                &pending.old_key_uuid,
                "moved",
                "Moved to the new key. The old key was removed.",
            )
            .await;
            RemoveOutcome::Removed
        }
        Err(e) => RemoveOutcome::Deferred(e),
    }
}

enum UsesOldKey {
    Uses,
    DoesNotUse,
    /// The current key or its fingerprint cannot be determined; do not remove anything.
    Unknown,
}

/// `serverUsesOldKey()`, conservative: an error or a missing current key is `Unknown`, never
/// "does not use the old key".
async fn server_uses_old_key(srv: &Srv, old_key_id: i64, old_public_key_body: &str) -> UsesOldKey {
    if srv.info.private_key_id == Some(old_key_id) {
        return UsesOldKey::Uses;
    }
    let Some(old_fingerprint) = sshkey::public_key_fingerprint(old_public_key_body) else {
        return UsesOldKey::Unknown;
    };
    let Some(current_id) = srv.info.private_key_id else {
        return UsesOldKey::Unknown;
    };
    let current = match private_keys::find_by_id(srv.db(), srv.info.team_id, current_id).await {
        Ok(Some(current)) => current,
        Ok(None) | Err(_) => return UsesOldKey::Unknown,
    };
    let stored = current
        .record
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|f| !f.is_empty())
        .map(str::to_owned);
    let fingerprint = match stored {
        Some(fingerprint) => fingerprint,
        None => match decrypt(&srv.jobs, &current) {
            Ok(plain) => match sshkey::inspect(&plain) {
                Some(info) => info.fingerprint,
                None => return UsesOldKey::Unknown,
            },
            Err(_) => return UsesOldKey::Unknown,
        },
    };
    if fingerprint == old_fingerprint {
        UsesOldKey::Uses
    } else {
        UsesOldKey::DoesNotUse
    }
}

/// `report()`: updates the row of the server in the result of the rotation, while the rotation
/// still waits for this job.
async fn report(srv: &Srv, old_key_uuid: &str, status: &str, message: &str) {
    audit_log(
        &srv.jobs,
        srv.info.team_id,
        "system.server.ssh_key_old_removed",
        json!({
            "team_id": srv.info.team_id,
            "server_uuid": srv.row.uuid,
            "server_name": srv.str_column("name"),
            "old_private_key_uuid": old_key_uuid,
            "result": status,
        }),
        if status == "moved" { "info" } else { "warning" },
    )
    .await;
    let Some(mut stored) = state(old_key_uuid) else {
        return;
    };
    let pending = stored
        .get("servers")
        .and_then(|s| s.get(&srv.row.uuid))
        .and_then(|s| s.get("status"))
        .and_then(Value::as_str)
        == Some(OLD_KEY_PENDING);
    if !pending {
        return;
    }
    if let Some(Value::Object(row)) = stored
        .get_mut("servers")
        .and_then(|s| s.get_mut(&srv.row.uuid))
    {
        row.insert("status".into(), json!(status));
        row.insert("message".into(), json!(message));
    }
    store_state(old_key_uuid, &stored);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_old_key_waits_for_running_jobs() {
        assert_eq!(delay_seconds(None), 3600);
        assert_eq!(delay_seconds(Some(3600)), 3900);
        assert_eq!(delay_seconds(Some(60)), 3600);
        assert_eq!(interval_for_humans(3600), "1 hour");
        assert_eq!(interval_for_humans(3900), "1 hour 5 minutes");
        assert_eq!(interval_for_humans(7200), "2 hours");
        // Two parts at most.
        assert_eq!(interval_for_humans(3661), "1 hour 1 minute");
        assert_eq!(interval_for_humans(90_061), "1 day 1 hour");
    }

    #[test]
    fn ssh_errors_do_not_show_the_address() {
        assert_eq!(
            error_without_host(
                "203.0.113.7",
                "ssh: connect to host 203.0.113.7 port 22: Connection refused"
            ),
            "Connection refused"
        );
        assert_eq!(
            error_without_host(
                "203.0.113.7",
                "root@203.0.113.7: Permission denied (publickey)."
            ),
            "root@the server: Permission denied (publickey)."
        );
    }

    #[test]
    fn add_failures_map_to_the_result_of_the_server() {
        let e = |code| KeyEditError {
            message: "ssh: connect to host 203.0.113.7 port 22: Connection timed out".into(),
            code,
        };
        assert_eq!(
            add_failure("203.0.113.7", &e(Some(3))).0,
            "old_key_not_found"
        );
        assert_eq!(
            add_failure("203.0.113.7", &e(Some(255))),
            (
                "unreachable".to_owned(),
                "Could not connect: Connection timed out".to_owned()
            )
        );
        assert_eq!(
            add_failure("203.0.113.7", &e(Some(1))),
            (
                "failed".to_owned(),
                "Could not add the new key: Connection timed out".to_owned()
            )
        );
    }

    #[test]
    fn the_new_key_is_named_after_the_old_key() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 11, 12).unwrap_or_default();
        assert_eq!(rotated_key_name("prod", day), "prod (rotated 2026-11-12)");
        // A second rotation does not stack the suffix.
        assert_eq!(
            rotated_key_name("prod (rotated 2026-10-01) (rotated 2026-10-02)", day),
            "prod (rotated 2026-11-12)"
        );
        let long = "x".repeat(300);
        assert_eq!(
            rotated_key_name(&long, day),
            format!("{} (rotated 2026-11-12)", "x".repeat(200))
        );
    }

    #[test]
    fn the_result_is_kept_per_key() {
        assert_eq!(cache_key("abc"), "private-key-rotation:abc");
        let mut s = Map::new();
        s.insert("status".into(), json!("running"));
        store_state("test-rotation-state", &s);
        assert_eq!(
            state("test-rotation-state").and_then(|s| s.get("status").cloned()),
            Some(json!("running"))
        );
        assert_eq!(state("no-such-key"), None);
    }

    #[tokio::test]
    async fn a_pending_removal_is_stored_privately_and_survives_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir_for(tmp.path());
        let private = sshkey::generate(sshkey::KeyKind::Ed25519).unwrap();
        let body = sshkey::public_key_body(&private).unwrap();
        let pending = PendingRemoval {
            marker_id: "marker-one".into(),
            server_id: 900,
            server_uuid: "server-uuid-900".into(),
            team_id: 7,
            old_key_id: 12,
            old_key_uuid: "old-key".into(),
            old_public_key_body: body,
            due_at: 1_900_000_000,
        };

        let stored_pending = record_pending_removal_in(&dir, &pending).await.unwrap();
        assert_eq!(stored_pending, pending);
        let path = dir.join(spool_file_name(900, 12));
        assert!(path.exists());
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(!stored.contains("PRIVATE KEY"), "{stored}");
        assert!(!stored.contains(private.as_str()), "{stored}");
        // The durable marker is tied to the server identity, not only its numeric id.
        assert!(stored.contains("server-uuid-900"), "{stored}");
        assert!(stored.contains("\"team_id\":7"), "{stored}");
        // A new process only has the spool file: it recovers the same removal and due time.
        assert_eq!(
            pending_removals_in(&dir),
            vec![(path.clone(), pending.clone())]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // A second run overwrites the entry for the same server and old key.
        let mut again = pending.clone();
        again.marker_id = "marker-two".into();
        again.due_at = 1_900_000_500;
        let stored_again = record_pending_removal_in(&dir, &again).await.unwrap();
        assert_eq!(stored_again, again);
        assert_eq!(pending_removals_in(&dir), vec![(path.clone(), again)]);
        clear_pending_removal_if_current(&path, &stored_again).await;
        assert!(pending_removals_in(&dir).is_empty());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn invalid_pending_removals_are_ignored_and_the_wait_is_never_shortened() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir_for(tmp.path());
        ensure_private_dir(&dir).unwrap();
        let empty_body = PendingRemoval {
            marker_id: "marker".into(),
            server_id: 1,
            server_uuid: "server-1".into(),
            team_id: 1,
            old_key_id: 2,
            old_key_uuid: "old".into(),
            old_public_key_body: String::new(),
            due_at: 0,
        };
        assert!(!empty_body.is_valid());
        assert!(
            record_pending_removal_in(&dir, &empty_body).await.is_err(),
            "an empty key body must never be written"
        );
        std::fs::write(
            dir.join("1-2.json"),
            serde_json::to_vec(&empty_body).unwrap(),
        )
        .unwrap();
        std::fs::write(dir.join("broken.json"), b"not json").unwrap();
        assert!(pending_removals_in(&dir).is_empty());

        assert_eq!(remaining_wait_seconds(1000, 900), 100);
        assert_eq!(remaining_wait_seconds(800, 900), 0);
        assert_eq!(remaining_wait_seconds(900, 900), 0);
    }

    fn pending_with(body: &str, marker_id: &str, due_at: i64) -> PendingRemoval {
        PendingRemoval {
            marker_id: marker_id.into(),
            server_id: 900,
            server_uuid: "server-uuid-900".into(),
            team_id: 7,
            old_key_id: 12,
            old_key_uuid: "old-key".into(),
            old_public_key_body: body.to_owned(),
            due_at,
        }
    }

    #[test]
    fn a_marker_without_the_server_identity_is_invalid() {
        let private = sshkey::generate(sshkey::KeyKind::Ed25519).unwrap();
        let body = sshkey::public_key_body(&private).unwrap();
        let valid = pending_with(&body, "marker", 100);
        assert!(valid.is_valid());
        assert!(same_identity(&valid, 900, "server-uuid-900", 7));
        assert!(!same_identity(&valid, 900, "other-server-uuid", 7));
        assert!(!same_identity(&valid, 900, "server-uuid-900", 8));

        let mut without_uuid = valid.clone();
        without_uuid.server_uuid.clear();
        assert!(!without_uuid.is_valid());
        let mut without_marker = valid.clone();
        without_marker.marker_id.clear();
        assert!(!without_marker.is_valid());
        let mut negative_team = valid.clone();
        negative_team.team_id = -1;
        assert!(!negative_team.is_valid());
    }

    #[tokio::test]
    async fn an_old_timer_cannot_clear_or_shorten_a_newer_rotation_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir_for(tmp.path());
        let private = sshkey::generate(sshkey::KeyKind::Ed25519).unwrap();
        let body = sshkey::public_key_body(&private).unwrap();
        let path = dir.join(spool_file_name(900, 12));

        // A->B recorded an old-key-A removal at t=1000.
        let old = pending_with(&body, "rotation-a-to-b", 1000);
        record_pending_removal_in(&dir, &old).await.unwrap();
        // A->B->A->C records a newer removal for the same old key A (same file) at t=3000.
        let new = pending_with(&body, "rotation-a-to-c", 3000);
        let stored_new = record_pending_removal_in(&dir, &new).await.unwrap();
        assert_eq!(stored_new, new);
        assert!(pending_removal_is_current(&path, &new));
        assert!(!pending_removal_is_current(&path, &old));

        // The old timer wakes up: it must neither act nor delete the newer marker.
        clear_pending_removal_if_current(&path, &old).await;
        assert!(path.exists());
        assert_eq!(pending_removals_in(&dir), vec![(path.clone(), new.clone())]);

        // The newer marker can clear itself.
        clear_pending_removal_if_current(&path, &new).await;
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_replacement_during_cleanup_survives_a_restart() {
        use std::task::{Context, Waker};

        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir_for(tmp.path());
        let private = sshkey::generate(sshkey::KeyKind::Ed25519).unwrap();
        let body = sshkey::public_key_body(&private).unwrap();
        let path = dir.join(spool_file_name(900, 12));
        let old = pending_with(&body, "rotation-a-to-b", 1000);
        let new = pending_with(&body, "rotation-a-to-c", 3000);
        record_pending_removal_in(&dir, &old).await.unwrap();

        let mut writer = std::pin::pin!(record_pending_removal_in(&dir, &new));
        let mut first_poll = None;
        clear_pending_removal_with(&path, &old, |p| {
            // Run the writer exactly between the old timer's comparison and unlink.
            let mut cx = Context::from_waker(Waker::noop());
            first_poll = Some(writer.as_mut().poll(&mut cx));
            fs::remove_file(p)
        })
        .await;
        assert!(first_poll.unwrap().is_pending(), "writer bypassed cleanup");
        assert_eq!(writer.await.unwrap(), new);
        assert_eq!(pending_removals_in(&dir), vec![(path, new.clone())]);
    }

    #[tokio::test]
    async fn a_waiting_cleanup_rechecks_ownership_after_the_writer_releases_the_lock() {
        use std::task::{Context, Waker};

        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir_for(tmp.path());
        let private = sshkey::generate(sshkey::KeyKind::Ed25519).unwrap();
        let body = sshkey::public_key_body(&private).unwrap();
        let path = dir.join(spool_file_name(900, 12));
        let old = pending_with(&body, "first", 1000);
        let new = pending_with(&body, "next", 3000);
        record_pending_removal_in(&dir, &old).await.unwrap();

        // A separate writer holds the lock while the old marker is still visible.
        let guard = lock_pending_removal(&path).await.unwrap();
        let mut cleanup = std::pin::pin!(clear_pending_removal_if_current(&path, &old));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(cleanup.as_mut().poll(&mut cx).is_pending());
        let tmp_path = dir.join("replacement.tmp");
        write_private_file(&tmp_path, &serde_json::to_vec(&new).unwrap()).unwrap();
        fs::rename(tmp_path, &path).unwrap();
        drop(guard);

        cleanup.await;
        assert_eq!(read_pending_removal(&path), Some(new));
    }

    #[tokio::test]
    async fn an_unavailable_marker_lock_prevents_both_mutations() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir_for(tmp.path());
        let private = sshkey::generate(sshkey::KeyKind::Ed25519).unwrap();
        let body = sshkey::public_key_body(&private).unwrap();
        let path = dir.join(spool_file_name(900, 12));
        let old = pending_with(&body, "first", 1000);
        let new = pending_with(&body, "next", 3000);
        ensure_private_dir(&dir).unwrap();
        write_private_file(&path, &serde_json::to_vec(&old).unwrap()).unwrap();
        fs::create_dir(path.with_extension("lock")).unwrap();

        clear_pending_removal_if_current(&path, &old).await;
        assert!(pending_removal_is_current(&path, &old));
        assert!(record_pending_removal_in(&dir, &new).await.is_err());
        assert_eq!(pending_removals_in(&dir), vec![(path, old)]);
    }

    #[tokio::test]
    async fn a_later_rotation_does_not_shorten_the_grace_period_or_overwrite_another_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = spool_dir_for(tmp.path());
        let private = sshkey::generate(sshkey::KeyKind::Ed25519).unwrap();
        let body = sshkey::public_key_body(&private).unwrap();
        let path = dir.join(spool_file_name(900, 12));

        let first = pending_with(&body, "rotation-one", 5000);
        record_pending_removal_in(&dir, &first).await.unwrap();
        // Same server/key but the new computed due time is earlier: keep 5000.
        let earlier = pending_with(&body, "rotation-two", 3000);
        let stored = record_pending_removal_in(&dir, &earlier).await.unwrap();
        assert_eq!(stored.due_at, 5000);
        assert_eq!(stored.marker_id, "rotation-two");
        assert_eq!(pending_removals_in(&dir), vec![(path.clone(), stored)]);

        // A different server identity reusing the same numeric id must not overwrite it.
        let mut other = pending_with(&body, "other-identity", 9000);
        other.server_uuid = "another-server-uuid".into();
        assert!(record_pending_removal_in(&dir, &other).await.is_err());
        let kept = read_pending_removal(&path).unwrap();
        assert_eq!(kept.server_uuid, "server-uuid-900");
        assert_eq!(kept.marker_id, "rotation-two");

        // A failed/invalid write leaves the valid marker intact.
        let mut invalid = pending_with(&body, "invalid", 10000);
        invalid.old_public_key_body.clear();
        assert!(record_pending_removal_in(&dir, &invalid).await.is_err());
        assert_eq!(
            read_pending_removal(&path).map(|p| p.marker_id),
            Some("rotation-two".to_owned())
        );
    }
}
