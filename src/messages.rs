//! The wire messages of the reserved types `snodra.catalog.*`: JSON payloads in camelCase, the
//! hub's on one side and the add-on's on the other. Times are RFC 3339 (UTC); an event's
//! `responseVersion` is 0 and its `responseSchema` null.
//!
//! | Type | Kind | Request | Answer |
//! |---|---|---|---|
//! | `snodra.catalog.Check` | query | [`Check`] | [`CheckAnswer`] |
//! | `snodra.catalog.Record` | command | [`Record`] | [`RecordAnswer`] |
//! | `snodra.catalog.History` | query | [`History`] | [`HistoryAnswer`] |
//! | `snodra.catalog.Lifecycle` | query | [`Lifecycle`] | [`LifecycleAnswer`] |
//! | `snodra.catalog.Audit` | query | [`Audit`] | [`AuditAnswer`] |
//! | `snodra.catalog.SetPolicy` | command | [`SetPolicy`] | `{}` |
//! | `snodra.catalog.Deprecate` | command | [`Deprecate`] | `{}` |
//! | `snodra.catalog.Undeprecate` | command | [`Undeprecate`] | `{}` |
//! | `snodra.catalog.Retire` | command | [`Retire`] | `{}` |
//! | `snodra.catalog.Accept` | command | [`Accept`] | `{}` |

use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use snodra_messaging::{Command, MessageSchema, Query, message_type};

/// The most contracts one `Check` or `Record` carries.
pub const MAX_CONTRACTS: usize = 256;
/// The most entries one `History` or `Audit` page holds.
pub const MAX_PAGE: u32 = 500;
/// A page's size when the request names none.
pub const DEFAULT_PAGE: u32 = 100;

/// What a contract is: a command or a query (both documents), or an event (its payload only).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, MessageSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Command,
    Query,
    Event,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Command => "command",
            Kind::Query => "query",
            Kind::Event => "event",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "command" => Kind::Command,
            "query" => Kind::Query,
            "event" => Kind::Event,
            _ => return None,
        })
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A contract: the routing identity `(type, payload version, response version)` of a command or a
/// query, or `(type, payload version)` of an event (`responseVersion` 0).
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, MessageSchema,
)]
#[serde(rename_all = "camelCase")]
pub struct ContractRef {
    #[serde(rename = "type")]
    pub type_name: String,
    pub kind: Kind,
    pub payload_version: u32,
    pub response_version: u32,
}

impl fmt::Display for ContractRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            Kind::Event => write!(f, "event {} v{}", self.type_name, self.payload_version),
            kind => write!(
                f,
                "{kind} {} v{}/{}",
                self.type_name, self.payload_version, self.response_version
            ),
        }
    }
}

/// A contract with its documents, as a pod registered it: who registered it (`service`,
/// `instance`) and whether the documents are checked-in overrides (`schemaOverride`, false when
/// absent), which the checker reads as standard JSON Schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct ContractDoc {
    #[serde(flatten)]
    pub contract: ContractRef,
    pub payload_schema: Value,
    #[serde(default)]
    pub response_schema: Option<Value>,
    pub service: String,
    pub instance: String,
    #[serde(default)]
    pub schema_override: bool,
}

/// The answer of a check for one contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    Compatible,
    Incompatible,
    CannotProve,
    Retired,
    ContentChanged,
    New,
}

impl Verdict {
    /// How bad it is: the answer for a contract is the worst of its lines'.
    pub fn severity(self) -> u8 {
        match self {
            Verdict::New => 0,
            Verdict::Compatible => 1,
            Verdict::CannotProve => 2,
            Verdict::Incompatible => 3,
            Verdict::ContentChanged => 4,
            Verdict::Retired => 5,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Compatible => "compatible",
            Verdict::Incompatible => "incompatible",
            Verdict::CannotProve => "cannot-prove",
            Verdict::Retired => "retired",
            Verdict::ContentChanged => "content-changed",
            Verdict::New => "new",
        }
    }
}

/// A contract's lifecycle: active (no entry), deprecated (routed, with notices) or retired (new
/// registrations refused; explicitly, or once its retirement date has passed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "lowercase")]
pub enum LifecycleState {
    Active,
    Deprecated,
    Retired,
}

impl LifecycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            LifecycleState::Active => "active",
            LifecycleState::Deprecated => "deprecated",
            LifecycleState::Retired => "retired",
        }
    }
}

/// Whether the hub refuses an `incompatible` or `content-changed` registration
/// (`SNODRA_CATALOG_ENFORCEMENT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "lowercase")]
pub enum Enforcement {
    Warn,
    Refuse,
}

// --- Check ---------------------------------------------------------------------------------

