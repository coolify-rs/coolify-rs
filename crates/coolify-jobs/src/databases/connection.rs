//! Connection URLs of a database (`internal_db_url` / `external_db_url`) and the
//! credentials they use.

use std::collections::HashMap;
use std::sync::LazyLock;

use coolify_compat::Encrypter;
use coolify_db::Db;
use coolify_db::databases::{DatabaseRow, Kind};
use regex::Regex;

use super::env::{self, Var};

/// The decrypted credentials of a database.
pub struct Credentials {
    pub secrets: HashMap<&'static str, String>,
    pub variables: Vec<Var>,
    /// `isCredentialLocked()`: the password variable is shown once or reads a shown-once shared variable.
    pub locked: bool,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("locked", &self.locked)
            .finish_non_exhaustive()
    }
}

impl Credentials {
    pub fn secret(&self, column: &str) -> String {
        self.secrets.get(column).cloned().unwrap_or_default()
    }

    fn variable(&self, key: &str) -> Option<&Var> {
        self.variables.iter().find(|v| v.key == key)
    }

    /// `connectionPassword()` of Redis, KeyDB and Dragonfly: the resolved password variable
    /// (unless the database keeps its legacy server password), else the stored password.
    pub fn connection_password(&self, d: &DatabaseRow) -> String {
        let legacy = d.bool("legacy_password_quoting");
        if !legacy
            && let Some(v) = self.variable("REDIS_PASSWORD")
            && let Some(p) = v.resolved.as_deref().filter(|p| !p.is_empty())
        {
            return p.to_owned();
        }
        match d.kind {
            Kind::Redis => self
                .variable("REDIS_PASSWORD")
                .and_then(|v| v.value.clone())
                .unwrap_or_default(),
            Kind::Keydb => self.secret("keydb_password"),
            Kind::Dragonfly => self.secret("dragonfly_password"),
            _ => String::new(),
        }
    }

    /// The `redis_username` accessor.
    pub fn redis_username(&self) -> String {
        self.variable("REDIS_USERNAME")
            .and_then(|v| v.value.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "default".into())
    }
}

static SHARED_REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\{\{\s*(\w+)\.([^}\s]+)\s*\}\}").unwrap_or_else(|_| unreachable!())
});

/// Loads and decrypts the credentials of a database.
pub async fn credentials(db: &Db, enc: &Encrypter, d: &DatabaseRow) -> Result<Credentials, String> {
    let mut secrets = HashMap::new();
    for column in d.kind.encrypted_columns() {
        if let Some(cipher) = d.str(column) {
            secrets.insert(
                *column,
                enc.decrypt_string(cipher)
                    .map_err(|_| "The MAC is invalid.".to_owned())?,
            );
        }
    }
    let variables =
        env::load_without_remote_for(db, enc, &env::Owner::database(d), d.server_id()).await?;
    let mut locked = false;
    // Redis, KeyDB and Dragonfly read their server password from REDIS_PASSWORD.
    let password_key =
        matches!(d.kind, Kind::Redis | Kind::Keydb | Kind::Dragonfly).then_some("REDIS_PASSWORD");
    // KeyDB and Dragonfly look at `serverPasswordEnvironmentVariable()`, which legacy databases do not have.
    let legacy_ignored = d.kind != Kind::Redis && d.bool("legacy_password_quoting");
    if let Some(v) = password_key
        .filter(|_| !legacy_ignored)
        .and_then(|k| variables.iter().find(|v| v.key == k))
    {
        let references: Vec<(String, String)> = SHARED_REFERENCE
            .captures_iter(v.value.as_deref().unwrap_or_default())
            .map(|c| (c[1].to_owned(), c[2].to_owned()))
            .collect();
        locked = v.is_shown_once
            || (!references.is_empty()
                && coolify_db::environment_variables::references_locked_shared(
                    db,
                    d.team_id,
                    &references,
                )
                .await
                .map_err(|e| e.to_string())?);
    }
    Ok(Credentials {
        secrets,
        variables,
        locked,
    })
}

/// PHP `rawurlencode`.
pub fn rawurlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// PHP `version_compare($v, '6.0', '>=')` for the image tags Redis uses.
fn version_at_least_6(v: &str) -> bool {
    // version_compare canonicalizes `-`, `_`, `+` to `.` and splits letters from digits; a tag
    // like `7.2` or `7-alpine` compares by its leading number.
    let first: String = v.chars().take_while(char::is_ascii_digit).collect();
    match first.parse::<u64>() {
        Ok(n) => n >= 6,
        Err(_) => false,
    }
}

