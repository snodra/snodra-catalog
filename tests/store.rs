//! The store on PostgreSQL 18 (a container per test). Needs Docker.

mod common;

use chrono::{Duration, Utc};
use common::*;
use serde_json::json;
use snodra_catalog::messages::{
    Audit, ContractRef, Deprecate, Enforcement, History, Kind, LifecycleState, Retire, SetPolicy,
    Undeprecate, Verdict,
};
use snodra_catalog::store::{StoreError, schema_hash};

#[tokio::test]
async fn first_record_creates_version_and_documents() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 1, 1);
    store
        .record(record(
            "hub-a",
            vec![doc(c.clone(), order_v1(), Some(reply_v1()))],
        ))
        .await
        .unwrap();

    let history = store.history(History::default()).await.unwrap();
    assert_eq!(history.versions.len(), 1);
    let v = &history.versions[0];
    assert_eq!(v.contract, c);
    assert_eq!(v.payload_schema, order_v1());
    assert_eq!(v.response_schema, Some(reply_v1()));
    assert_eq!(v.payload_hash, schema_hash(&order_v1()));
    assert_eq!(
        v.response_hash.as_deref(),
        Some(schema_hash(&reply_v1()).as_str())
    );
    assert_eq!(v.services, ["orders-service"]);
    assert_eq!(v.first_seen, at("2026-12-01T10:00:00Z"));
    assert_eq!(history.next, None);

    let lines: Vec<(String, String, i32)> =
        sqlx::query_as("SELECT type, role, version FROM catalog_documents ORDER BY role")
            .fetch_all(store.pool())
            .await
            .unwrap();
    assert_eq!(
        lines,
        [
            ("orders.PlaceOrder".into(), "payload".into(), 1),
            ("orders.PlaceOrder".into(), "response".into(), 1),
        ]
    );

    // Recorded again later by another service: last seen and the services merge.
    let mut again = record("hub-a", vec![doc(c.clone(), order_v1(), Some(reply_v1()))]);
    again.at = at("2026-12-02T10:00:00Z");
    again.contracts[0].service = "billing-service".into();
    store.record(again).await.unwrap();
    let v = store
        .history(History::default())
        .await
        .unwrap()
        .versions
        .remove(0);
    assert_eq!(v.first_seen, at("2026-12-01T10:00:00Z"));
    assert_eq!(v.last_seen, at("2026-12-02T10:00:00Z"));
    assert_eq!(v.services, ["billing-service", "orders-service"]);

    // An event: its payload line, response version 0, no response schema.
    let event = ContractRef {
        type_name: "orders.OrderPlaced".into(),
        kind: Kind::Event,
        payload_version: 1,
        response_version: 0,
    };
    store
        .record(record("hub-a", vec![doc(event.clone(), order_v1(), None)]))
        .await
        .unwrap();
    let events = store
        .history(History {
            type_name: Some("orders.OrderPlaced".into()),
            ..History::default()
        })
        .await
        .unwrap();
    assert_eq!(events.versions.len(), 1);
    assert_eq!(events.versions[0].response_schema, None);
    let role: String =
        sqlx::query_scalar("SELECT role FROM catalog_documents WHERE type = 'orders.OrderPlaced'")
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(role, "event");
}

#[tokio::test]
async fn history_pages_in_key_order() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let docs = (1..=5)
        .map(|v| {
            doc(
                command("orders.PlaceOrder", v, 1),
                order_v1(),
                Some(reply_v1()),
            )
        })
        .collect();
    store.record(record("hub-a", docs)).await.unwrap();
    let first = store
        .history(History {
            limit: Some(2),
            ..History::default()
        })
        .await
        .unwrap();
    assert_eq!(first.versions.len(), 2);
    let second = store
        .history(History {
            limit: Some(10),
            after: first.next.clone(),
            ..History::default()
        })
        .await
        .unwrap();
    let versions: Vec<u32> = first
        .versions
        .iter()
        .chain(&second.versions)
        .map(|v| v.contract.payload_version)
        .collect();
    assert_eq!(versions, [1, 2, 3, 4, 5]);
    assert_eq!(second.next, None);
    for bad in [Some(0), Some(501)] {
        let err = store
            .history(History {
                limit: bad,
                ..History::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, StoreError::Invalid(_)), "{err:?}");
    }
}

#[tokio::test]
async fn check_new_type_is_new() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 1, 1);
    let answer = store
        .check(&[doc(c.clone(), order_v1(), Some(reply_v1()))])
        .await
        .unwrap();
    assert_eq!(answer.enforcement, Enforcement::Warn);
    let r = &answer.results[0];
    assert_eq!(r.contract, c);
    assert_eq!(r.verdict, Verdict::New);
    assert_eq!(r.policy, "BACKWARD");
    assert!(r.reasons.is_empty());
    assert_eq!(r.lifecycle, LifecycleState::Active);
    assert_eq!((r.message.as_deref(), r.retire_at), (None, None));
    // A check records nothing.
    assert!(
        store
            .history(History::default())
            .await
            .unwrap()
            .versions
            .is_empty()
    );

    // The same contract once recorded, with the same documents: nothing new, compatible.
    store
        .record(record(
            "hub-a",
            vec![doc(c.clone(), order_v1(), Some(reply_v1()))],
        ))
        .await
        .unwrap();
    let same = store
        .check(&[doc(c, order_v1(), Some(reply_v1()))])
        .await
        .unwrap();
    assert_eq!(same.results[0].verdict, Verdict::Compatible);
    assert!(same.results[0].reasons.is_empty());
}