/// `snodra.catalog.Check` (query): how each contract compares with the recorded history. At most
/// [`MAX_CONTRACTS`]. Advisory: it records nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub contracts: Vec<ContractDoc>,
}
message_type!(Check, "snodra.catalog.Check");
impl Query for Check {
    type Reply = CheckAnswer;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct CheckAnswer {
    /// One per contract asked, in order.
    pub results: Vec<CheckResult>,
    pub enforcement: Enforcement,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct CheckResult {
    pub contract: ContractRef,
    pub verdict: Verdict,
    /// The type's policy (its own, or the add-on's default).
    pub policy: String,
    /// Why, each naming the line (`payload`, `response`) and the JSON path.
    pub reasons: Vec<String>,
    pub lifecycle: LifecycleState,
    pub message: Option<String>,
    pub retire_at: Option<DateTime<Utc>>,
}

// --- Record --------------------------------------------------------------------------------

/// `snodra.catalog.Record` (command, sent by the hubs only): the contracts of a registration a hub
/// accepted, with the verdict of each (empty when `unchecked`) and, optionally, the reasons of
/// each verdict. Every hub that saw the registration records it; the add-on keeps one version row
/// and one `registered` audit entry per contract, instance, documents and verdict.
///
/// Each recorded document keeps the verdict it was recorded with: a breaking one (`incompatible`,
/// `content-changed`) keeps answering until an admin accepts the contract ([`Accept`]); an
/// unchecked one is compared again at every check until a record brings its verdict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub hub_id: String,
    pub at: DateTime<Utc>,
    pub contracts: Vec<ContractDoc>,
    #[serde(default)]
    pub verdicts: Vec<Verdict>,
    /// One list per contract, or empty. At most [`MAX_REASONS`] per contract are kept.
    #[serde(default)]
    pub reasons: Vec<Vec<String>>,
    #[serde(default)]
    pub unchecked: bool,
}
message_type!(Record, "snodra.catalog.Record");
impl Command for Record {
    type Reply = RecordAnswer;
}

/// The reasons of one verdict the add-on keeps.
pub const MAX_REASONS: usize = 32;

/// The answer of a `Record`: the documents whose version was already recorded with another
/// content (each is audited `content-changed`; the first content stays on the line).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecordAnswer {
    #[serde(default)]
    pub conflicts: Vec<RecordConflict>,
}

/// A document recorded for a version that holds another content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecordConflict {
    #[serde(rename = "type")]
    pub type_name: String,
    /// `payload`, `response` or `event`.
    pub role: String,
    pub version: u32,
    /// The hash of the content on the line.
    pub recorded_hash: String,
    /// The hash of the content this record brought.
    pub hash: String,
}

// --- History -------------------------------------------------------------------------------

/// `snodra.catalog.History` (query): the recorded versions, by type, kind and versions; `after`
/// is the `next` of the previous page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct History {
    #[serde(rename = "type", default)]
    pub type_name: Option<String>,
    /// At most [`MAX_PAGE`]; [`DEFAULT_PAGE`] when absent.
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub after: Option<String>,
}
message_type!(History, "snodra.catalog.History");
impl Query for History {
    type Reply = HistoryAnswer;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct HistoryAnswer {
    pub versions: Vec<VersionEntry>,
    /// The `after` of the next page; absent on the last one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct VersionEntry {
    #[serde(flatten)]
    pub contract: ContractRef,
    pub payload_schema: Value,
    pub response_schema: Option<Value>,
    pub payload_hash: String,
    pub response_hash: Option<String>,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    pub services: Vec<String>,
    /// The worst verdict a document of the contract was recorded with and that no admin accepted
    /// (`incompatible`, `content-changed`), or `unchecked`; absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<String>,
    /// Another content was recorded for one of its document versions and not accepted yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflicted: bool,
}

// --- Lifecycle -----------------------------------------------------------------------------

/// `snodra.catalog.Lifecycle` (query): every contract that is not active and every type's own
/// policy: what a hub caches.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, MessageSchema)]
pub struct Lifecycle {}
message_type!(Lifecycle, "snodra.catalog.Lifecycle");
impl Query for Lifecycle {
    type Reply = LifecycleAnswer;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleAnswer {
    pub entries: Vec<LifecycleEntry>,
    pub policies: Vec<TypePolicy>,
    /// When the answer was read: a deprecated entry whose `retireAt` is before it is retired.
    pub at: DateTime<Utc>,
    /// More than [`MAX_LIFECYCLE`] contracts are not active, or more than [`MAX_LIFECYCLE`] types
    /// have a policy: the answer holds the first ones in key order only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// The most entries (and, apart, policies) one `Lifecycle` answer holds.
pub const MAX_LIFECYCLE: usize = 50_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleEntry {
    #[serde(flatten)]
    pub contract: ContractRef,
    pub lifecycle: LifecycleState,
    pub message: Option<String>,
    pub retire_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, MessageSchema)]
pub struct TypePolicy {
    #[serde(rename = "type")]
    pub type_name: String,
    pub policy: String,
}

// --- Audit ---------------------------------------------------------------------------------

/// `snodra.catalog.Audit` (query): the audit trail, newest first; `before` is the `next` of the
/// previous page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct Audit {
    #[serde(rename = "type", default)]
    pub type_name: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
    #[serde(default)]
    pub before: Option<i64>,
}
message_type!(Audit, "snodra.catalog.Audit");
impl Query for Audit {
    type Reply = AuditAnswer;
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditAnswer {
    pub entries: Vec<AuditEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<i64>,
}

/// One audit entry. `action` is `registered`, `content-changed` (a record brought another content
/// for a recorded version; `detail` holds both hashes), `policy-set`, `deprecated`,
/// `undeprecated`, `retired` or `accepted`; `subject` a [`ContractRef`] or `{type}` (a policy); `actor` the admin (absent on
/// a registration), `hubId` the hub that sent it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub actor: Option<String>,
    pub hub_id: Option<String>,
    pub action: String,
    pub subject: Value,
    pub detail: Value,
}

// --- Admin commands ------------------------------------------------------------------------

/// `snodra.catalog.SetPolicy` (command, admins): the type's policy. `actor` is set by the hub.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetPolicy {
    #[serde(rename = "type")]
    pub type_name: String,
    pub policy: String,
    #[serde(default)]
    pub actor: Option<String>,
    /// The hub that forwarded it (informational).
    #[serde(default)]
    pub hub_id: Option<String>,
}
message_type!(SetPolicy, "snodra.catalog.SetPolicy");
impl Command for SetPolicy {
    type Reply = ();
}

