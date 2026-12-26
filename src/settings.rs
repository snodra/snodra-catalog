//! The add-on's own settings, from the environment. The hub connection is the library's
//! [`snodra_messaging::Config`] (`SNODRA_SERVER_ADDRESS`, credentials, TLS). Every value is checked
//! at startup; a mistake names the variable and never echoes a secret.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;

use snodra_messaging::SecretString;

use crate::compat::PolicySpec;
use crate::messages::Enforcement;

/// The service name the add-on registers as (the hub's ACL entry names it).
pub const SERVICE: &str = "snodra-catalog";
/// Where the gRPC health service listens by default (`SNODRA_CATALOG_HEALTH_LISTEN`).
pub const DEFAULT_HEALTH_LISTEN: &str = "0.0.0.0:7090";
/// How long audit entries are kept by default (`SNODRA_CATALOG_AUDIT_RETENTION_DAYS`).
pub const DEFAULT_AUDIT_RETENTION_DAYS: u32 = 400;
/// The prefix of the add-on's own variables.
const PREFIX: &str = "SNODRA_CATALOG_";
const KNOWN: [&str; 5] = [
    "SNODRA_CATALOG_DATABASE_URL",
    "SNODRA_CATALOG_ENFORCEMENT",
    "SNODRA_CATALOG_DEFAULT_POLICY",
    "SNODRA_CATALOG_AUDIT_RETENTION_DAYS",
    "SNODRA_CATALOG_HEALTH_LISTEN",
];

/// Everything the add-on reads from the environment besides the hub connection.
#[derive(Clone, PartialEq)]
pub struct Settings {
    /// The PostgreSQL database (`SNODRA_CATALOG_DATABASE_URL`, required, `postgres://…`).
    pub database_url: SecretString,
    /// Whether the hubs refuse an incompatible or content-changed registration
    /// (`SNODRA_CATALOG_ENFORCEMENT`: `warn` or `refuse`, default `warn`).
    pub enforcement: Enforcement,
    /// The policy of a type without its own (`SNODRA_CATALOG_DEFAULT_POLICY`, default `BACKWARD`).
    pub default_policy: PolicySpec,
    /// How many days audit entries are kept (`SNODRA_CATALOG_AUDIT_RETENTION_DAYS`, default 400;
    /// 0 keeps them for ever).
    pub audit_retention_days: u32,
    /// The gRPC health service's address (`SNODRA_CATALOG_HEALTH_LISTEN`: unset or blank takes the
    /// default, `off` gives `None`).
    pub health_listen: Option<SocketAddr>,
    /// Where metrics are pushed (OTLP gRPC, `SNODRA_OTLP_ENDPOINT`); `None`: not exported.
    pub otlp_endpoint: Option<String>,
    /// Variables named `SNODRA_CATALOG_*` the add-on does not know: each is a startup warning, by
    /// name only.
    pub unknown: Vec<String>,
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("database_url", &"***")
            .field("enforcement", &self.enforcement)
            .field("default_policy", &self.default_policy.to_string())
            .field("audit_retention_days", &self.audit_retention_days)
            .field("health_listen", &self.health_listen)
            .field("otlp_endpoint", &self.otlp_endpoint)
            .field("unknown", &self.unknown)
            .finish()
    }
}

impl Settings {
    /// The settings of this process's environment (variables that are not UTF-8 are ignored).
    pub fn from_env() -> Result<Settings, String> {
        Self::from_vars(
            &std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect(),
        )
    }

