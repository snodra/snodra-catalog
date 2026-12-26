//! The catalogue in PostgreSQL (`migrations/`, run at startup): the recorded contract versions,
//! the version lines of their documents, the policies, the lifecycle and the audit.
//!
//! Several replicas may share one database and several hubs record the same registration: every
//! write is one transaction and idempotent. A `Record` inserts its rows in one global order
//! (documents, then versions, then audit entries, each sorted by key) so two concurrent records
//! never deadlock, and `ON CONFLICT` makes the second one a no-op or a merge (`last_seen`, the
//! services). A registration's audit entry carries a `dedup_key` (contract and instance): one
//! `registered` entry however many hubs record it. `check` is advisory and reads with plain
//! selects.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Postgres, Row, Transaction};

use crate::compat::{self, Doc, Outcome, PolicySpec, Role};
use crate::messages::{
    Audit, AuditAnswer, AuditEntry, Check, CheckAnswer, CheckResult, ContractDoc, ContractRef,
    DEFAULT_PAGE, Deprecate, Enforcement, History, HistoryAnswer, Kind, LifecycleAnswer,
    LifecycleEntry, LifecycleState, MAX_CONTRACTS, MAX_PAGE, Record, Retire, SetPolicy, TypePolicy,
    Undeprecate, Verdict, VersionEntry,
};

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Why a call failed: the request is wrong (`INVALID_REQUEST`, a short message), or the database
/// failed (a handler error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    Invalid(String),
    Database(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Invalid(m) => f.write_str(m),
            StoreError::Database(m) => write!(f, "database: {m}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        StoreError::Database(e.to_string())
    }
}

