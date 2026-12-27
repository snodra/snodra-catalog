//! End to end on Docker: a hub container (the hub's image, `SNODRA_SERVER_IMAGE`, named in full,
//! for example `snodra/snodra-server:0.12.0`; nothing is tagged locally), PostgreSQL 18 in a
//! container, the add-on in process on them, and the `snodra-catalog check` binary run against the
//! hub as a CI step runs it. The hub must be one that calls the add-on: v1 is recorded the way a
//! deployment records it, by a service registering the contract (the hub checks it and sends
//! `snodra.catalog.Record`; it refuses a `Record` from any client).

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use common::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use snodra_catalog::messages::{Enforcement, History, Kind};
use snodra_catalog::{SERVICE, handlers};
use snodra_messaging::{Command, Config, SnodraMessaging, message_type};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

const GRPC: u16 = 7000;

/// `orders.PlaceOrder` v1 as a service declares it, with the schemas the library generates (a
/// generated writer is closed: the additive v2 below is compatible with it).
#[derive(Debug, Serialize, Deserialize, snodra_messaging::MessageSchema)]
struct PlaceOrder {
    id: String,
}
message_type!(PlaceOrder, "orders.PlaceOrder");
#[derive(Debug, Serialize, Deserialize, snodra_messaging::MessageSchema)]
struct Accepted {
    accepted: bool,
}
impl Command for PlaceOrder {
    type Reply = Accepted;
}

/// The server image the tests run: `SNODRA_SERVER_IMAGE`, default `snodra-server:dev` (a
/// developer's own build).
fn image() -> String {
    std::env::var("SNODRA_SERVER_IMAGE").unwrap_or_else(|_| "snodra-server:dev".into())
}

async fn hub() -> (String, ContainerAsync<GenericImage>) {
    let image = image();
    let (name, tag) = image.split_once(':').unwrap_or((&image, "latest"));
    let container = GenericImage::new(name, tag)
        .with_exposed_port(GRPC.tcp())
        .with_wait_for(WaitFor::message_on_stdout("hub listening"))
        .with_env_var("SNODRA_SERVER_OTLP_ENDPOINT", "")
        .start()
        .await
        .expect("hub container (SNODRA_SERVER_IMAGE)");
    let port = container.get_host_port_ipv4(GRPC.tcp()).await.unwrap();
    (format!("127.0.0.1:{port}"), container)
}

fn write(dir: &Path, name: &str, schema: &Value) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, serde_json::to_vec_pretty(schema).unwrap()).unwrap();
    path
}

/// Runs `snodra-catalog check <args>` with a clean hub environment.
async fn check(args: Vec<String>) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_snodra-catalog"))
        .arg("check")
        .args(args)
        .env_remove("SNODRA_SERVER_ADDRESS")
        .env_remove("SNODRA_SERVER_TOKEN")
        .env_remove("SNODRA_SERVER_TOKEN_FILE")
        .env_remove("SNODRA_SERVICE_NAME")
        .output()
        .await
        .expect("the binary runs")
}

fn command_args(hub: &str, payload_version: u32, schema: &Path, reply: &Path) -> Vec<String> {
    [
        "--hub",
        hub,
        "--type",
        "orders.PlaceOrder",
        "--kind",
        "command",
        "--payload-version",
        &payload_version.to_string(),
        "--schema",
        schema.to_str().unwrap(),
        "--response-version",
        "1",
        "--response-schema",
        reply.to_str().unwrap(),
    ]
    .map(String::from)
    .to_vec()
}