/// `snodra.catalog.Deprecate` (command, admins): the contract is deprecated, with a message and an
/// optional retirement date.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct Deprecate {
    pub contract: ContractRef,
    pub message: String,
    #[serde(default)]
    pub retire_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub hub_id: Option<String>,
}
message_type!(Deprecate, "snodra.catalog.Deprecate");
impl Command for Deprecate {
    type Reply = ();
}

/// `snodra.catalog.Undeprecate` (command, admins): the contract is active again (from deprecated,
/// or from retired to undo a mistaken retirement).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct Undeprecate {
    pub contract: ContractRef,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub hub_id: Option<String>,
}
message_type!(Undeprecate, "snodra.catalog.Undeprecate");
impl Command for Undeprecate {
    type Reply = ();
}

/// `snodra.catalog.Retire` (command, admins): the contract is retired now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct Retire {
    pub contract: ContractRef,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub hub_id: Option<String>,
}
message_type!(Retire, "snodra.catalog.Retire");
impl Command for Retire {
    type Reply = ();
}

/// `snodra.catalog.Accept` (command, admins): the documents of the contract recorded with a
/// breaking verdict (or unchecked), and the other contents recorded for its versions, are
/// accepted: from now on its recorded documents answer `compatible`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, MessageSchema)]
#[serde(rename_all = "camelCase")]
pub struct Accept {
    pub contract: ContractRef,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub hub_id: Option<String>,
}
message_type!(Accept, "snodra.catalog.Accept");
impl Command for Accept {
    type Reply = ();
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn contract_docs_are_camel_case_with_the_contract_inline() {
        let doc: ContractDoc = serde_json::from_value(json!({
            "type": "orders.PlaceOrder", "kind": "command", "payloadVersion": 2,
            "responseVersion": 1, "payloadSchema": {"type": "object"},
            "responseSchema": {"type": "object"}, "service": "orders-service",
            "instance": "orders-1"
        }))
        .unwrap();
        assert_eq!(doc.contract.type_name, "orders.PlaceOrder");
        assert_eq!(doc.contract.kind, Kind::Command);
        assert!(!doc.schema_override, "schemaOverride defaults to false");
        let back = serde_json::to_value(&doc).unwrap();
        assert_eq!(back["payloadVersion"], 2);
        assert_eq!(back["schemaOverride"], false);
        let event: ContractDoc = serde_json::from_value(json!({
            "type": "orders.OrderPlaced", "kind": "event", "payloadVersion": 1,
            "responseVersion": 0, "payloadSchema": {}, "responseSchema": null,
            "service": "s", "instance": "i", "schemaOverride": true
        }))
        .unwrap();
        assert_eq!(event.response_schema, None);
        assert!(event.schema_override);
    }

    #[test]
    fn verdicts_and_states_are_written_as_the_wire_says() {
        assert_eq!(json!(Verdict::CannotProve), json!("cannot-prove"));
        assert_eq!(json!(Verdict::ContentChanged), json!("content-changed"));
        assert_eq!(json!(LifecycleState::Deprecated), json!("deprecated"));
        assert_eq!(json!(Enforcement::Refuse), json!("refuse"));
        for v in [
            Verdict::Compatible,
            Verdict::Incompatible,
            Verdict::CannotProve,
            Verdict::Retired,
            Verdict::ContentChanged,
            Verdict::New,
        ] {
            assert_eq!(json!(v), json!(v.as_str()));
        }
    }
}