#[tokio::test]
async fn check_compares_with_highest_lower_version() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Refuse).await;
    // Payload v1 requires id; v2 adds a required total (as the reader v3 sees it, still in v2).
    store
        .record(record(
            "hub-a",
            vec![
                doc(
                    command("orders.PlaceOrder", 1, 1),
                    order_v1(),
                    Some(reply_v1()),
                ),
                doc(
                    command("orders.PlaceOrder", 2, 1),
                    order_v2_breaking(),
                    Some(reply_v1()),
                ),
            ],
        ))
        .await
        .unwrap();
    // v3 = v2's documents: compatible with v2 (the highest lower), though breaking against v1.
    let answer = store
        .check(&[doc(
            command("orders.PlaceOrder", 3, 1),
            order_v2_breaking(),
            Some(reply_v1()),
        )])
        .await
        .unwrap();
    assert_eq!(answer.enforcement, Enforcement::Refuse);
    assert_eq!(answer.results[0].verdict, Verdict::Compatible, "{answer:?}");

    // Under BACKWARD_TRANSITIVE every lower version counts: v1 is not readable as v3.
    store
        .set_policy(SetPolicy {
            type_name: "orders.PlaceOrder".into(),
            policy: "BACKWARD_TRANSITIVE".into(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    let transitive = store
        .check(&[doc(
            command("orders.PlaceOrder", 3, 1),
            order_v2_breaking(),
            Some(reply_v1()),
        )])
        .await
        .unwrap();
    let r = &transitive.results[0];
    assert_eq!(r.policy, "BACKWARD_TRANSITIVE");
    assert_eq!(r.verdict, Verdict::Incompatible, "{r:?}");
    assert!(
        r.reasons
            .iter()
            .any(|x| x.starts_with("payload v3: ") && x.contains("/properties/total")),
        "{r:?}"
    );

    // A breaking new response: old callers read the new reply (BACKWARD on the response line).
    store
        .set_policy(SetPolicy {
            type_name: "orders.PlaceOrder".into(),
            policy: "BACKWARD".into(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    let narrower_reply = object(json!({}), &[]);
    let response = store
        .check(&[doc(
            command("orders.PlaceOrder", 2, 2),
            order_v2_breaking(),
            Some(narrower_reply),
        )])
        .await
        .unwrap();
    let r = &response.results[0];
    assert_eq!(r.verdict, Verdict::Incompatible, "{r:?}");
    assert!(
        r.reasons
            .iter()
            .any(|x| x.starts_with("response v2: ") && x.contains("/properties/accepted")),
        "{r:?}"
    );

    // A version below the current maximum is compared with its lower neighbour only: payload
    // v4 and v6 recorded, v5 is compared with v4 alone, even under a transitive policy.
    store
        .record(record(
            "hub-a",
            vec![
                doc(command("orders.Cancel", 1, 1), order_v1(), Some(reply_v1())),
                doc(
                    command("orders.Cancel", 4, 1),
                    order_v2_breaking(),
                    Some(reply_v1()),
                ),
                doc(
                    command("orders.Cancel", 6, 1),
                    order_v2_breaking(),
                    Some(reply_v1()),
                ),
            ],
        ))
        .await
        .unwrap();
    store
        .set_policy(SetPolicy {
            type_name: "orders.Cancel".into(),
            policy: "BACKWARD_TRANSITIVE".into(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    let between = store
        .check(&[doc(
            command("orders.Cancel", 5, 1),
            order_v2_breaking(),
            Some(reply_v1()),
        )])
        .await
        .unwrap();
    assert_eq!(
        between.results[0].verdict,
        Verdict::Compatible,
        "{between:?}"
    );
}

#[tokio::test]
async fn check_recorded_version_with_other_content_is_content_changed() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 1, 1);
    store
        .record(record(
            "hub-a",
            vec![doc(c.clone(), order_v1(), Some(reply_v1()))],
        ))
        .await
        .unwrap();
    // Even a compatible change is a changed content when the version is the same.
    let answer = store
        .check(&[doc(c.clone(), order_v2_additive(), Some(reply_v1()))])
        .await
        .unwrap();
    let r = &answer.results[0];
    assert_eq!(r.verdict, Verdict::ContentChanged);
    assert!(
        r.reasons
            .iter()
            .any(|x| x.starts_with("payload v1: recorded with other content")),
        "{r:?}"
    );
    // Key order and whitespace do not change the content (canonical form).
    let reordered: serde_json::Value = serde_json::from_str(
        r#"{ "required": ["id"], "properties": {"id": {"type": "string"}}, "type": "object",
             "$schema": "https://json-schema.org/draft/2020-12/schema" }"#,
    )
    .unwrap();
    let same = store
        .check(&[doc(c.clone(), reordered, Some(reply_v1()))])
        .await
        .unwrap();
    assert_eq!(same.results[0].verdict, Verdict::Compatible);
    // The response line too, and a recorded payload v1 in a new contract (1,2) with other
    // content is content-changed.
    let changed = store
        .check(&[doc(
            command("orders.PlaceOrder", 1, 2),
            order_v2_additive(),
            Some(reply_v1()),
        )])
        .await
        .unwrap();
    assert_eq!(changed.results[0].verdict, Verdict::ContentChanged);
    // Recording another content keeps the first one on the line.
    store
        .record(record(
            "hub-a",
            vec![doc(c.clone(), order_v2_additive(), Some(reply_v1()))],
        ))
        .await
        .unwrap();
    let kept: serde_json::Value = sqlx::query_scalar(
        "SELECT schema FROM catalog_documents WHERE role = 'payload' AND version = 1",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert_eq!(kept, order_v1());
}

#[tokio::test]
async fn check_unchanged_document_in_new_contract_is_not_rechecked() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    // Payload v1 and v2 recorded where v2 broke v1 (recorded under policy NONE, say).
    store
        .record(record(
            "hub-a",
            vec![
                doc(
                    command("orders.PlaceOrder", 1, 1),
                    order_v1(),
                    Some(reply_v1()),
                ),
                doc(
                    command("orders.PlaceOrder", 2, 1),
                    order_v2_breaking(),
                    Some(reply_v1()),
                ),
            ],
        ))
        .await
        .unwrap();
    // A new contract (2,2): payload v2 is unchanged, so it is not compared with v1 again; the
    // new response v2 is additive.
    let reply_v2 = object(
        json!({"accepted": {"type": "boolean"}, "id": {"type": "string"}}),
        &["accepted", "id"],
    );
    let answer = store
        .check(&[doc(
            command("orders.PlaceOrder", 2, 2),
            order_v2_breaking(),
            Some(reply_v2),
        )])
        .await
        .unwrap();
    let r = &answer.results[0];
    assert_eq!(r.verdict, Verdict::Compatible, "{r:?}");
    assert!(r.reasons.is_empty(), "{r:?}");
}

#[tokio::test]
async fn check_retired_contract_answers_retired() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 1, 1);
    store
        .record(record(
            "hub-a",
            vec![doc(c.clone(), order_v1(), Some(reply_v1()))],
        ))
        .await
        .unwrap();
    let check = || async {
        store
            .check(&[doc(c.clone(), order_v1(), Some(reply_v1()))])
            .await
            .unwrap()
            .results
            .remove(0)
    };

    // Deprecated with a future date: still compatible, the lifecycle carried.
    let future = Utc::now() + Duration::days(30);
    store
        .deprecate(Deprecate {
            contract: c.clone(),
            message: "use v2".into(),
            retire_at: Some(future),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    let r = check().await;
    assert_eq!(r.verdict, Verdict::Compatible);
    assert_eq!(r.lifecycle, LifecycleState::Deprecated);
    assert_eq!(r.message.as_deref(), Some("use v2"));
    assert_eq!(
        r.retire_at.map(|t| t.timestamp_millis()),
        Some(future.timestamp_millis())
    );

    // A retirement date in the past counts as retired.
    let past = Utc::now() - Duration::minutes(1);
    store
        .deprecate(Deprecate {
            contract: c.clone(),
            message: "use v2".into(),
            retire_at: Some(past),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    let r = check().await;
    assert_eq!(r.verdict, Verdict::Retired, "{r:?}");
    assert_eq!(r.lifecycle, LifecycleState::Retired);
    let lifecycle = store.lifecycle().await.unwrap();
    assert_eq!(lifecycle.entries[0].lifecycle, LifecycleState::Retired);

    // Undeprecated: active again.
    store
        .undeprecate(Undeprecate {
            contract: c.clone(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    assert_eq!(check().await.lifecycle, LifecycleState::Active);
    assert!(store.lifecycle().await.unwrap().entries.is_empty());

    // Explicitly retired: retired, and retired wins over a content change.
    store
        .retire(Retire {
            contract: c.clone(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    let r = check().await;
    assert_eq!(r.verdict, Verdict::Retired);
    let changed = store
        .check(&[doc(c.clone(), order_v2_additive(), Some(reply_v1()))])
        .await
        .unwrap();
    assert_eq!(changed.results[0].verdict, Verdict::Retired);
    assert!(
        changed.results[0]
            .reasons
            .iter()
            .any(|x| x.contains("recorded with other content")),
        "the other line's reasons are kept: {changed:?}"
    );
    // Another contract of the type is not retired.
    let other = store
        .check(&[doc(
            command("orders.PlaceOrder", 2, 1),
            order_v2_additive(),
            Some(reply_v1()),
        )])
        .await
        .unwrap();
    assert_eq!(other.results[0].verdict, Verdict::Compatible);
}

#[tokio::test]
async fn concurrent_records_are_idempotent() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let contracts = vec![
        doc(
            command("orders.PlaceOrder", 1, 1),
            order_v1(),
            Some(reply_v1()),
        ),
        doc(command("orders.Cancel", 1, 1), order_v1(), Some(reply_v1())),
    ];
    for round in 0..5 {
        let tasks: Vec<_> = ["hub-a", "hub-b", "hub-c", "hub-d"]
            .into_iter()
            .map(|hub| {
                let store = store.clone();
                let mut r = record(hub, contracts.clone());
                if hub != "hub-a" {
                    r.contracts.reverse();
                }
                r.at = at("2026-12-01T10:00:00Z") + Duration::seconds(round);
                tokio::spawn(async move { store.record(r).await })
            })
            .collect();
        for t in tasks {
            t.await.unwrap().expect("every concurrent record succeeds");
        }
    }
    let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog_versions")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(versions, 2, "one version row per contract");
    let documents: i64 = sqlx::query_scalar("SELECT count(*) FROM catalog_documents")
        .fetch_one(store.pool())
        .await
        .unwrap();
    assert_eq!(documents, 4);
    let audit = store.audit(Audit::default()).await.unwrap();
    let registered: Vec<_> = audit
        .entries
        .iter()
        .filter(|e| e.action == "registered")
        .collect();
    assert_eq!(
        registered.len(),
        2,
        "one registered entry per contract and instance: {registered:?}"
    );
    // Another instance of the same contract is another registration.
    let mut second = record("hub-b", contracts[..1].to_vec());
    second.contracts[0].instance = "orders-2".into();
    store.record(second).await.unwrap();
    let audit = store.audit(Audit::default()).await.unwrap();
    assert_eq!(
        audit
            .entries
            .iter()
            .filter(|e| e.action == "registered")
            .count(),
        3
    );
    let newest = &audit.entries[0];
    assert_eq!(newest.hub_id.as_deref(), Some("hub-b"));
    assert_eq!(newest.actor, None);
    assert_eq!(newest.subject, json!(command("orders.PlaceOrder", 1, 1)));
    assert_eq!(newest.detail["instance"], "orders-2");
    assert_eq!(newest.detail["verdict"], "new");
    let last_seen: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT max(last_seen) FROM catalog_versions")
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(last_seen, at("2026-12-01T10:00:04Z"));
}

#[tokio::test]
async fn admin_commands_require_actor() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 1, 1);
    for actor in [None, Some(String::new()), Some("  ".to_string())] {
        let errors = [
            store
                .set_policy(SetPolicy {
                    type_name: "orders.PlaceOrder".into(),
                    policy: "FULL".into(),
                    actor: actor.clone(),
                    hub_id: None,
                })
                .await,
            store
                .deprecate(Deprecate {
                    contract: c.clone(),
                    message: "m".into(),
                    retire_at: None,
                    actor: actor.clone(),
                    hub_id: None,
                })
                .await,
            store
                .undeprecate(Undeprecate {
                    contract: c.clone(),
                    actor: actor.clone(),
                    hub_id: None,
                })
                .await,
            store
                .retire(Retire {
                    contract: c.clone(),
                    actor: actor.clone(),
                    hub_id: None,
                })
                .await,
        ];
        for e in errors {
            match e {
                Err(StoreError::Invalid(m)) => assert!(m.contains("actor"), "{m}"),
                other => panic!("expected a refusal naming the actor, got {other:?}"),
            }
        }
    }
    // Nothing was written.
    assert!(
        store
            .audit(Audit::default())
            .await
            .unwrap()
            .entries
            .is_empty()
    );
    assert!(store.lifecycle().await.unwrap().entries.is_empty());
    // An unknown policy is refused too.
    let err = store
        .set_policy(SetPolicy {
            type_name: "orders.PlaceOrder".into(),
            policy: "SIDEWAYS".into(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Invalid(ref m) if m.contains("BACKWARD")),
        "{err:?}"
    );
}

#[tokio::test]
async fn audit_lists_policy_deprecation_retirement_with_actor() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 1, 1);
    store
        .set_policy(SetPolicy {
            type_name: "orders.PlaceOrder".into(),
            policy: "FULL".into(),
            actor: Some("ops-team".into()),
            hub_id: Some("hub-a".into()),
        })
        .await
        .unwrap();
    store
        .deprecate(Deprecate {
            contract: c.clone(),
            message: "use v2".into(),
            retire_at: None,
            actor: Some("jwt:alice".into()),
            hub_id: Some("hub-b".into()),
        })
        .await
        .unwrap();
    store
        .retire(Retire {
            contract: c.clone(),
            actor: Some("write-token".into()),
            hub_id: Some("hub-a".into()),
        })
        .await
        .unwrap();
    store
        .set_policy(SetPolicy {
            type_name: "billing.Charge".into(),
            policy: "NONE".into(),
            actor: Some("ops-team".into()),
            hub_id: None,
        })
        .await
        .unwrap();

    let all = store
        .audit(Audit {
            type_name: Some("orders.PlaceOrder".into()),
            ..Audit::default()
        })
        .await
        .unwrap();
    let rows: Vec<(&str, Option<&str>, Option<&str>)> = all
        .entries
        .iter()
        .map(|e| (e.action.as_str(), e.actor.as_deref(), e.hub_id.as_deref()))
        .collect();
    assert_eq!(
        rows,
        [
            ("retired", Some("write-token"), Some("hub-a")),
            ("deprecated", Some("jwt:alice"), Some("hub-b")),
            ("policy-set", Some("ops-team"), Some("hub-a")),
        ]
    );
    assert_eq!(all.entries[0].subject, json!(c));
    assert_eq!(all.entries[0].detail["previous"], "deprecated");
    assert_eq!(all.entries[1].detail["message"], "use v2");
    assert_eq!(all.entries[1].detail["previous"], "active");
    assert_eq!(all.entries[2].subject, json!({"type": "orders.PlaceOrder"}));
    assert_eq!(all.entries[2].detail["policy"], "FULL");
    assert_eq!(all.entries[2].detail["previous"], "BACKWARD");

    // Pages, newest first.
    let first = store
        .audit(Audit {
            limit: Some(3),
            ..Audit::default()
        })
        .await
        .unwrap();
    assert_eq!(first.entries[0].action, "policy-set");
    assert_eq!(first.entries[0].subject, json!({"type": "billing.Charge"}));
    let rest = store
        .audit(Audit {
            limit: Some(3),
            before: first.next,
            ..Audit::default()
        })
        .await
        .unwrap();
    assert_eq!(rest.entries.len(), 1);
    assert_eq!(rest.entries[0].action, "policy-set");
    assert_eq!(rest.next, None);

    // The lifecycle answer carries the policies and the retired contract (its message kept).
    let lifecycle = store.lifecycle().await.unwrap();
    assert_eq!(lifecycle.entries.len(), 1);
    assert_eq!(lifecycle.entries[0].lifecycle, LifecycleState::Retired);
    assert_eq!(lifecycle.entries[0].message.as_deref(), Some("use v2"));
    assert!(lifecycle.entries[0].retire_at.is_some());
    let policies: Vec<(&str, &str)> = lifecycle
        .policies
        .iter()
        .map(|p| (p.type_name.as_str(), p.policy.as_str()))
        .collect();
    assert_eq!(
        policies,
        [("billing.Charge", "NONE"), ("orders.PlaceOrder", "FULL")]
    );
}

#[tokio::test]
async fn audit_purge_removes_only_older_entries() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let mut old = record(
        "hub-a",
        vec![doc(
            command("orders.PlaceOrder", 1, 1),
            order_v1(),
            Some(reply_v1()),
        )],
    );
    old.at = at("2025-01-01T00:00:00Z");
    store.record(old).await.unwrap();
    let mut recent = record(
        "hub-a",
        vec![doc(
            command("orders.Cancel", 1, 1),
            order_v1(),
            Some(reply_v1()),
        )],
    );
    recent.at = at("2026-12-01T00:00:00Z");
    store.record(recent).await.unwrap();
    store
        .set_policy(SetPolicy {
            type_name: "orders.PlaceOrder".into(),
            policy: "FULL".into(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();

    let deleted = store.purge_audit(at("2026-01-01T00:00:00Z")).await.unwrap();
    assert_eq!(deleted, 1);
    let left: Vec<String> = store
        .audit(Audit::default())
        .await
        .unwrap()
        .entries
        .into_iter()
        .map(|e| format!("{} {}", e.action, e.subject["type"].as_str().unwrap()))
        .collect();
    assert_eq!(
        left,
        ["policy-set orders.PlaceOrder", "registered orders.Cancel"]
    );
    // The versions themselves are never purged.
    assert_eq!(
        store
            .history(History::default())
            .await
            .unwrap()
            .versions
            .len(),
        2
    );
    assert_eq!(
        store.purge_audit(at("2026-01-01T00:00:00Z")).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn override_documents_are_read_as_standard_json_schema() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    // A checked-in v1 that declares `id` without additionalProperties: it may write anything.
    let mut v1 = doc(
        command("orders.PlaceOrder", 1, 1),
        order_v1(),
        Some(reply_v1()),
    );
    v1.schema_override = true;
    store.record(record("hub-a", vec![v1])).await.unwrap();
    let flag: bool = sqlx::query_scalar(
        "SELECT schema_override FROM catalog_documents WHERE role = 'payload' AND version = 1",
    )
    .fetch_one(store.pool())
    .await
    .unwrap();
    assert!(flag);
    // A v2 that adds an optional integer `total`: compatible with a generated v1 (it wrote only
    // `id`), not provably with an override v1 (it may have written a `total` of any type).
    let v2_schema = object(
        json!({"id": {"type": "string"}, "total": {"type": "integer"}}),
        &["id"],
    );
    let answer = store
        .check(&[doc(
            command("orders.PlaceOrder", 2, 1),
            v2_schema.clone(),
            Some(reply_v1()),
        )])
        .await
        .unwrap();
    assert_eq!(
        answer.results[0].verdict,
        Verdict::Incompatible,
        "{answer:?}"
    );
    store
        .record(record(
            "hub-a",
            vec![doc(
                command("billing.Charge", 1, 1),
                order_v1(),
                Some(reply_v1()),
            )],
        ))
        .await
        .unwrap();
    let generated = store
        .check(&[doc(
            command("billing.Charge", 2, 1),
            v2_schema,
            Some(reply_v1()),
        )])
        .await
        .unwrap();
    assert_eq!(
        generated.results[0].verdict,
        Verdict::Compatible,
        "{generated:?}"
    );
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let too_many = (0..257)
        .map(|v| {
            doc(
                command("orders.PlaceOrder", v + 1, 1),
                order_v1(),
                Some(reply_v1()),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(store.check(&too_many).await, Err(StoreError::Invalid(m)) if m.contains("256"))
    );
    let no_response = doc(command("orders.PlaceOrder", 1, 1), order_v1(), None);
    assert!(matches!(
        store.check(&[no_response]).await,
        Err(StoreError::Invalid(m)) if m.contains("responseSchema")
    ));
    let zero = doc(
        command("orders.PlaceOrder", 0, 1),
        order_v1(),
        Some(reply_v1()),
    );
    assert!(matches!(
        store.check(&[zero]).await,
        Err(StoreError::Invalid(_))
    ));
    let mut event = doc(command("orders.OrderPlaced", 1, 1), order_v1(), None);
    event.contract.kind = Kind::Event;
    assert!(matches!(
        store.check(&[event]).await,
        Err(StoreError::Invalid(m)) if m.contains("responseVersion is 0")
    ));
    let mut no_hub = record("", vec![]);
    no_hub.hub_id = " ".into();
    assert!(matches!(
        store.record(no_hub).await,
        Err(StoreError::Invalid(_))
    ));
    let mut mismatched = record(
        "hub-a",
        vec![doc(
            command("orders.PlaceOrder", 1, 1),
            order_v1(),
            Some(reply_v1()),
        )],
    );
    mismatched.verdicts.push(Verdict::New);
    assert!(matches!(
        store.record(mismatched).await,
        Err(StoreError::Invalid(_))
    ));
}

#[tokio::test]
async fn deprecate_refuses_a_retired_contract() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 1, 1);
    let deprecate = |retire_at| Deprecate {
        contract: c.clone(),
        message: "use v2".into(),
        retire_at,
        actor: Some("ops".into()),
        hub_id: None,
    };
    // Explicitly retired, and deprecated with a date that has passed: both are retired.
    store
        .retire(Retire {
            contract: c.clone(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    let err = store.deprecate(deprecate(None)).await.unwrap_err();
    assert_eq!(
        err,
        StoreError::Invalid(format!("{c}: contract is retired; undeprecate it first"))
    );
    assert_eq!(
        store.lifecycle().await.unwrap().entries[0].lifecycle,
        LifecycleState::Retired,
        "still retired"
    );
    let audited = store.audit(Audit::default()).await.unwrap().entries.len();
    assert_eq!(audited, 1, "the refusal is not audited");

    store
        .undeprecate(Undeprecate {
            contract: c.clone(),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    store
        .deprecate(deprecate(Some(Utc::now() - Duration::minutes(1))))
        .await
        .unwrap();
    assert!(matches!(
        store.deprecate(deprecate(None)).await,
        Err(StoreError::Invalid(m)) if m.contains("undeprecate it first")
    ));
    // A future date is not retired yet: deprecating again (another message, date) is allowed.
    let other = command("orders.PlaceOrder", 2, 1);
    for _ in 0..2 {
        store
            .deprecate(Deprecate {
                contract: other.clone(),
                ..deprecate(Some(Utc::now() + Duration::days(1)))
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn concurrent_admin_commands_audit_each_others_state() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    for round in 0..10 {
        let c = command("orders.PlaceOrder", round + 1, 1);
        let deprecate = {
            let (store, c) = (store.clone(), c.clone());
            tokio::spawn(async move {
                store
                    .deprecate(Deprecate {
                        contract: c,
                        message: "use v2".into(),
                        retire_at: None,
                        actor: Some("alice".into()),
                        hub_id: None,
                    })
                    .await
            })
        };
        let retire = {
            let (store, c) = (store.clone(), c.clone());
            tokio::spawn(async move {
                store
                    .retire(Retire {
                        contract: c,
                        actor: Some("bob".into()),
                        hub_id: None,
                    })
                    .await
            })
        };
        let (d, r) = (deprecate.await.unwrap(), retire.await.unwrap());
        r.expect("the retirement always succeeds");
        let entries = store.audit(Audit::default()).await.unwrap().entries;
        let mine: Vec<&snodra_catalog::messages::AuditEntry> =
            entries.iter().filter(|e| e.subject == json!(c)).collect();
        match d {
            // Deprecated first, then retired: the retirement names the deprecation.
            Ok(()) => {
                assert_eq!(mine.len(), 2, "round {round}: {mine:?}");
                assert_eq!(mine[0].action, "retired");
                assert_eq!(mine[0].detail["previous"], "deprecated", "round {round}");
                assert_eq!(mine[1].detail["previous"], "active", "round {round}");
            }
            // Retired first: the deprecation saw it and was refused.
            Err(StoreError::Invalid(m)) => {
                assert!(m.contains("retired"), "{m}");
                assert_eq!(mine.len(), 1, "round {round}: {mine:?}");
                assert_eq!(mine[0].detail["previous"], "active");
            }
            Err(e) => panic!("round {round}: {e:?}"),
        }
    }
}

/// A record of `contracts` the hub accepted with `verdict` for each (`None`: unchecked).
fn judged(
    hub: &str,
    contracts: Vec<snodra_catalog::messages::ContractDoc>,
    verdict: Option<Verdict>,
) -> snodra_catalog::messages::Record {
    let mut r = record(hub, contracts);
    match verdict {
        Some(v) => r.verdicts = r.contracts.iter().map(|_| v).collect(),
        None => {
            r.verdicts.clear();
            r.unchecked = true;
        }
    }
    r
}

#[tokio::test]
async fn a_breaking_version_accepted_unchecked_answers_its_verdict_until_accepted() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Refuse).await;
    let v1 = doc(
        command("orders.PlaceOrder", 1, 1),
        order_v1(),
        Some(reply_v1()),
    );
    let v2 = doc(
        command("orders.PlaceOrder", 2, 1),
        order_v2_breaking(),
        Some(reply_v1()),
    );
    store
        .record(judged("hub-a", vec![v1], Some(Verdict::New)))
        .await
        .unwrap();
    // v2 registered while the add-on was away: recorded unchecked.
    store
        .record(judged("hub-a", vec![v2.clone()], None))
        .await
        .unwrap();
    // A check of the same v2 compares it with v1 now: still incompatible, not compatible.
    let unchecked = store.check(std::slice::from_ref(&v2)).await.unwrap();
    assert_eq!(
        unchecked.results[0].verdict,
        Verdict::Incompatible,
        "{unchecked:?}"
    );
    // The late check found it incompatible: the hub records the verdict.
    let mut late = judged("hub-a", vec![v2.clone()], Some(Verdict::Incompatible));
    late.reasons = vec![vec![
        "payload v2: /properties/total: required by the reader, absent from the writer".into(),
    ]];
    store.record(late).await.unwrap();
    // A new pod with the same v2 under refuse: still incompatible, with the stored reasons.
    let again = store.check(std::slice::from_ref(&v2)).await.unwrap();
    let r = &again.results[0];
    assert_eq!(r.verdict, Verdict::Incompatible, "{r:?}");
    assert!(
        r.reasons.iter().any(|x| x.contains("/properties/total")),
        "{r:?}"
    );
    assert!(
        r.reasons.iter().any(|x| x.contains("not accepted yet")),
        "{r:?}"
    );
    // A later record with a better verdict never downgrades it.
    store
        .record(judged("hub-b", vec![v2.clone()], Some(Verdict::Compatible)))
        .await
        .unwrap();
    assert_eq!(
        store
            .check(std::slice::from_ref(&v2))
            .await
            .unwrap()
            .results[0]
            .verdict,
        Verdict::Incompatible
    );
    // Accept needs an actor and a recorded contract.
    let refused = store
        .accept(snodra_catalog::messages::Accept {
            contract: v2.contract.clone(),
            actor: None,
            hub_id: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(refused, StoreError::Invalid(_)));
    let unknown = store
        .accept(snodra_catalog::messages::Accept {
            contract: command("orders.PlaceOrder", 9, 1),
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(unknown, StoreError::Invalid(_)), "{unknown:?}");
    store
        .accept(snodra_catalog::messages::Accept {
            contract: v2.contract.clone(),
            actor: Some("ops".into()),
            hub_id: Some("hub-a".into()),
        })
        .await
        .unwrap();
    let accepted = store.check(std::slice::from_ref(&v2)).await.unwrap();
    assert_eq!(
        accepted.results[0].verdict,
        Verdict::Compatible,
        "{accepted:?}"
    );
    let audit = store.audit(Audit::default()).await.unwrap();
    let entry = &audit.entries[0];
    assert_eq!(entry.action, "accepted");
    assert_eq!(entry.actor.as_deref(), Some("ops"));
    assert_eq!(entry.subject, json!(v2.contract));
    assert_eq!(entry.detail["documents"][0]["verdict"], "incompatible");
}

#[tokio::test]
async fn a_late_verdict_on_one_line_stays_on_that_line() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Refuse).await;
    let v1 = doc(
        command("orders.PlaceOrder", 1, 1),
        order_v1(),
        Some(reply_v1()),
    );
    store
        .record(judged("hub-a", vec![v1], Some(Verdict::New)))
        .await
        .unwrap();
    let v2 = doc(
        command("orders.PlaceOrder", 2, 1),
        order_v2_breaking(),
        Some(reply_v1()),
    );
    let mut r = judged("hub-a", vec![v2], Some(Verdict::Incompatible));
    r.reasons = vec![vec!["payload v2: /properties/total: required".into()]];
    store.record(r).await.unwrap();
    // The response v1 the breaking contract shares is not held against another contract.
    let other = doc(
        command("orders.PlaceOrder", 1, 1),
        order_v1(),
        Some(reply_v1()),
    );
    assert_eq!(
        store.check(&[other]).await.unwrap().results[0].verdict,
        Verdict::Compatible
    );
    let history = store.history(History::default()).await.unwrap();
    let v2 = history
        .versions
        .iter()
        .find(|v| v.contract.payload_version == 2)
        .unwrap();
    assert_eq!(v2.pending.as_deref(), Some("incompatible"));
    let v1 = history
        .versions
        .iter()
        .find(|v| v.contract.payload_version == 1)
        .unwrap();
    assert_eq!(v1.pending, None);
}

#[tokio::test]
async fn two_hubs_recording_different_documents_for_one_version_are_a_conflict() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 2, 1);
    let first = doc(c.clone(), order_v2_additive(), Some(reply_v1()));
    let second = doc(c.clone(), order_v2_breaking(), Some(reply_v1()));
    let answer = store
        .record(judged("hub-a", vec![first.clone()], Some(Verdict::New)))
        .await
        .unwrap();
    assert!(answer.conflicts.is_empty());
    let answer = store
        .record(judged("hub-b", vec![second.clone()], Some(Verdict::New)))
        .await
        .unwrap();
    assert_eq!(answer.conflicts.len(), 1, "{answer:?}");
    let conflict = &answer.conflicts[0];
    assert_eq!((conflict.role.as_str(), conflict.version), ("payload", 2));
    assert_eq!(conflict.recorded_hash, schema_hash(&order_v2_additive()));
    assert_eq!(conflict.hash, schema_hash(&order_v2_breaking()));
    // Audited once, with both hashes, however often it is recorded again.
    store
        .record(judged("hub-b", vec![second.clone()], Some(Verdict::New)))
        .await
        .unwrap();
    let audit = store.audit(Audit::default()).await.unwrap();
    let changed: Vec<_> = audit
        .entries
        .iter()
        .filter(|e| e.action == "content-changed")
        .collect();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert_eq!(changed[0].hub_id.as_deref(), Some("hub-b"));
    assert_eq!(
        changed[0].detail["recordedHash"],
        schema_hash(&order_v2_additive())
    );
    assert_eq!(changed[0].detail["hash"], schema_hash(&order_v2_breaking()));
    // Either content now answers content-changed; History shows the conflict.
    for d in [&first, &second] {
        let r = store.check(std::slice::from_ref(d)).await.unwrap();
        assert_eq!(r.results[0].verdict, Verdict::ContentChanged, "{r:?}");
    }
    let history = store.history(History::default()).await.unwrap();
    assert!(history.versions[0].conflicted);
    // Accepted: both contents answer compatible.
    store
        .accept(snodra_catalog::messages::Accept {
            contract: c,
            actor: Some("ops".into()),
            hub_id: None,
        })
        .await
        .unwrap();
    for d in [&first, &second] {
        let r = store.check(std::slice::from_ref(d)).await.unwrap();
        assert_eq!(r.results[0].verdict, Verdict::Compatible, "{r:?}");
    }
    assert!(!store.history(History::default()).await.unwrap().versions[0].conflicted);
}

#[tokio::test]
async fn a_stable_instance_registering_other_documents_is_audited_again() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let c = command("orders.PlaceOrder", 2, 1);
    store
        .record(judged(
            "hub-a",
            vec![doc(
                command("orders.PlaceOrder", 1, 1),
                order_v1(),
                Some(reply_v1()),
            )],
            Some(Verdict::New),
        ))
        .await
        .unwrap();
    store
        .record(judged(
            "hub-a",
            vec![doc(c.clone(), order_v2_additive(), Some(reply_v1()))],
            Some(Verdict::Compatible),
        ))
        .await
        .unwrap();
    // The same instance id comes back with a breaking v2, warned.
    store
        .record(judged(
            "hub-a",
            vec![doc(c.clone(), order_v2_breaking(), Some(reply_v1()))],
            Some(Verdict::ContentChanged),
        ))
        .await
        .unwrap();
    // The same again: no new entry.
    store
        .record(judged(
            "hub-b",
            vec![doc(c.clone(), order_v2_breaking(), Some(reply_v1()))],
            Some(Verdict::ContentChanged),
        ))
        .await
        .unwrap();
    let audit = store.audit(Audit::default()).await.unwrap();
    let registered: Vec<_> = audit
        .entries
        .iter()
        .filter(|e| e.action == "registered" && e.subject == json!(c))
        .collect();
    assert_eq!(registered.len(), 2, "{registered:?}");
    assert_eq!(registered[0].detail["verdict"], "content-changed");
}

#[tokio::test]
async fn oversize_and_deep_schemas_are_refused() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let big = object(
        json!({"id": {"type": "string", "description": "x".repeat(70 * 1024)}}),
        &["id"],
    );
    let err = store
        .check(&[doc(
            command("orders.PlaceOrder", 1, 1),
            big,
            Some(reply_v1()),
        )])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, StoreError::Invalid(m) if m.contains("65536 bytes")),
        "{err:?}"
    );
    let mut deep = json!({"type": "string"});
    for _ in 0..120 {
        deep = json!({"type": "object", "properties": {"a": deep}});
    }
    let err = store
        .check(&[doc(
            command("orders.PlaceOrder", 1, 1),
            order_v1(),
            Some(deep),
        )])
        .await
        .unwrap_err();
    assert!(
        matches!(&err, StoreError::Invalid(m) if m.contains("100 levels")),
        "{err:?}"
    );
}

#[tokio::test]
async fn the_lifecycle_answer_is_capped() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    sqlx::query(
        "INSERT INTO catalog_lifecycle (type, kind, payload_version, response_version, state, updated_at) \
         SELECT 't' || n, 'event', 1, 0, 'deprecated', now() FROM generate_series(1, 50001) AS n",
    )
    .execute(store.pool())
    .await
    .unwrap();
    let answer = store.lifecycle().await.unwrap();
    assert!(answer.truncated);
    assert_eq!(answer.entries.len(), 50_000);
}
