//! `DatabaseImportCleanup` and `CleanupDatabaseImport`: the cleanup data of a database import,
//! the stop-restore script and the remote cleanup commands. The data has only ids, container
//! names and paths, never credentials.

use coolify_remote::shell::quote;
use serde_json::Value;

/// Exit codes of the local SSH command that do not come from the restore.
pub(crate) const TRANSPORT_TIMEOUT: i32 = 124;
pub(crate) const TRANSPORT_CONNECTION_LOST: i32 = 255;

/// `ResourceStartActivity::IMPORT_STOPPED_MESSAGE`.
pub(crate) const IMPORT_STOPPED_MESSAGE: &str =
    "The import was stopped. The database may be partly restored.";

/// `DatabaseImportCleanup::STOP_REQUESTED_PROPERTY`.
pub(crate) const STOP_REQUESTED_PROPERTY: &str = "stop_requested_at";

pub(crate) const STOP_ROUNDS: u32 = 30;
pub(crate) const STOP_TERM_ROUNDS: u32 = 10;

/// `CleanupDatabaseImport::STOP_RESTORE_SCRIPT`.
const STOP_RESTORE_SCRIPT: &str = r#"op=__OPERATION_PATH__
info() {
  pp=; st=
  while read -r k v rest; do
    case "$k" in PPid:) pp=$v ;; State:) st=$v ;; esac
  done 2>/dev/null < "/proc/$1/status"
}
skip=" $$ "
p=$$
while [ "$p" -gt 1 ] 2>/dev/null; do
  info "$p"
  [ -n "$pp" ] || break
  skip="$skip$pp "
  p=$pp
done
scan() {
  all=; zombies=; pids=
  for d in /proc/[0-9]*; do
    p=${d#/proc/}
    case "$skip" in *" $p "*) continue ;; esac
    info "$p"
    [ -n "$pp" ] || continue
    all="$all $p:$pp"
    if [ "$st" = Z ]; then zombies="$zombies $p"; continue; fi
    if tr '\000' ' ' < "$d/cmdline" 2>/dev/null | grep -qF -- "$op"; then pids="$pids $p"; fi
  done
  found=1
  while [ -n "$found" ]; do
    found=
    for e in $all; do
      p=${e%%:*}
      case "$pids " in *" $p "*) continue ;; esac
      case "$pids " in *" ${e#*:} "*) pids="$pids $p"; found=1 ;; esac
    done
  done
}
roots=
for round in __ROUNDS__; do
  scan
  [ -n "$pids" ] || exit 0
  sig=TERM
  [ "$round" -le __TERM_ROUNDS__ ] || sig=KILL
  previous=$roots; roots=; targets=
  for e in $all; do
    p=${e%%:*}; pp=${e#*:}
    case "$pids " in *" $p "*) ;; *) continue ;; esac
    case "$zombies " in *" $p "*) continue ;; esac
    case "$all " in *":$p "*) continue ;; esac
    [ "$pp" != 1 ] || continue
    case "$pids " in
      *" $pp "*) targets="$targets $p" ;;
      *) roots="$roots $p"; case "$previous " in *" $p "*) targets="$targets $p" ;; esac ;;
    esac
  done
  if [ -n "$targets" ]; then
    echo "Stopping the database import processes ($sig):$targets"
    kill -$sig $targets 2>/dev/null
  fi
  sleep 1
done
echo "Some database import processes still run:$pids" >&2
exit 0
"#;

/// `DatabaseImportCleanup::TRANSPORT_FAILURE_REASONS[$exitCode]`.
pub(crate) fn transport_failure_reason(code: Option<i32>) -> Option<&'static str> {
    match code {
        Some(TRANSPORT_TIMEOUT) => Some("The import timed out."),
        Some(TRANSPORT_CONNECTION_LOST) => Some("The connection to the server was lost."),
        _ => None,
    }
}

/// `Str::isUuid`: eight, four, four, four and twelve hexadecimal digits.
pub(crate) fn is_uuid(value: &str) -> bool {
    let b = value.as_bytes();
    if b.len() != 36 {
        return false;
    }
    b.iter().enumerate().all(|(i, c)| {
        if [8, 13, 18, 23].contains(&i) {
            *c == b'-'
        } else {
            c.is_ascii_hexdigit()
        }
    })
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// PHP `urldecode` on bytes: `+` is a space and `%HH` is a byte.
fn urldecode(path: &str) -> Vec<u8> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => match (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2]))
            {
                (Some(h), Some(l)) => {
                    out.push(h * 16 + l);
                    i += 3;
                }
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                }
            },
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

