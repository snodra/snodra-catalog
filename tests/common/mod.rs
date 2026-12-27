//! A PostgreSQL 18 container per test and the documents the tests record. Needs Docker.

#![allow(dead_code)]

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use snodra_catalog::Store;
use snodra_catalog::compat::PolicySpec;
use snodra_catalog::messages::{ContractDoc, ContractRef, Enforcement, Kind, Record, Verdict};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::postgres::Postgres;

pub struct Db {
    pub url: String,
    _container: ContainerAsync<Postgres>,
}

pub async fn db() -> Db {
    let container = Postgres::default()
        .with_tag("18")
        .start()
        .await
        .expect("PostgreSQL 18 starts (Docker running?)");
    let port = container.get_host_port_ipv4(5432).await.unwrap();
    let host = container.get_host().await.unwrap();
    Db {
        url: format!("postgres://postgres:postgres@{host}:{port}/postgres"),
        _container: container,
    }
}

pub async fn store_on(db: &Db, enforcement: Enforcement) -> Store {
    Store::connect(
        &db.url,
        "BACKWARD".parse::<PolicySpec>().unwrap(),
        enforcement,
    )
    .await
    .expect("the store connects and migrates")
}

/// A struct-shaped schema as the libraries generate it.
pub fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

pub fn order_v1() -> Value {
    object(json!({"id": {"type": "string"}}), &["id"])
}

/// v1 plus an optional note: backward compatible.
pub fn order_v2_additive() -> Value {
    object(
        json!({"id": {"type": "string"}, "note": {"anyOf": [{"type": "string"}, {"type": "null"}]}}),
        &["id"],
    )
}

/// v1 plus a required total: not backward compatible.
pub fn order_v2_breaking() -> Value {
    object(
        json!({"id": {"type": "string"}, "total": {"type": "number"}}),
        &["id", "total"],
    )
}

pub fn reply_v1() -> Value {
    object(json!({"accepted": {"type": "boolean"}}), &["accepted"])
}

pub fn command(type_name: &str, payload: u32, response: u32) -> ContractRef {
    ContractRef {
        type_name: type_name.into(),
        kind: Kind::Command,
        payload_version: payload,
        response_version: response,
    }
}

pub fn doc(contract: ContractRef, payload: Value, response: Option<Value>) -> ContractDoc {
    ContractDoc {
        contract,
        payload_schema: payload,
        response_schema: response,
        service: "orders-service".into(),
        instance: "orders-1".into(),
        schema_override: false,
    }
}

pub fn at(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

pub fn record(hub: &str, contracts: Vec<ContractDoc>) -> Record {
    let verdicts = contracts.iter().map(|_| Verdict::New).collect();
    Record {
        hub_id: hub.into(),
        at: at("2026-12-01T10:00:00Z"),
        contracts,
        verdicts,
        reasons: Vec::new(),
        unchecked: false,
    }
}