/// `formatHostForUrl`.
fn host_for_url(ip: &str) -> String {
    if ip.contains(':') && !ip.starts_with('[') {
        format!("[{ip}]")
    } else {
        ip.to_owned()
    }
}

/// The SSL query parameters of a connection URL, as upstream's model accessors append them.
/// Kinds without SSL parameters in their URL (MariaDB, ClickHouse, SQLite) leave it empty.
fn ssl_suffix(d: &DatabaseRow) -> String {
    if !d.bool("enable_ssl") {
        return String::new();
    }
    let mode = d.str("ssl_mode").unwrap_or_default();
    match d.kind {
        Kind::Postgresql => {
            let mut suffix = format!("?sslmode={mode}");
            if matches!(mode, "verify-ca" | "verify-full") {
                suffix.push_str("&sslrootcert=/etc/ssl/certs/coolify-ca.crt");
            }
            suffix
        }
        Kind::Mysql => {
            let mut suffix = format!("?ssl-mode={mode}");
            if matches!(mode, "VERIFY_CA" | "VERIFY_IDENTITY") {
                suffix.push_str("&ssl-ca=/etc/ssl/certs/coolify-ca.crt");
            }
            suffix
        }
        Kind::Mongodb => {
            let mut suffix = "&tls=true&tlsCAFile=/etc/mongo/certs/ca.pem".to_owned();
            if mode == "verify-full" {
                suffix.push_str("&tlsCertificateKeyFile=/etc/mongo/certs/server.pem");
            }
            suffix
        }
        Kind::Redis | Kind::Keydb | Kind::Dragonfly => {
            if mode == "verify-ca" {
                "?cacert=/etc/ssl/certs/coolify-ca.crt".to_owned()
            } else {
                String::new()
            }
        }
        Kind::Mariadb | Kind::Clickhouse | Kind::Sqlite => String::new(),
    }
}

/// The URL for `host:port`, as the model's accessors build it.
fn url(d: &DatabaseRow, c: &Credentials, host: &str, port: i64) -> String {
    let s = |k: &str| d.str(k).unwrap_or_default().to_owned();
    let enc = rawurlencode;
    let ssl = ssl_suffix(d);
    match d.kind {
        Kind::Postgresql => format!(
            "postgres://{}:{}@{host}:{port}/{}{ssl}",
            enc(&s("postgres_user")),
            enc(&c.secret("postgres_password")),
            s("postgres_db")
        ),
        Kind::Redis => {
            let image = s("image");
            let version = image.split(':').nth(1).unwrap_or("0.0");
            let user = if version_at_least_6(version) {
                format!("{}:", enc(&c.redis_username()))
            } else {
                String::new()
            };
            let scheme = if d.bool("enable_ssl") {
                "rediss"
            } else {
                "redis"
            };
            format!(
                "{scheme}://{user}{}@{host}:{port}/0{ssl}",
                enc(&c.connection_password(d))
            )
        }
        Kind::Keydb | Kind::Dragonfly => {
            let scheme = if d.bool("enable_ssl") {
                "rediss"
            } else {
                "redis"
            };
            format!(
                "{scheme}://:{}@{host}:{port}/0{ssl}",
                enc(&c.connection_password(d))
            )
        }
        Kind::Mongodb => format!(
            "mongodb://{}:{}@{host}:{port}/?directConnection=true{ssl}",
            enc(&s("mongo_initdb_root_username")),
            enc(&c.secret("mongo_initdb_root_password"))
        ),
        Kind::Mysql => format!(
            "mysql://{}:{}@{host}:{port}/{}{ssl}",
            enc(&s("mysql_user")),
            enc(&c.secret("mysql_password")),
            s("mysql_database")
        ),
        Kind::Mariadb => format!(
            "mysql://{}:{}@{host}:{port}/{}",
            enc(&s("mariadb_user")),
            enc(&c.secret("mariadb_password")),
            s("mariadb_database")
        ),
        Kind::Clickhouse => format!(
            "clickhouse://{}:{}@{host}:{port}/{}",
            enc(&s("clickhouse_admin_user")),
            enc(&c.secret("clickhouse_admin_password")),
            d.str("clickhouse_db").unwrap_or("default")
        ),
        Kind::Sqlite => String::new(),
    }
}