/// `isSafeTmpPath`: only a path under `/tmp/` with no traversal or null byte. The cleanup command
/// removes files, so a stored path is never trusted as-is.
pub(crate) fn is_safe_tmp_path(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let decoded = urldecode(path);
    if decoded.len() < 6
        || !decoded.starts_with(b"/tmp/")
        || decoded.windows(2).any(|w| w == &b".."[..])
        || decoded.contains(&0)
    {
        return false;
    }
    let mut normalized = decoded.as_slice();
    while normalized.ends_with(b"/") {
        normalized = &normalized[..normalized.len() - 1];
    }
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in normalized.split(|b| *b == b'/') {
        if part.is_empty() || part == &b"."[..] {
            continue;
        }
        if part == &b".."[..] {
            return false;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return false;
    }
    let mut resolved = vec![b'/'];
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            resolved.push(b'/');
        }
        resolved.extend_from_slice(part);
    }
    if !resolved.starts_with(b"/tmp/") || resolved.as_slice() == &b"/tmp"[..] {
        return false;
    }
    // When the parent directory exists locally, the same symlink check as upstream's realpath.
    let resolved_text = String::from_utf8_lossy(&resolved);
    let path: &str = resolved_text.as_ref();
    if let Some(dir) = std::path::Path::new(path).parent()
        && dir.is_dir()
    {
        let canonical_tmp = std::fs::canonicalize("/tmp").unwrap_or_else(|_| "/tmp".into());
        match std::fs::canonicalize(dir) {
            Ok(real) if real == canonical_tmp || real.starts_with(&canonical_tmp) => {}
            _ => return false,
        }
    }
    true
}

/// `CleanupDatabaseImport::stopRestoreCommand`: stops a restore still running in the database
/// container after its SSH session ended. `None` for an invalid container or operation id.
pub(crate) fn stop_restore_command(container: &str, operation_uuid: &str) -> Option<String> {
    if container.is_empty() || !is_uuid(operation_uuid) {
        return None;
    }
    let operation_path = quote(&format!("/tmp/restore_{operation_uuid}"));
    let rounds = (1..=STOP_ROUNDS)
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let script = STOP_RESTORE_SCRIPT
        .replace("__OPERATION_PATH__", &operation_path)
        .replace("__ROUNDS__", &rounds)
        .replace("__TERM_ROUNDS__", &STOP_TERM_ROUNDS.to_string());
    Some(format!(
        "docker exec {} sh -c {} 2>/dev/null || true",
        quote(container),
        quote(&script)
    ))
}

