//! End to end on Docker: a hub container (the hub's image, `SNODRA_SERVER_IMAGE`, named in full,
//! for example `snodra/snodra-server:0.11.1`; nothing is tagged locally), PostgreSQL 18 in a
//! container, the add-on in process on them, and the `snodra-catalog check` binary run against the
//! hub as a CI step runs it.
//!
//! TODO(phase D, the hub's Task 4): from the hub release that calls the add-on, the hub reserves
//! `snodra.catalog.*` and refuses a `snodra.catalog.Record` from any other service. v1 must then be
//! recorded by registering a test service carrying the v1 contract (the hub checks and records it),
//! not by sending `Record` from the test client as below.

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use common::*;
use serde_json::Value;
use snodra_catalog::messages::Enforcement;
use snodra_catalog::{SERVICE, handlers};
use snodra_messaging::{Config, SendOptions, SnodraMessaging};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

const GRPC: u16 = 7000;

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
        store,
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

    // v1 recorded as a hub records it (see the TODO above).
    let recorder = SnodraMessaging::builder(Config::new("orders-service", &hub))
        .await
        .unwrap()
        .start()
        .await
        .unwrap();
    assert!(recorder.await_hub(Duration::from_secs(20)).await);
    let v1 = doc(
        command("orders.PlaceOrder", 1, 1),
        order_v1(),
        Some(reply_v1()),
    );
    recorder
        .commands()
        .send(&record("hub-a", vec![v1]), SendOptions::default())
        .await
        .expect("v1 is recorded");

    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "check-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let reply = write(&dir, "reply.json", &reply_v1());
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