fn text(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[tokio::test]
async fn check_command_exits_by_verdict() {
    let db = db().await;
    let store = store_on(&db, Enforcement::Warn).await;
    let (hub, _hub_container) = hub().await;

    let addon = handlers(
        SnodraMessaging::builder(Config::new(SERVICE, &hub))
            .await
            .unwrap(),
        store.clone(),
    )
    .start()
    .await
    .unwrap();
    assert!(
        addon
            .await_registered(Duration::from_secs(20))
            .await
            .unwrap(),
        "the add-on registers on the hub"
    );

    // v1 is recorded as a deployment records it: a service registers it, the hub checks it with
    // the add-on and records it.
    let recorder = SnodraMessaging::builder(Config::new("orders-service", &hub))
        .await
        .unwrap()
        .command_handler(|_: PlaceOrder, _| async { Ok(Accepted { accepted: true }) })
        .start()
        .await
        .unwrap();
    assert!(
        recorder
            .await_registered(Duration::from_secs(20))
            .await
            .unwrap(),
        "orders-service registers v1"
    );
    let mut recorded_reply = None;
    for _ in 0..200 {
        let history = store
            .history(History {
                type_name: Some("orders.PlaceOrder".into()),
                ..History::default()
            })
            .await
            .unwrap();
        if let Some(v1) = history.versions.iter().find(|v| {
            v.contract == command("orders.PlaceOrder", 1, 1) && v.contract.kind == Kind::Command
        }) {
            assert_eq!(v1.payload_schema["properties"]["id"]["type"], "string");
            assert_eq!(
                v1.response_schema.as_ref().unwrap()["properties"]["accepted"]["type"],
                "boolean"
            );
            assert_eq!(v1.services, ["orders-service"]);
            recorded_reply = v1.response_schema.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The CI files below keep the recorded response document (response v1 is unchanged).
    let recorded_reply = recorded_reply.expect("the hub records v1 through the add-on");

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "check-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let reply = write(&dir, "reply.json", &recorded_reply);
    let breaking = write(&dir, "breaking.json", &order_v2_breaking());
    let additive = write(&dir, "additive.json", &order_v2_additive());
    // A `$ref` the checker does not follow: cannot prove either way.
    let unprovable = write(
        &dir,
        "unprovable.json",
        &serde_json::json!({
            "type": "object",
            "properties": {"id": {"type": "string"}, "note": {"$ref": "#/$defs/note"}},
            "required": ["id"],
            "$defs": {"note": {"type": "string"}},
        }),
    );

    let out = check(command_args(&hub, 2, &breaking, &reply)).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("incompatible: command orders.PlaceOrder v2/1 (policy BACKWARD"),
        "{}",
        text(&out)
    );
    assert!(stdout.lines().count() >= 2, "a reason line: {}", text(&out));

    let out = check(command_args(&hub, 2, &additive, &reply)).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("compatible: command orders.PlaceOrder"),
        "{}",
        text(&out)
    );

    // cannot-prove passes, unless --strict.
    let out = check(command_args(&hub, 2, &unprovable, &reply)).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("cannot-prove: command orders.PlaceOrder"),
        "{}",
        text(&out)
    );
    let mut strict = command_args(&hub, 2, &unprovable, &reply);
    strict.push("--strict".into());
    let out = check(strict).await;
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("cannot-prove: "),
        "{}",
        text(&out)
    );

    // A type never recorded is new.
    let mut new_type = command_args(&hub, 1, &additive, &reply);
    new_type[3] = "orders.CancelOrder".into();
    let out = check(new_type).await;
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("new: "),
        "{}",
        text(&out)
    );

    // Nothing answers at this address: a connection error.
    let out = check(command_args("127.0.0.1:1", 2, &additive, &reply)).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(!String::from_utf8_lossy(&out.stderr).is_empty());

    // A missing file is an error, not a verdict.
    let out = check(command_args(&hub, 2, &dir.join("missing.json"), &reply)).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));

    // Without the add-on, the hub has nobody to ask: an error, not a pass.
    addon.shutdown().await;
    let out = check(command_args(&hub, 2, &additive, &reply)).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));

    recorder.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn check_usage_errors_exit_2() {
    let out = check(Vec::new()).await;
    assert_eq!(out.status.code(), Some(2), "{}", text(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
}