impl From<sqlx::migrate::MigrateError> for StoreError {
    fn from(e: sqlx::migrate::MigrateError) -> Self {
        StoreError::Database(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(StoreError::Invalid(message.into()))
}

/// The canonical form of a JSON document, as the hub's: object keys sorted (by their UTF-8 bytes),
/// array order kept, no insignificant whitespace. Written here rather than left to `serde_json`'s
/// map order, which a `preserve_order` feature anywhere in the build would change.
pub fn canonical(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
            out.push('{');
            for (i, (key, child)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                write_canonical(child, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, child) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(child, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// The lowercase hexadecimal SHA-256 of a document's canonical form, as the hub's.
pub fn schema_hash(value: &Value) -> String {
    Sha256::digest(canonical(value).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The longest type name accepted (the hub's bound).
const MAX_TYPE: usize = 1024;
/// The longest free text accepted (a deprecation message, an actor, a service name).
const MAX_TEXT: usize = 4096;

/// A version line of a type: its payload documents, its response documents, or an event's
/// payload documents.
fn role_name(role: Role) -> &'static str {
    match role {
        Role::Payload => "payload",
        Role::Response => "response",
        Role::Event => "event",
    }
}

fn check_text(what: &str, value: &str, max: usize) -> Result<()> {
    if value.len() > max {
        return invalid(format!("{what} is longer than {max} bytes"));
    }
    Ok(())
}

fn validate_ref(c: &ContractRef) -> Result<()> {
    if c.type_name.trim().is_empty() {
        return invalid("a contract needs a type");
    }
    check_text("a type", &c.type_name, MAX_TYPE)?;
    if c.payload_version < 1 || c.payload_version > i32::MAX as u32 {
        return invalid(format!("{c}: payloadVersion must be at least 1"));
    }
    match c.kind {
        Kind::Event if c.response_version != 0 => {
            invalid(format!("{c}: an event's responseVersion is 0"))
        }
        Kind::Command | Kind::Query
            if c.response_version < 1 || c.response_version > i32::MAX as u32 =>
        {
            invalid(format!("{c}: responseVersion must be at least 1"))
        }
        _ => Ok(()),
    }
}

fn validate_doc(d: &ContractDoc) -> Result<()> {
    let c = &d.contract;
    validate_ref(c)?;
    if !d.payload_schema.is_object() {
        return invalid(format!("{c}: payloadSchema must be a JSON object"));
    }
    match (c.kind, &d.response_schema) {
        (Kind::Event, Some(Value::Null) | None) => {}
        (Kind::Event, Some(_)) => {
            return invalid(format!("{c}: an event has no responseSchema"));
        }
        (_, Some(Value::Object(_))) => {}
        _ => return invalid(format!("{c}: responseSchema must be a JSON object")),
    }
    check_text("a service name", &d.service, MAX_TEXT)?;
    check_text("an instance id", &d.instance, MAX_TEXT)?;
    Ok(())
}

fn validate_batch(docs: &[ContractDoc]) -> Result<()> {
    if docs.len() > MAX_CONTRACTS {
        return invalid(format!(
            "{} contracts; at most {MAX_CONTRACTS} in one call",
            docs.len()
        ));
    }
    docs.iter().try_for_each(validate_doc)
}

/// The admin's identity the hub set; an admin command without one is refused.
fn actor(actor: &Option<String>) -> Result<String> {
    match actor.as_deref().map(str::trim) {
        Some(a) if !a.is_empty() => {
            check_text("an actor", a, MAX_TEXT)?;
            Ok(a.to_string())
        }
        _ => invalid("an admin command needs an actor (set by the hub from the caller)"),
    }
}

fn page(limit: Option<u32>) -> Result<i64> {
    match limit.unwrap_or(DEFAULT_PAGE) {
        0 => invalid("limit must be at least 1"),
        n if n > MAX_PAGE => invalid(format!("limit is at most {MAX_PAGE}")),
        n => Ok(i64::from(n)),
    }
}

/// One document of a contract on its version line.
struct LineDoc<'a> {
    role: Role,
    version: u32,
    schema: &'a Value,
}

/// The lines a contract's documents belong to: its payload (an event's payload) and, for a
/// command or a query, its response.
fn lines(d: &ContractDoc) -> Vec<LineDoc<'_>> {
    let c = &d.contract;
    let mut out = vec![LineDoc {
        role: if c.kind == Kind::Event {
            Role::Event
        } else {
            Role::Payload
        },
        version: c.payload_version,
        schema: &d.payload_schema,
    }];
    if c.kind != Kind::Event
        && let Some(schema) = d.response_schema.as_ref().filter(|s| s.is_object())
    {
        out.push(LineDoc {
            role: Role::Response,
            version: c.response_version,
            schema,
        });
    }
    out
}

/// A recorded document of a line.
#[derive(Clone)]
struct Recorded {
    schema: Value,
    hash: String,
    schema_override: bool,
}

/// A stored lifecycle row.
#[derive(Clone)]
struct StoredLifecycle {
    state: LifecycleState,
    message: Option<String>,
    retire_at: Option<DateTime<Utc>>,
}

impl StoredLifecycle {
    /// The state at `now`: a deprecation whose retirement date has passed is a retirement.
    fn effective(&self, now: DateTime<Utc>) -> LifecycleState {
        match (self.state, self.retire_at) {
            (LifecycleState::Deprecated, Some(at)) if at <= now => LifecycleState::Retired,
            (state, _) => state,
        }
    }
}

fn i32_of(v: u32) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

fn u32_of(v: i32) -> u32 {
    u32::try_from(v).unwrap_or(0)
}

fn parse_state(s: &str) -> LifecycleState {
    match s {
        "retired" => LifecycleState::Retired,
        "deprecated" => LifecycleState::Deprecated,
        _ => LifecycleState::Active,
    }
}

fn contract_of(row: &sqlx::postgres::PgRow) -> Result<ContractRef> {
    let kind: String = row.try_get("kind")?;
    Ok(ContractRef {
        type_name: row.try_get("type")?,
        kind: Kind::parse(&kind)
            .ok_or_else(|| StoreError::Database(format!("unknown kind {kind:?}")))?,
        payload_version: u32_of(row.try_get("payload_version")?),
        response_version: u32_of(row.try_get("response_version")?),
    })
}

/// The catalogue store. Cheap to clone (it shares the connection pool).
#[derive(Clone)]
pub struct Store {
    pool: PgPool,
    default_policy: PolicySpec,
    enforcement: Enforcement,
}

impl Store {
    /// Connects to `url` and runs the migrations.
    pub async fn connect(
        url: &str,
        default_policy: PolicySpec,
        enforcement: Enforcement,
    ) -> Result<Store> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect(url)
            .await?;
        let store = Store::new(pool, default_policy, enforcement);
        store.migrate().await?;
        Ok(store)
    }

    /// A store on `pool` (migrations not run: see [`Store::migrate`]).
    pub fn new(pool: PgPool, default_policy: PolicySpec, enforcement: Enforcement) -> Store {
        Store {
            pool,
            default_policy,
            enforcement,
        }
    }

    /// Runs the migrations that have not run (several replicas may start at once: sqlx takes an
    /// advisory lock).
    pub async fn migrate(&self) -> Result<()> {
        MIGRATOR.run(&self.pool).await?;
        Ok(())
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Whether the database answers.
    pub async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }

    // --- Record ------------------------------------------------------------------------------

    /// Records the contracts of a registration a hub accepted: the documents not yet on their
    /// lines (the first content of a version is kept), the contract versions (`last_seen` and the
    /// services merged), and one `registered` audit entry per contract and instance.
    pub async fn record(&self, record: Record) -> Result<()> {
        validate_batch(&record.contracts)?;
        if record.hub_id.trim().is_empty() {
            return invalid("a record needs the hub's id");
        }
        check_text("a hub id", &record.hub_id, MAX_TEXT)?;
        if !record.verdicts.is_empty() && record.verdicts.len() != record.contracts.len() {
            return invalid(format!(
                "{} verdicts for {} contracts",
                record.verdicts.len(),
                record.contracts.len()
            ));
        }
        // `first_seen`, `last_seen` and the `registered` entry's `at` are the hub's clock
        // (`Record.at`, when it accepted the registration), not this add-on's: a late record
        // keeps its time, and `LEAST`/`GREATEST` order records from several hubs.
        let at = record.at;
        // Each phase in key order, the phases in one order: concurrent records lock alike.
        let mut documents: BTreeMap<(String, &'static str, u32), (&Value, bool)> = BTreeMap::new();
        let mut versions: BTreeMap<&ContractRef, (&ContractDoc, BTreeSet<&str>)> = BTreeMap::new();
        let mut audits: BTreeMap<String, (usize, &ContractDoc)> = BTreeMap::new();
        for (i, d) in record.contracts.iter().enumerate() {
            for line in lines(d) {
                documents
                    .entry((
                        d.contract.type_name.clone(),
                        role_name(line.role),
                        line.version,
                    ))
                    .or_insert((line.schema, d.schema_override));
            }
            versions
                .entry(&d.contract)
                .or_insert_with(|| (d, BTreeSet::new()))
                .1
                .insert(d.service.as_str());
            audits
                .entry(registered_key(&d.contract, &d.instance))
                .or_insert((i, d));
        }
        let mut tx = self.pool.begin().await?;
        for ((type_name, role, version), (schema, schema_override)) in &documents {
            sqlx::query(
                "INSERT INTO catalog_documents (type, role, version, schema, hash, schema_override, first_seen) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (type, role, version) DO NOTHING",
            )
            .bind(type_name)
            .bind(*role)
            .bind(i32_of(*version))
            .bind(*schema)
            .bind(schema_hash(schema))
            .bind(*schema_override)
            .bind(at)
            .execute(&mut *tx)
            .await?;
        }
        for (c, (d, services)) in &versions {
            let response = d.response_schema.as_ref().filter(|s| s.is_object());
            let services: Vec<&str> = services.iter().copied().collect();
            sqlx::query(
                "INSERT INTO catalog_versions (type, kind, payload_version, response_version, \
                   payload_schema, response_schema, payload_hash, response_hash, first_seen, last_seen, services) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9, $10) \
                 ON CONFLICT (type, kind, payload_version, response_version) DO UPDATE SET \
                   first_seen = LEAST(catalog_versions.first_seen, EXCLUDED.first_seen), \
                   last_seen = GREATEST(catalog_versions.last_seen, EXCLUDED.last_seen), \
                   services = ARRAY(SELECT DISTINCT s FROM unnest(catalog_versions.services || EXCLUDED.services) AS s ORDER BY s)",
            )
            .bind(&c.type_name)
            .bind(c.kind.as_str())
            .bind(i32_of(c.payload_version))
            .bind(i32_of(c.response_version))
            .bind(&d.payload_schema)
            .bind(response)
            .bind(schema_hash(&d.payload_schema))
            .bind(response.map(schema_hash))
            .bind(at)
            .bind(&services)
            .execute(&mut *tx)
            .await?;
        }
        for (key, (i, d)) in &audits {
            let mut detail = json!({
                "service": d.service,
                "instance": d.instance,
                "unchecked": record.unchecked,
            });
            if let Some(v) = record.verdicts.get(*i) {
                detail["verdict"] = json!(v);
            }
            sqlx::query(
                "INSERT INTO catalog_audit (at, actor, hub_id, action, subject, detail, dedup_key) \
                 VALUES ($1, NULL, $2, 'registered', $3, $4, $5) ON CONFLICT (dedup_key) DO NOTHING",
            )
            .bind(at)
            .bind(&record.hub_id)
            .bind(json!(d.contract))
            .bind(detail)
            .bind(key)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    // --- Check -------------------------------------------------------------------------------

    /// How each contract compares with the recorded history (see the README's compatibility
    /// section); nothing is written.
    pub async fn check(&self, docs: &[ContractDoc]) -> Result<CheckAnswer> {
        validate_batch(docs)?;
        let types: Vec<String> = docs
            .iter()
            .map(|d| d.contract.type_name.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let policies = self.policies_of(&types).await?;
        let lifecycle = self.lifecycle_of(&types).await?;
        let mut recorded: HashMap<(String, &'static str), BTreeMap<u32, Recorded>> = HashMap::new();
        let rows = sqlx::query(
            "SELECT type, role, version, schema, hash, schema_override FROM catalog_documents \
             WHERE type = ANY($1)",
        )
        .bind(&types)
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            let role: String = row.try_get("role")?;
            let role = match role.as_str() {
                "payload" => "payload",
                "response" => "response",
                _ => "event",
            };
            recorded
                .entry((row.try_get("type")?, role))
                .or_default()
                .insert(
                    u32_of(row.try_get("version")?),
                    Recorded {
                        schema: row.try_get("schema")?,
                        hash: row.try_get("hash")?,
                        schema_override: row.try_get("schema_override")?,
                    },
                );
        }
        let now = Utc::now();
        let empty = BTreeMap::new();
        let results = docs
            .iter()
            .map(|d| {
                let c = &d.contract;
                let policy = policies
                    .get(&c.type_name)
                    .copied()
                    .unwrap_or(self.default_policy);
                let stored = lifecycle.get(c);
                let state = stored.map_or(LifecycleState::Active, |l| l.effective(now));
                let mut verdict = Verdict::New;
                let mut reasons = Vec::new();
                let mut worse = |v: Verdict, why: Vec<String>, reasons: &mut Vec<String>| {
                    if v.severity() > verdict.severity() {
                        verdict = v;
                    }
                    reasons.extend(why);
                };
                if state == LifecycleState::Retired {
                    worse(
                        Verdict::Retired,
                        vec![format!("{c} is retired")],
                        &mut reasons,
                    );
                }
                for line in lines(d) {
                    let name = role_name(line.role);
                    let held = recorded.get(&(c.type_name.clone(), name)).unwrap_or(&empty);
                    let (v, why) = check_doc(policy, line, d.schema_override, held);
                    worse(v, why, &mut reasons);
                }
                CheckResult {
                    contract: c.clone(),
                    verdict,
                    policy: policy.to_string(),
                    reasons,
                    lifecycle: state,
                    message: stored.and_then(|l| l.message.clone()),
                    retire_at: stored.and_then(|l| l.retire_at),
                }
            })
            .collect();
        Ok(CheckAnswer {
            results,
            enforcement: self.enforcement,
        })
    }

    async fn policies_of(&self, types: &[String]) -> Result<HashMap<String, PolicySpec>> {
        let rows = sqlx::query("SELECT type, policy FROM catalog_policies WHERE type = ANY($1)")
            .bind(types)
            .fetch_all(&self.pool)
            .await?;
        let mut out = HashMap::new();
        for row in rows {
            let policy: String = row.try_get("policy")?;
            if let Ok(spec) = policy.parse::<PolicySpec>() {
                out.insert(row.try_get("type")?, spec);
            }
        }
        Ok(out)
    }

    async fn lifecycle_of(
        &self,
        types: &[String],
    ) -> Result<HashMap<ContractRef, StoredLifecycle>> {
        let rows = sqlx::query(
            "SELECT type, kind, payload_version, response_version, state, message, retire_at \
             FROM catalog_lifecycle WHERE type = ANY($1)",
        )
        .bind(types)
        .fetch_all(&self.pool)
        .await?;
        let mut out = HashMap::new();
        for row in rows {
            let state: String = row.try_get("state")?;
            out.insert(
                contract_of(&row)?,
                StoredLifecycle {
                    state: parse_state(&state),
                    message: row.try_get("message")?,
                    retire_at: row.try_get("retire_at")?,
                },
            );
        }
        Ok(out)
    }

    // --- Reads -------------------------------------------------------------------------------

    /// The recorded versions in key order, a page at a time.
    pub async fn history(&self, request: History) -> Result<HistoryAnswer> {
        let limit = page(request.limit)?;
        let after = match request.after.as_deref() {
            None | Some("") => None,
            Some(cursor) => Some(
                serde_json::from_str::<ContractRef>(cursor)
                    .map_err(|_| StoreError::Invalid("after is not a History cursor".into()))?,
            ),
        };
        let rows = sqlx::query(
            "SELECT type, kind, payload_version, response_version, payload_schema, response_schema, \
               payload_hash, response_hash, first_seen, last_seen, services FROM catalog_versions \
             WHERE ($1::text IS NULL OR type = $1) \
               AND ($2::text IS NULL OR (type, kind, payload_version, response_version) > ($2, $3, $4, $5)) \
             ORDER BY type, kind, payload_version, response_version LIMIT $6",
        )
        .bind(request.type_name.as_deref())
        .bind(after.as_ref().map(|a| a.type_name.as_str()))
        .bind(after.as_ref().map(|a| a.kind.as_str()))
        .bind(after.as_ref().map(|a| i32_of(a.payload_version)))
        .bind(after.as_ref().map(|a| i32_of(a.response_version)))
        .bind(limit + 1)
        .fetch_all(&self.pool)
        .await?;
        let mut versions = Vec::new();
        for row in &rows {
            versions.push(VersionEntry {
                contract: contract_of(row)?,
                payload_schema: row.try_get("payload_schema")?,
                response_schema: row.try_get("response_schema")?,
                payload_hash: row.try_get("payload_hash")?,
                response_hash: row.try_get("response_hash")?,
                first_seen: row.try_get("first_seen")?,
                last_seen: row.try_get("last_seen")?,
                services: row.try_get("services")?,
            });
        }
        let next = if versions.len() as i64 > limit {
            versions.truncate(limit as usize);
            versions
                .last()
                .map(|v| serde_json::to_string(&v.contract).expect("a contract serialises"))
        } else {
            None
        };
        Ok(HistoryAnswer { versions, next })
    }

    /// Every contract that is not active (its state at the time of the answer) and every type's
    /// own policy.
    pub async fn lifecycle(&self) -> Result<LifecycleAnswer> {
        let now = Utc::now();
        let rows = sqlx::query(
            "SELECT type, kind, payload_version, response_version, state, message, retire_at \
             FROM catalog_lifecycle ORDER BY type, kind, payload_version, response_version",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut entries = Vec::new();
        for row in &rows {
            let state: String = row.try_get("state")?;
            let stored = StoredLifecycle {
                state: parse_state(&state),
                message: row.try_get("message")?,
                retire_at: row.try_get("retire_at")?,
            };
            entries.push(LifecycleEntry {
                contract: contract_of(row)?,
                lifecycle: stored.effective(now),
                message: stored.message,
                retire_at: stored.retire_at,
            });
        }
        let policies = sqlx::query("SELECT type, policy FROM catalog_policies ORDER BY type")
            .fetch_all(&self.pool)
            .await?
            .iter()
            .map(|row| {
                Ok(TypePolicy {
                    type_name: row.try_get("type")?,
                    policy: row.try_get("policy")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(LifecycleAnswer {
            entries,
            policies,
            at: now,
        })
    }

    /// The audit trail, newest first, a page at a time.
    pub async fn audit(&self, request: Audit) -> Result<AuditAnswer> {
        let limit = page(request.limit)?;
        let rows = sqlx::query(
            "SELECT id, at, actor, hub_id, action, subject, detail FROM catalog_audit \
             WHERE ($1::text IS NULL OR subject ->> 'type' = $1) AND ($2::bigint IS NULL OR id < $2) \
             ORDER BY id DESC LIMIT $3",
        )
        .bind(request.type_name.as_deref())
        .bind(request.before)
        .bind(limit + 1)
        .fetch_all(&self.pool)
        .await?;
        let mut entries = Vec::new();
        for row in &rows {
            entries.push(AuditEntry {
                id: row.try_get("id")?,
                at: row.try_get("at")?,
                actor: row.try_get("actor")?,
                hub_id: row.try_get("hub_id")?,
                action: row.try_get("action")?,
                subject: row.try_get("subject")?,
                detail: row.try_get("detail")?,
            });
        }
        let next = if entries.len() as i64 > limit {
            entries.truncate(limit as usize);
            entries.last().map(|e| e.id)
        } else {
            None
        };
        Ok(AuditAnswer { entries, next })
    }

    // --- Admin -------------------------------------------------------------------------------

    /// Sets a type's policy.
    pub async fn set_policy(&self, request: SetPolicy) -> Result<()> {
        let actor = actor(&request.actor)?;
        if request.type_name.trim().is_empty() {
            return invalid("a policy needs a type");
        }
        check_text("a type", &request.type_name, MAX_TYPE)?;
        let policy = request
            .policy
            .parse::<PolicySpec>()
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        lock(&mut tx, &format!("policy {}", request.type_name)).await?;
        let previous: Option<String> =
            sqlx::query_scalar("SELECT policy FROM catalog_policies WHERE type = $1 FOR UPDATE")
                .bind(&request.type_name)
                .fetch_optional(&mut *tx)
                .await?;
        sqlx::query(
            "INSERT INTO catalog_policies (type, policy) VALUES ($1, $2) \
             ON CONFLICT (type) DO UPDATE SET policy = EXCLUDED.policy",
        )
        .bind(&request.type_name)
        .bind(policy.to_string())
        .execute(&mut *tx)
        .await?;
        audit(
            &mut tx,
            &actor,
            request.hub_id.as_deref(),
            "policy-set",
            json!({"type": request.type_name}),
            json!({
                "policy": policy.to_string(),
                "previous": previous.unwrap_or_else(|| self.default_policy.to_string()),
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Deprecates a contract, with a message and an optional retirement date.
    pub async fn deprecate(&self, request: Deprecate) -> Result<()> {
        let actor = actor(&request.actor)?;
        validate_ref(&request.contract)?;
        check_text("a message", &request.message, MAX_TEXT)?;
        self.set_lifecycle(
            &request.contract,
            Some((
                LifecycleState::Deprecated,
                Some(request.message.clone()),
                request.retire_at,
            )),
            &actor,
            request.hub_id.as_deref(),
            "deprecated",
            json!({"message": request.message, "retireAt": request.retire_at}),
        )
        .await
    }

    /// Makes a contract active again.
    pub async fn undeprecate(&self, request: Undeprecate) -> Result<()> {
        let actor = actor(&request.actor)?;
        validate_ref(&request.contract)?;
        self.set_lifecycle(
            &request.contract,
            None,
            &actor,
            request.hub_id.as_deref(),
            "undeprecated",
            json!({}),
        )
        .await
    }

    /// Retires a contract now (its deprecation message is kept).
    pub async fn retire(&self, request: Retire) -> Result<()> {
        let actor = actor(&request.actor)?;
        validate_ref(&request.contract)?;
        self.set_lifecycle(
            &request.contract,
            Some((LifecycleState::Retired, None, None)),
            &actor,
            request.hub_id.as_deref(),
            "retired",
            json!({}),
        )
        .await
    }

    /// Sets (or, with `None`, clears) a contract's lifecycle and audits it with the state before.
    async fn set_lifecycle(
        &self,
        c: &ContractRef,
        to: Option<(LifecycleState, Option<String>, Option<DateTime<Utc>>)>,
        actor: &str,
        hub_id: Option<&str>,
        action: &str,
        mut detail: Value,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        // Serialises the admin commands of one contract, row or no row: the second one reads the
        // first one's state (`FOR UPDATE` alone locks nothing while there is no row yet).
        lock(
            &mut tx,
            &format!(
                "lifecycle {} {} {} {}",
                c.type_name, c.kind, c.payload_version, c.response_version
            ),
        )
        .await?;
        let now = Utc::now();
        let key = (
            c.type_name.as_str(),
            c.kind.as_str(),
            i32_of(c.payload_version),
            i32_of(c.response_version),
        );
        let previous = sqlx::query(
            "SELECT state, message, retire_at FROM catalog_lifecycle \
             WHERE type = $1 AND kind = $2 AND payload_version = $3 AND response_version = $4 FOR UPDATE",
        )
        .bind(key.0)
        .bind(key.1)
        .bind(key.2)
        .bind(key.3)
        .fetch_optional(&mut *tx)
        .await?
        .map(|row| {
            Ok::<_, StoreError>(StoredLifecycle {
                state: parse_state(&row.try_get::<String, _>("state")?),
                message: row.try_get("message")?,
                retire_at: row.try_get("retire_at")?,
            })
        })
        .transpose()?;
        let was = previous
            .as_ref()
            .map_or(LifecycleState::Active, |p| p.effective(now));
        if action == "deprecated" && was == LifecycleState::Retired {
            // The transaction rolls back on drop: nothing written.
            return invalid(format!("{c}: contract is retired; undeprecate it first"));
        }
        match to {
            None => {
                sqlx::query(
                    "DELETE FROM catalog_lifecycle \
                     WHERE type = $1 AND kind = $2 AND payload_version = $3 AND response_version = $4",
                )
                .bind(key.0)
                .bind(key.1)
                .bind(key.2)
                .bind(key.3)
                .execute(&mut *tx)
                .await?;
            }
            Some((state, message, retire_at)) => {
                let (message, retire_at) = if state == LifecycleState::Retired {
                    // A retirement keeps the deprecation's message; its date is now.
                    (previous.as_ref().and_then(|p| p.message.clone()), Some(now))
                } else {
                    (message, retire_at)
                };
                sqlx::query(
                    "INSERT INTO catalog_lifecycle (type, kind, payload_version, response_version, state, message, retire_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
                     ON CONFLICT (type, kind, payload_version, response_version) DO UPDATE SET \
                       state = EXCLUDED.state, message = EXCLUDED.message, retire_at = EXCLUDED.retire_at, updated_at = EXCLUDED.updated_at",
                )
                .bind(key.0)
                .bind(key.1)
                .bind(key.2)
                .bind(key.3)
                .bind(state.as_str())
                .bind(message)
                .bind(retire_at)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            }
        }
        detail["previous"] = json!(was.as_str());
        audit(&mut tx, actor, hub_id, action, json!(c), detail).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Deletes the audit entries older than `older_than`; the number deleted.
    pub async fn purge_audit(&self, older_than: DateTime<Utc>) -> Result<u64> {
        let done = sqlx::query("DELETE FROM catalog_audit WHERE at < $1")
            .bind(older_than)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected())
    }

    /// The `Check` of a request (the handler's entry point).
    pub async fn answer_check(&self, request: Check) -> Result<CheckAnswer> {
        self.check(&request.contracts).await
    }
}

/// The dedup key of a registration's audit entry: one per contract and instance.
fn registered_key(c: &ContractRef, instance: &str) -> String {
    format!(
        "registered {} {} {} {} {instance}",
        c.type_name, c.kind, c.payload_version, c.response_version
    )
}

/// A transaction-scoped advisory lock on `key`, released at commit or rollback.
async fn lock(tx: &mut Transaction<'_, Postgres>, key: &str) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn audit(
    tx: &mut Transaction<'_, Postgres>,
    actor: &str,
    hub_id: Option<&str>,
    action: &str,
    subject: Value,
    detail: Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO catalog_audit (at, actor, hub_id, action, subject, detail) \
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(Utc::now())
    .bind(actor)
    .bind(hub_id)
    .bind(action)
    .bind(subject)
    .bind(detail)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The verdict of one document on its line, against what the line holds:
///
/// - its version recorded with the same canonical content: compatible (nothing new);
/// - recorded with another content: content-changed;
/// - not recorded and no lower version: new;
/// - not recorded: compared under the policy with the highest lower version (every lower one
///   under a transitive policy), or, when a higher version is recorded, with its lower neighbour
///   only.
fn check_doc(
    policy: PolicySpec,
    line: LineDoc<'_>,
    schema_override: bool,
    held: &BTreeMap<u32, Recorded>,
) -> (Verdict, Vec<String>) {
    let name = role_name(line.role);
    let at = format!("{name} v{}", line.version);
    if let Some(recorded) = held.get(&line.version) {
        // The content is the schema alone: a document registered again with only its
        // `schemaOverride` flipped is the same content (the first flag recorded is kept).
        let hash = schema_hash(line.schema);
        if hash == recorded.hash {
            return (Verdict::Compatible, Vec::new());
        }
        return (
            Verdict::ContentChanged,
            vec![format!(
                "{at}: recorded with other content (sha256 {}, now {})",
                short(&recorded.hash),
                short(&hash)
            )],
        );
    }
    let lower: Vec<&Recorded> = held.range(..line.version).map(|(_, r)| r).collect();
    if lower.is_empty() {
        return (Verdict::New, Vec::new());
    }
    let has_higher = held.range(line.version..).next().is_some();
    let older: Vec<Doc<'_>> = if has_higher {
        lower.last().into_iter().map(|r| doc(r)).collect()
    } else {
        lower.iter().map(|r| doc(r)).collect()
    };
    let new = Doc {
        schema: line.schema,
        schema_override,
    };
    let policy = if has_higher {
        PolicySpec {
            transitive: false,
            ..policy
        }
    } else {
        policy
    };
    let prefix = |reasons: Vec<String>| {
        reasons
            .into_iter()
            .map(|r| format!("{at}: {r}"))
            .collect::<Vec<_>>()
    };
    match compat::check_line_with(policy, line.role, new, &older) {
        Outcome::Compatible => (Verdict::Compatible, Vec::new()),
        Outcome::Incompatible(r) => (Verdict::Incompatible, prefix(r)),
        Outcome::CannotProve(r) => (Verdict::CannotProve, prefix(r)),
    }
}

fn doc(r: &Recorded) -> Doc<'_> {
    Doc {
        schema: &r.schema,
        schema_override: r.schema_override,
    }
}

fn short(hash: &str) -> &str {
    &hash[..hash.len().min(12)]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The same document as the hub's `catalog::tests` cross-check: snodra-server's
    /// `schema_hash(&canonical_json(INPUT))` gives this hex.
    const INPUT: &str = r#"{ "type": "object", "required": ["id", "b"],
        "properties": { "zeta": {"type": "string", "description": "é \" / \u00e9"},
                        "id": {"type": "integer", "enum": [3, 1, 2]},
                        "Alpha": {"anyOf": [{"type": "null"}, {"type": "number"}]} },
        "$schema": "https://json-schema.org/draft/2020-12/schema", "additionalProperties": false }"#;
    const HUB_CANONICAL: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"Alpha":{"anyOf":[{"type":"null"},{"type":"number"}]},"id":{"enum":[3,1,2],"type":"integer"},"zeta":{"description":"é \" / é","type":"string"}},"required":["id","b"],"type":"object"}"#;
    const HUB_HASH: &str = "5f6ca409840efd7e8848e34dbc8c11f14184aaf3cec00fc26505a9b43464356b";

    #[test]
    fn canonical_form_and_hash_are_the_hubs() {
        let value: Value = serde_json::from_str(INPUT).unwrap();
        assert_eq!(canonical(&value), HUB_CANONICAL);
        assert_eq!(schema_hash(&value), HUB_HASH);
        // Key order and whitespace do not change it.
        let reordered = json!({
            "additionalProperties": false,
            "type": "object",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "required": ["id", "b"],
            "properties": {
                "Alpha": {"anyOf": [{"type": "null"}, {"type": "number"}]},
                "id": {"enum": [3, 1, 2], "type": "integer"},
                "zeta": {"type": "string", "description": "é \" / \u{e9}"},
            },
        });
        assert_eq!(schema_hash(&reordered), HUB_HASH);
    }
}