/// `filled($data[$key])` for the string fields of the cleanup data.
fn cleanup_text<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// `CleanupDatabaseImport::commands`: the stop of the restore (only for a transport failure or a
/// failed task), the helper container and the temporary files.
pub(crate) fn cleanup_commands(data: &Value, stop_restore: bool) -> Vec<String> {
    let mut commands = Vec::new();
    if stop_restore
        && let (Some(container), Some(operation)) = (
            cleanup_text(data, "container"),
            cleanup_text(data, "operationUuid"),
        )
        && let Some(command) = stop_restore_command(container, operation)
    {
        commands.push(command);
    }
    if let Some(name) = cleanup_text(data, "containerName") {
        commands.push(format!("docker rm -f {} 2>/dev/null || true", quote(name)));
    }
    // The restore script is staged on the host before being copied to the container.
    // A transport failure can interrupt either the copy or the initial host cleanup.
    for key in ["serverTmpPath", "credentialTmpPath", "scriptPath"] {
        if let Some(path) = cleanup_text(data, key).filter(|path| is_safe_tmp_path(path)) {
            commands.push(format!("rm -f {} 2>/dev/null || true", quote(path)));
        }
    }
    if let Some(container) = cleanup_text(data, "container") {
        for key in ["containerTmpPath", "scriptPath"] {
            if let Some(path) = cleanup_text(data, key).filter(|path| is_safe_tmp_path(path)) {
                commands.push(format!(
                    "docker exec {} rm -f {} 2>/dev/null || true",
                    quote(container),
                    quote(path)
                ));
            }
        }
    }
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OPERATION: &str = "11111111-1111-4111-8111-111111111111";

    #[test]
    fn transport_reasons_match_upstream() {
        assert_eq!(
            transport_failure_reason(Some(124)),
            Some("The import timed out.")
        );
        assert_eq!(
            transport_failure_reason(Some(255)),
            Some("The connection to the server was lost.")
        );
        assert_eq!(transport_failure_reason(Some(1)), None);
        assert_eq!(transport_failure_reason(Some(0)), None);
        assert_eq!(transport_failure_reason(None), None);
    }

    #[test]
    fn uuid_check_matches_laravel() {
        assert!(is_uuid(OPERATION));
        assert!(is_uuid("AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA"));
        assert!(!is_uuid(""));
        assert!(!is_uuid("11111111111141118111111111111111"));
        assert!(!is_uuid("11111111-1111-4111-8111-11111111111g"));
        assert!(!is_uuid("11111111-1111-4111-8111-1111111111111"));
    }

    #[test]
    fn safe_tmp_path_matches_upstream() {
        for bad in [
            "",
            "/tmp",
            "/tmp/",
            "relative",
            "/etc/passwd",
            "/tmp/../etc/passwd",
            "/tmp/%2e%2e/etc/passwd",
            "/tmp/a\0b",
            "/tmp/a%00b",
            "/tmp/a/../b",
            "/root/tmp/a",
        ] {
            assert!(!is_safe_tmp_path(bad), "{bad}");
        }
        for good in [
            "/tmp/x",
            "/tmp/restore_11111111-1111-4111-8111-111111111111",
            "/tmp//restore",
            "/tmp/restore/",
            "/tmp/./restore",
        ] {
            assert!(is_safe_tmp_path(good), "{good}");
        }
    }

    #[test]
    fn stop_restore_script_has_the_process_selection_guards() {
        let command = stop_restore_command("orders", OPERATION).unwrap();
        assert!(command.starts_with("docker exec 'orders' sh -c '"));
        assert!(command.ends_with(" 2>/dev/null || true"));
        assert!(command.contains("op="));
        assert!(command.contains(&format!("/tmp/restore_{OPERATION}")));
        assert!(command.contains("for round in 1 2 3 "));
        assert!(command.contains(" 30; do"));
        assert!(command.contains("[ \"$round\" -le 10 ] || sig=KILL"));
        assert!(command.contains("[ \"$pp\" != 1 ] || continue"));
        assert!(command.contains("grep -qF -- \"$op\""));
        // The operation id is validated before it reaches the shell.
        assert_eq!(stop_restore_command("orders", "not-a-uuid"), None);
        assert_eq!(stop_restore_command("", OPERATION), None);
    }

    #[test]
    fn cleanup_commands_are_ordered_and_skip_unsafe_paths() {
        let data = json!({
            "container": "orders-1",
            "containerTmpPath": "/tmp/restore_op",
            "scriptPath": "/tmp/restore_op.sh",
            "serverId": 1,
            "operationUuid": OPERATION,
            "containerName": "backup-decompress-op",
            "serverTmpPath": "/tmp/database-import-op",
            "credentialTmpPath": "/tmp/credentials-op",
        });
        let commands = cleanup_commands(&data, true);
        assert_eq!(
            commands[4],
            "rm -f '/tmp/restore_op.sh' 2>/dev/null || true"
        );
        assert_eq!(commands.len(), 7);
        assert!(commands[0].contains("Stopping the database import processes"));
        assert_eq!(
            commands[1],
            "docker rm -f 'backup-decompress-op' 2>/dev/null || true"
        );
        assert_eq!(
            commands[2],
            "rm -f '/tmp/database-import-op' 2>/dev/null || true"
        );
        assert_eq!(
            commands[3],
            "rm -f '/tmp/credentials-op' 2>/dev/null || true"
        );
        assert_eq!(
            commands[5],
            "docker exec 'orders-1' rm -f '/tmp/restore_op' 2>/dev/null || true"
        );
        assert_eq!(
            commands[6],
            "docker exec 'orders-1' rm -f '/tmp/restore_op.sh' 2>/dev/null || true"
        );

        // A normal finish never stops the restore.
        let normal = cleanup_commands(&data, false);
        assert_eq!(normal.len(), 6);
        assert!(!normal.iter().any(|c| c.contains("Stopping the database")));

        // Unsafe paths and an invalid operation id are not turned into commands.
        let unsafe_data = json!({
            "container": "orders-1",
            "containerTmpPath": "/etc/passwd",
            "scriptPath": "/tmp/../etc/shadow",
            "serverId": 1,
            "operationUuid": "bad",
            "serverTmpPath": "/var/log/x",
            "credentialTmpPath": "/tmp/ok",
        });
        let commands = cleanup_commands(&unsafe_data, true);
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0], "rm -f '/tmp/ok' 2>/dev/null || true");
    }
}