/// The container port each kind listens on (`internal_db_url`).
pub fn internal_port(kind: Kind) -> i64 {
    match kind {
        Kind::Postgresql => 5432,
        Kind::Redis | Kind::Keydb | Kind::Dragonfly => 6379,
        Kind::Mongodb => 27017,
        Kind::Mysql | Kind::Mariadb => 3306,
        Kind::Clickhouse => 9000,
        Kind::Sqlite => 0,
    }
}

/// `internal_db_url`: SSL moves Redis, KeyDB and Dragonfly to their TLS port 6380.
pub fn internal_url(d: &DatabaseRow, c: &Credentials) -> String {
    let port = match d.kind {
        Kind::Redis | Kind::Keydb | Kind::Dragonfly if d.bool("enable_ssl") => 6380,
        kind => internal_port(kind),
    };
    url(d, c, &d.uuid, port)
}

/// `external_db_url`: with a public port and a server IP.
pub fn external_url(d: &DatabaseRow, c: &Credentials, server_ip: Option<&str>) -> Option<String> {
    let port = d
        .int("public_port")
        .filter(|p| *p != 0 && d.bool("is_public"))?;
    let ip = server_ip.filter(|ip| !ip.is_empty())?;
    Some(url(d, c, &host_for_url(ip), port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use coolify_db::records::Record;
    use serde_json::{Value, json};

    fn row(kind: Kind, fields: Value) -> DatabaseRow {
        DatabaseRow {
            kind,
            id: 1,
            uuid: "db-1".into(),
            team_id: 1,
            raw: fields.as_object().cloned().unwrap_or_default(),
            environment: Record::new(),
            project: Record::new(),
            team: Record::new(),
            destination: None,
        }
    }

    fn credentials(secrets: &[(&'static str, &str)]) -> Credentials {
        Credentials {
            secrets: secrets.iter().map(|(k, v)| (*k, (*v).to_owned())).collect(),
            variables: Vec::new(),
            locked: false,
        }
    }

    fn var(key: &str, value: &str) -> Var {
        Var {
            id: 1,
            key: key.into(),
            value: Some(value.into()),
            resolved: Some(value.into()),
            is_literal: false,
            is_multiline: false,
            is_shared: false,
            is_shown_once: false,
            is_runtime: false,
            is_buildtime: false,
            is_preview: false,
            uses_legacy_escaping: false,
            remote: false,
            preserve_compose_null: false,
            cipher: None,
            order: None,
        }
    }

    #[test]
    fn redis_versions() {
        assert!(version_at_least_6("7.2"));
        assert!(version_at_least_6("6.0"));
        assert!(!version_at_least_6("5.0.7"));
        assert!(!version_at_least_6("0.0"));
        assert!(!version_at_least_6("latest"));
        assert_eq!(rawurlencode("a b/c"), "a%20b%2Fc");
    }

    #[test]
    fn postgres_connection_urls_include_ssl_parameters() {
        let c = credentials(&[("postgres_password", "p@ss")]);
        let base = json!({
            "postgres_user": "app_user",
            "postgres_db": "app_db",
            "enable_ssl": false,
            "ssl_mode": "require",
            "is_public": true,
            "public_port": 15432,
        });
        let d = row(Kind::Postgresql, base.clone());
        assert_eq!(
            internal_url(&d, &c),
            "postgres://app_user:p%40ss@db-1:5432/app_db"
        );
        assert_eq!(
            external_url(&d, &c, Some("203.0.113.9")).as_deref(),
            Some("postgres://app_user:p%40ss@203.0.113.9:15432/app_db")
        );
        assert_eq!(
            external_url(&d, &c, Some("2001:db8::1")).as_deref(),
            Some("postgres://app_user:p%40ss@[2001:db8::1]:15432/app_db")
        );
        assert_eq!(external_url(&d, &c, Some("")), None);
        let mut not_public = base.clone();
        not_public["is_public"] = json!(false);
        assert_eq!(
            external_url(&row(Kind::Postgresql, not_public), &c, Some("203.0.113.9")),
            None
        );

        for (mode, suffix) in [
            ("allow", "?sslmode=allow"),
            ("prefer", "?sslmode=prefer"),
            ("require", "?sslmode=require"),
            (
                "verify-ca",
                "?sslmode=verify-ca&sslrootcert=/etc/ssl/certs/coolify-ca.crt",
            ),
            (
                "verify-full",
                "?sslmode=verify-full&sslrootcert=/etc/ssl/certs/coolify-ca.crt",
            ),
        ] {
            let mut fields = base.clone();
            fields["enable_ssl"] = json!(true);
            fields["ssl_mode"] = json!(mode);
            let d = row(Kind::Postgresql, fields);
            assert_eq!(
                internal_url(&d, &c),
                format!("postgres://app_user:p%40ss@db-1:5432/app_db{suffix}"),
                "{mode}"
            );
            let expected_external =
                format!("postgres://app_user:p%40ss@203.0.113.9:15432/app_db{suffix}");
            assert_eq!(
                external_url(&d, &c, Some("203.0.113.9")).as_deref(),
                Some(expected_external.as_str()),
                "{mode}"
            );
        }
        // A missing mode appends the empty PHP interpolation, as upstream does.
        let mut no_mode = base;
        no_mode["enable_ssl"] = json!(true);
        no_mode["ssl_mode"] = Value::Null;
        assert_eq!(
            internal_url(&row(Kind::Postgresql, no_mode), &c),
            "postgres://app_user:p%40ss@db-1:5432/app_db?sslmode="
        );
    }

    #[test]
    fn mysql_connection_urls_include_ssl_parameters() {
        let c = credentials(&[("mysql_password", "secret")]);
        let base = json!({
            "mysql_user": "root",
            "mysql_database": "shop",
            "enable_ssl": false,
            "ssl_mode": "REQUIRED",
            "is_public": true,
            "public_port": 3307,
        });
        let d = row(Kind::Mysql, base.clone());
        assert_eq!(internal_url(&d, &c), "mysql://root:secret@db-1:3306/shop");
        for (mode, suffix) in [
            ("PREFERRED", "?ssl-mode=PREFERRED"),
            ("REQUIRED", "?ssl-mode=REQUIRED"),
            (
                "VERIFY_CA",
                "?ssl-mode=VERIFY_CA&ssl-ca=/etc/ssl/certs/coolify-ca.crt",
            ),
            (
                "VERIFY_IDENTITY",
                "?ssl-mode=VERIFY_IDENTITY&ssl-ca=/etc/ssl/certs/coolify-ca.crt",
            ),
        ] {
            let mut fields = base.clone();
            fields["enable_ssl"] = json!(true);
            fields["ssl_mode"] = json!(mode);
            let d = row(Kind::Mysql, fields);
            assert_eq!(
                internal_url(&d, &c),
                format!("mysql://root:secret@db-1:3306/shop{suffix}"),
                "{mode}"
            );
            let expected_external = format!("mysql://root:secret@203.0.113.9:3307/shop{suffix}");
            assert_eq!(
                external_url(&d, &c, Some("203.0.113.9")).as_deref(),
                Some(expected_external.as_str()),
                "{mode}"
            );
        }
    }

    #[test]
    fn mongodb_connection_urls_include_tls_parameters() {
        let c = credentials(&[("mongo_initdb_root_password", "secret")]);
        let base = json!({
            "mongo_initdb_root_username": "root",
            "enable_ssl": false,
            "ssl_mode": "require",
            "is_public": true,
            "public_port": 27018,
        });
        let d = row(Kind::Mongodb, base.clone());
        assert_eq!(
            internal_url(&d, &c),
            "mongodb://root:secret@db-1:27017/?directConnection=true"
        );
        for (mode, suffix) in [
            ("require", "&tls=true&tlsCAFile=/etc/mongo/certs/ca.pem"),
            (
                "verify-full",
                "&tls=true&tlsCAFile=/etc/mongo/certs/ca.pem&tlsCertificateKeyFile=/etc/mongo/certs/server.pem",
            ),
        ] {
            let mut fields = base.clone();
            fields["enable_ssl"] = json!(true);
            fields["ssl_mode"] = json!(mode);
            let d = row(Kind::Mongodb, fields);
            assert_eq!(
                internal_url(&d, &c),
                format!("mongodb://root:secret@db-1:27017/?directConnection=true{suffix}"),
                "{mode}"
            );
            let expected_external =
                format!("mongodb://root:secret@203.0.113.9:27018/?directConnection=true{suffix}");
            assert_eq!(
                external_url(&d, &c, Some("203.0.113.9")).as_deref(),
                Some(expected_external.as_str()),
                "{mode}"
            );
        }
    }

    #[test]
    fn redis_urls_switch_scheme_and_internal_port_with_ssl() {
        let c = Credentials {
            secrets: HashMap::new(),
            variables: vec![
                var("REDIS_USERNAME", "default"),
                var("REDIS_PASSWORD", "secret"),
            ],
            locked: false,
        };
        let base = json!({
            "image": "redis:7.2",
            "legacy_password_quoting": false,
            "enable_ssl": false,
            "is_public": true,
            "public_port": 16379,
        });
        let d = row(Kind::Redis, base.clone());
        assert_eq!(internal_url(&d, &c), "redis://default:secret@db-1:6379/0");
        assert_eq!(
            external_url(&d, &c, Some("203.0.113.9")).as_deref(),
            Some("redis://default:secret@203.0.113.9:16379/0")
        );
        let mut fields = base;
        fields["enable_ssl"] = json!(true);
        let d = row(Kind::Redis, fields);
        assert_eq!(internal_url(&d, &c), "rediss://default:secret@db-1:6380/0");
        assert_eq!(
            external_url(&d, &c, Some("203.0.113.9")).as_deref(),
            Some("rediss://default:secret@203.0.113.9:16379/0")
        );
        // Older Redis images keep the password-only userinfo.
        let mut fields = json!({
            "image": "redis:5.0",
            "legacy_password_quoting": false,
            "enable_ssl": true,
            "is_public": true,
            "public_port": 16379,
        });
        let old = row(Kind::Redis, fields.clone());
        assert_eq!(internal_url(&old, &c), "rediss://secret@db-1:6380/0");
        fields["ssl_mode"] = json!("verify-ca");
        let old = row(Kind::Redis, fields);
        assert_eq!(
            internal_url(&old, &c),
            "rediss://secret@db-1:6380/0?cacert=/etc/ssl/certs/coolify-ca.crt"
        );
        assert_eq!(
            external_url(&old, &c, Some("203.0.113.9")).as_deref(),
            Some("rediss://secret@203.0.113.9:16379/0?cacert=/etc/ssl/certs/coolify-ca.crt")
        );
    }

    #[test]
    fn keydb_and_dragonfly_urls_switch_scheme_and_internal_port_with_ssl() {
        let keydb = credentials(&[("keydb_password", "kpass")]);
        let d = row(
            Kind::Keydb,
            json!({ "enable_ssl": false, "is_public": true, "public_port": 16379 }),
        );
        assert_eq!(internal_url(&d, &keydb), "redis://:kpass@db-1:6379/0");
        assert_eq!(
            external_url(&d, &keydb, Some("203.0.113.9")).as_deref(),
            Some("redis://:kpass@203.0.113.9:16379/0")
        );
        let d = row(Kind::Keydb, json!({ "enable_ssl": true }));
        assert_eq!(internal_url(&d, &keydb), "rediss://:kpass@db-1:6380/0");

        let dragonfly = credentials(&[("dragonfly_password", "dpass")]);
        let d = row(Kind::Dragonfly, json!({ "enable_ssl": false }));
        assert_eq!(internal_url(&d, &dragonfly), "redis://:dpass@db-1:6379/0");
        let d = row(Kind::Dragonfly, json!({ "enable_ssl": true }));
        assert_eq!(internal_url(&d, &dragonfly), "rediss://:dpass@db-1:6380/0");
    }

    #[test]
    fn mariadb_and_clickhouse_urls_ignore_ssl() {
        let mariadb = credentials(&[("mariadb_password", "mpass")]);
        let d = row(
            Kind::Mariadb,
            json!({
                "mariadb_user": "maria",
                "mariadb_database": "shop",
                "enable_ssl": true,
            }),
        );
        assert_eq!(
            internal_url(&d, &mariadb),
            "mysql://maria:mpass@db-1:3306/shop"
        );
        let clickhouse = credentials(&[("clickhouse_admin_password", "cpass")]);
        let d = row(
            Kind::Clickhouse,
            json!({
                "clickhouse_admin_user": "admin",
                "clickhouse_db": "default",
                "enable_ssl": true,
            }),
        );
        assert_eq!(
            internal_url(&d, &clickhouse),
            "clickhouse://admin:cpass@db-1:9000/default"
        );
    }
}