    /// The settings of the variables `vars` (an unset or blank variable takes its default).
    pub fn from_vars(vars: &BTreeMap<String, String>) -> Result<Settings, String> {
        let get = |name: &str| {
            vars.get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let database_url = get("SNODRA_CATALOG_DATABASE_URL")
            .ok_or("SNODRA_CATALOG_DATABASE_URL is required (postgres://user:password@host/db)")?;
        if !(database_url.starts_with("postgres://") || database_url.starts_with("postgresql://")) {
            return Err(
                "SNODRA_CATALOG_DATABASE_URL must be a postgres:// or postgresql:// URL".into(),
            );
        }
        let enforcement = match get("SNODRA_CATALOG_ENFORCEMENT").as_deref() {
            None | Some("warn") => Enforcement::Warn,
            Some("refuse") => Enforcement::Refuse,
            Some(other) => {
                return Err(format!(
                    "SNODRA_CATALOG_ENFORCEMENT must be warn or refuse, not {other:?}"
                ));
            }
        };
        let default_policy = match get("SNODRA_CATALOG_DEFAULT_POLICY") {
            None => PolicySpec {
                policy: crate::compat::Policy::Backward,
                transitive: false,
            },
            Some(v) => v
                .parse::<PolicySpec>()
                .map_err(|e| format!("SNODRA_CATALOG_DEFAULT_POLICY: {e}"))?,
        };
        let audit_retention_days = match get("SNODRA_CATALOG_AUDIT_RETENTION_DAYS") {
            None => DEFAULT_AUDIT_RETENTION_DAYS,
            Some(v) => v.parse::<u32>().map_err(|_| {
                format!(
                    "SNODRA_CATALOG_AUDIT_RETENTION_DAYS must be a whole number of days, not {v:?}"
                )
            })?,
        };
        let health_listen = match get("SNODRA_CATALOG_HEALTH_LISTEN").as_deref() {
            Some("off") => None,
            other => {
                let text = other.unwrap_or(DEFAULT_HEALTH_LISTEN);
                Some(text.parse::<SocketAddr>().map_err(|_| {
                    format!("SNODRA_CATALOG_HEALTH_LISTEN must be host:port or off, not {text:?}")
                })?)
            }
        };
        Ok(Settings {
            database_url: SecretString::new(database_url),
            enforcement,
            default_policy,
            audit_retention_days,
            health_listen,
            otlp_endpoint: get("SNODRA_OTLP_ENDPOINT"),
            unknown: vars
                .keys()
                .filter(|k| k.starts_with(PREFIX) && !KNOWN.contains(&k.as_str()))
                .cloned()
                .collect(),
        })
    }

    /// How long audit entries are kept; `None` for ever.
    pub fn audit_retention(&self) -> Option<chrono::Duration> {
        (self.audit_retention_days > 0)
            .then(|| chrono::Duration::days(i64::from(self.audit_retention_days)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compat::Policy;

    const URL: &str = "postgres://catalog:secret@db:5432/catalog";

    fn settings(vars: &[(&str, &str)]) -> Result<Settings, String> {
        Settings::from_vars(
            &vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    #[test]
    fn defaults() {
        let s = settings(&[("SNODRA_CATALOG_DATABASE_URL", URL)]).unwrap();
        assert_eq!(s.database_url.expose(), URL);
        assert_eq!(s.enforcement, Enforcement::Warn);
        assert_eq!(s.default_policy.to_string(), "BACKWARD");
        assert_eq!(s.audit_retention_days, 400);
        assert_eq!(s.audit_retention(), Some(chrono::Duration::days(400)));
        assert_eq!(s.health_listen, Some("0.0.0.0:7090".parse().unwrap()));
        assert_eq!(s.otlp_endpoint, None);
        assert!(s.unknown.is_empty());
        assert!(!format!("{s:?}").contains("secret"), "the URL never prints");
    }

    #[test]
    fn every_setting_is_read_from_its_variable() {
        let s = settings(&[
            ("SNODRA_CATALOG_DATABASE_URL", URL),
            ("SNODRA_CATALOG_ENFORCEMENT", "refuse"),
            ("SNODRA_CATALOG_DEFAULT_POLICY", "FULL_TRANSITIVE"),
            ("SNODRA_CATALOG_AUDIT_RETENTION_DAYS", "0"),
            ("SNODRA_CATALOG_HEALTH_LISTEN", "off"),
            ("SNODRA_OTLP_ENDPOINT", "http://otel:4317"),
            ("SNODRA_CATALOG_ENFORCMENT", "refuse"),
        ])
        .unwrap();
        assert_eq!(s.enforcement, Enforcement::Refuse);
        assert_eq!(
            s.default_policy,
            PolicySpec {
                policy: Policy::Full,
                transitive: true
            }
        );
        assert_eq!(s.audit_retention(), None);
        assert_eq!(s.health_listen, None);
        assert_eq!(s.otlp_endpoint.as_deref(), Some("http://otel:4317"));
        assert_eq!(s.unknown, ["SNODRA_CATALOG_ENFORCMENT"]);
    }

    #[test]
    fn mistakes_name_their_variable() {
        let err = settings(&[]).unwrap_err();
        assert!(err.contains("SNODRA_CATALOG_DATABASE_URL"), "{err}");
        for (var, value, says) in [
            ("SNODRA_CATALOG_DATABASE_URL", "mysql://x", "postgres://"),
            ("SNODRA_CATALOG_ENFORCEMENT", "block", "warn or refuse"),
            ("SNODRA_CATALOG_DEFAULT_POLICY", "backward", "BACKWARD"),
            ("SNODRA_CATALOG_AUDIT_RETENTION_DAYS", "-1", "whole number"),
            (
                "SNODRA_CATALOG_HEALTH_LISTEN",
                "nowhere",
                "host:port or off",
            ),
        ] {
            let mut vars = vec![("SNODRA_CATALOG_DATABASE_URL", URL)];
            vars.retain(|(k, _)| *k != var);
            vars.push((var, value));
            let err = settings(&vars).expect_err(&format!("{var}={value}"));
            assert!(err.contains(var), "{var}={value}: {err}");
            assert!(err.contains(says), "{var}={value}: {err}");
        }
        let err =
            settings(&[("SNODRA_CATALOG_DATABASE_URL", "mysql://u:hunter2@h/db")]).unwrap_err();
        assert!(!err.contains("hunter2"), "the URL is not echoed: {err}");
    }
}
