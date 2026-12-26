//! The handlers behind the library's in-process hub: a caller sends every reserved type through
//! the hub to the add-on, on PostgreSQL 18 in a container. Needs Docker.

mod common;

use std::time::Duration;

use common::*;
use snodra_catalog::handlers::INVALID_REQUEST_DETAILS;
use snodra_catalog::messages::{
    Audit, Check, Deprecate, Enforcement, History, Lifecycle, LifecycleState, Retire, SetPolicy,
    Undeprecate, Verdict,
};
use snodra_catalog::{SERVICE, handlers};
use snodra_messaging::testing::InProcessHub;
use snodra_messaging::{Config, MessagingError, SendOptions, SnodraMessaging};

#[tokio::test]
async fn handlers_answer_through_an_in_process_hub() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Refuse).await;
    let hub = InProcessHub::start().unwrap();
    let addon = handlers(
        SnodraMessaging::builder(Config::new(SERVICE, &hub.address()))
            .await
            .unwrap(),
        store,
    )
    .start()
    .await
    .unwrap();
    assert!(
        addon
            .await_registered(Duration::from_secs(10))
            .await
            .unwrap()
    );
    let caller = SnodraMessaging::builder(Config::new("orders-service", &hub.address()))
        .await
        .unwrap()
        .start()
        .await
        .unwrap();
    assert!(
        caller
            .await_registered(Duration::from_secs(10))
            .await
            .unwrap()
    );
    let (q, c) = (caller.queries(), caller.commands());
    let opts = SendOptions::default;

    let contract = command("orders.PlaceOrder", 1, 1);
    let v1 = doc(contract.clone(), order_v1(), Some(reply_v1()));
    let checked = q
        .send(
            &Check {
                contracts: vec![v1.clone()],
            },
            opts(),
        )
        .await
        .unwrap();
    assert_eq!(checked.enforcement, Enforcement::Refuse);
    assert_eq!(checked.results[0].verdict, Verdict::New);

    c.send(&record("hub-a", vec![v1.clone()]), opts())
        .await
        .unwrap();
    let history = q.send(&History::default(), opts()).await.unwrap();
    assert_eq!(history.versions.len(), 1);
    assert_eq!(history.versions[0].contract, contract);

    let breaking = doc(
        command("orders.PlaceOrder", 2, 1),
        order_v2_breaking(),
        Some(reply_v1()),
    );
    let checked = q
        .send(
            &Check {
                contracts: vec![breaking],
            },
            opts(),
        )
        .await
        .unwrap();
    assert_eq!(checked.results[0].verdict, Verdict::Incompatible);
    assert!(!checked.results[0].reasons.is_empty());

    c.send(
        &SetPolicy {
            type_name: "orders.PlaceOrder".into(),
            policy: "FULL".into(),
            actor: Some("ops".into()),
            hub_id: Some("hub-a".into()),
        },
        opts(),
    )
    .await
    .unwrap();
    c.send(
        &Deprecate {
            contract: contract.clone(),
            message: "use v2".into(),
            retire_at: None,
            actor: Some("ops".into()),
            hub_id: None,
        },
        opts(),
    )
    .await
    .unwrap();
    let lifecycle = q.send(&Lifecycle {}, opts()).await.unwrap();
    assert_eq!(lifecycle.entries[0].lifecycle, LifecycleState::Deprecated);
    assert_eq!(lifecycle.policies[0].policy, "FULL");
    c.send(
        &Undeprecate {
            contract: contract.clone(),
            actor: Some("ops".into()),
            hub_id: None,
        },
        opts(),
    )
    .await
    .unwrap();
    c.send(
        &Retire {
            contract: contract.clone(),
            actor: Some("ops".into()),
            hub_id: None,
        },
        opts(),
    )
    .await
    .unwrap();
    let checked = q
        .send(
            &Check {
                contracts: vec![v1],
            },
            opts(),
        )
        .await
        .unwrap();
    assert_eq!(checked.results[0].verdict, Verdict::Retired);

    let audit = q.send(&Audit::default(), opts()).await.unwrap();
    let actions: Vec<&str> = audit.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(
        actions,
        [
            "retired",
            "undeprecated",
            "deprecated",
            "policy-set",
            "registered"
        ]
    );

    // A refusal is a handler error with a short message and the INVALID_REQUEST details.
    let refused = c
        .send(
            &Retire {
                contract,
                actor: None,
                hub_id: None,
            },
            opts(),
        )
        .await
        .unwrap_err();
    match refused {
        MessagingError::RemoteHandler {
            message, details, ..
        } => {
            assert!(message.contains("actor"), "{message}");
            assert_eq!(details, INVALID_REQUEST_DETAILS);
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    let refused = q
        .send(
            &History {
                limit: Some(501),
                ..History::default()
            },
            opts(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(refused, MessagingError::RemoteHandler { ref message, ref details, .. }
            if message.contains("500") && details == INVALID_REQUEST_DETAILS),
        "{refused:?}"
    );

    caller.shutdown().await;
    addon.shutdown().await;
    hub.shutdown();
}
