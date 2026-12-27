//! `snodra-catalog export` end to end on Docker: a hub container (`SNODRA_SERVER_IMAGE`, named in
//! full, for example `snodra/snodra-server:0.15.0`; nothing is tagged locally), a service that
//! registers a command and a shared query and consumes an event, and the binary run against the
//! hub. The files and the index are compared with what the hub's `Catalog.List` and
//! `Catalog.GetEvent` answer.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use snodra_catalog::proto::catalog_client::CatalogClient;
use snodra_catalog::proto::hub_client::HubClient;
use snodra_catalog::proto::{
    ClientMessage, ContractKind, GetEventCatalogRequest, ListCatalogRequest, MessageContract,
    Register, client_message,
};
use snodra_messaging::testing::InMemoryStores;
use snodra_messaging::{Command, Config, Event, Query, SnodraMessaging, message_type};
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

const GRPC: u16 = 7000;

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

#[derive(Debug, Serialize, Deserialize, snodra_messaging::MessageSchema)]
struct FindOrders {
    customer: String,
}
message_type!(FindOrders, "orders.FindOrders", version = 2);
#[derive(Debug, Serialize, Deserialize, snodra_messaging::MessageSchema)]
struct OrderList {
    ids: Vec<String>,
}
impl Query for FindOrders {
    type Reply = OrderList;
}

#[derive(Debug, Serialize, Deserialize, snodra_messaging::MessageSchema)]
struct OrderShipped {
    id: String,
    carrier: String,
}
message_type!(OrderShipped, "shipping.OrderShipped", version = 3);
impl Event for OrderShipped {}

fn image() -> String {
    std::env::var("SNODRA_SERVER_IMAGE").unwrap_or_else(|_| "snodra-server:dev".into())
}

async fn hub(env: &[(&str, &str)]) -> (String, ContainerAsync<GenericImage>) {
    let image = image();
    let (name, tag) = image.split_once(':').unwrap_or((&image, "latest"));
    let mut request = GenericImage::new(name, tag)
        .with_exposed_port(GRPC.tcp())
        .with_wait_for(WaitFor::message_on_stdout("hub listening"))
        .with_env_var("SNODRA_SERVER_OTLP_ENDPOINT", "");
    for (key, value) in env {
        request = request.with_env_var(*key, *value);
    }
    let container = request
        .start()
        .await
        .expect("hub container (SNODRA_SERVER_IMAGE)");
    let port = container.get_host_port_ipv4(GRPC.tcp()).await.unwrap();
    (format!("127.0.0.1:{port}"), container)
}

/// The service whose contracts the export reads: a command, a shared query, an event consumer.
async fn orders_service(hub: &str) -> SnodraMessaging {
    let app = InMemoryStores::new()
        .install(
            SnodraMessaging::builder(Config::new("orders-service", hub))
                .await
                .unwrap(),
        )
        .command_handler(|_: PlaceOrder, _| async { Ok(Accepted { accepted: true }) })
        .shared_query_handler(|_: FindOrders, _| async { Ok(OrderList { ids: vec![] }) })
        .event_handler::<OrderShipped, _, _>(|_, _| async { Ok(()) })
        .start()
        .await
        .unwrap();
    assert!(
        app.await_registered(Duration::from_secs(20)).await.unwrap(),
        "orders-service registers"
    );
    app
}

fn out_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

async fn export(args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_snodra-catalog"))
        .arg("export")
        .args(args)
        .env_remove("SNODRA_SERVER_ADDRESS")
        .env_remove("SNODRA_SERVER_TOKEN")
        .env_remove("SNODRA_SERVER_TOKEN_FILE")
        .env_remove("SNODRA_SERVICE_NAME")
        .output()
        .await
        .expect("the binary runs")
}

fn text(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap_or_else(|e| panic!("{path:?}: {e}")))
        .unwrap()
}

/// The exported document without the two keys the export sets: what the hub listed.
fn without_id_and_title(mut doc: Value, type_name: &str) -> Value {
    let object = doc.as_object_mut().unwrap();
    object.remove("$id");
    if object.get("title") == Some(&Value::String(type_name.into())) {
        object.remove("title");
    }
    doc
}

fn listed(bytes: &[u8], type_name: &str) -> Value {
    without_id_and_title(serde_json::from_slice(bytes).unwrap(), type_name)
}

#[tokio::test]
async fn export_writes_the_live_catalogue() {
    let (hub, _container) = hub(&[]).await;
    let service = orders_service(&hub).await;

    let channel = tonic::transport::Endpoint::from_shared(format!("http://{hub}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut client = CatalogClient::new(channel);
    // The contracts are live once registered; the list is read as the export reads it.
    let mut list = Default::default();
    for _ in 0..100 {
        list = client
            .list(ListCatalogRequest {
                include_events: true,
            })
            .await
            .unwrap()
            .into_inner();
        if list.entries.len() >= 2 && !list.events.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let ours: Vec<_> = list
        .entries
        .iter()
        .filter(|e| e.r#type.starts_with("orders."))
        .collect();
    assert_eq!(ours.len(), 2, "{list:?}");

    let out = out_dir("export");
    let out_str = out.to_str().unwrap();
    let run = export(&["--hub", &hub, "--out", out_str, "--events"]).await;
    assert_eq!(run.status.code(), Some(0), "{}", text(&run));

    let index = read_json(&out.join("index.json"));
    let index = index.as_array().expect("index.json is an array");

    for entry in &ours {
        let kind = match entry.kind() {
            ContractKind::Command => "command",
            ContractKind::Query => "query",
            other => panic!("{other:?}"),
        };
        let (p, r) = (entry.payload_version, entry.response_version);
        let row = index
            .iter()
            .find(|row| row["type"] == entry.r#type.as_str() && row["kind"] == kind)
            .unwrap_or_else(|| panic!("{} in {index:?}", entry.r#type));
        assert_eq!(row["payloadVersion"], p);
        assert_eq!(row["responseVersion"], r);
        assert_eq!(row["shared"], entry.shared);
        assert_eq!(row["subscription"], entry.subscription);
        assert_eq!(row["override"], entry.schema_override);
        assert_eq!(row["payloadHash"], entry.payload_hash.as_str());
        assert_eq!(row["responseHash"], entry.response_hash.as_str());
        let payload_file = format!("{}/v{p}-r{r}.payload.schema.json", entry.r#type);
        let response_file = format!("{}/v{p}-r{r}.response.schema.json", entry.r#type);
        assert_eq!(
            row["files"],
            serde_json::json!([payload_file, response_file])
        );

        let payload = read_json(&out.join(&payload_file));
        assert_eq!(
            payload["$id"],
            format!("snodra:{}:{kind}:v{p}", entry.r#type)
        );
        assert!(payload["title"].is_string());
        assert_eq!(
            without_id_and_title(payload, &entry.r#type),
            listed(&entry.payload_schema, &entry.r#type)
        );
        let response = read_json(&out.join(&response_file));
        assert_eq!(
            response["$id"],
            format!("snodra:{}:{kind}:v{p}:r{r}", entry.r#type)
        );
        assert_eq!(
            without_id_and_title(response, &entry.r#type),
            listed(&entry.response_schema, &entry.r#type)
        );
    }
    let shared = index
        .iter()
        .find(|row| row["type"] == "orders.FindOrders")
        .unwrap();
    assert_eq!(shared["shared"], true);
    assert_eq!(shared["payloadVersion"], 2);

    // The event, as GetEvent answers it.
    let event = client
        .get_event(GetEventCatalogRequest {
            r#type: "shipping.OrderShipped".into(),
            payload_version: 3,
        })
        .await
        .unwrap()
        .into_inner();
    let row = index
        .iter()
        .find(|row| row["type"] == "shipping.OrderShipped")
        .unwrap();
    assert_eq!(row["kind"], "event");
    assert_eq!(row["payloadVersion"], 3);
    assert_eq!(row["responseVersion"], Value::Null);
    assert_eq!(row["payloadHash"], event.payload_hash.as_str());
    assert_eq!(row["override"], event.schema_override);
    assert_eq!(
        row["files"],
        serde_json::json!(["events/shipping.OrderShipped/v3.schema.json"])
    );
    let doc = read_json(&out.join("events/shipping.OrderShipped/v3.schema.json"));
    assert_eq!(doc["$id"], "snodra:shipping.OrderShipped:event:v3");
    assert_eq!(
        without_id_and_title(doc, "shipping.OrderShipped"),
        listed(&event.payload_schema, "shipping.OrderShipped")
    );

    // --type keeps the named types; without --events, no event is written.
    let only = out_dir("export-type");
    let run = export(&[
        "--hub",
        &hub,
        "--out",
        only.to_str().unwrap(),
        "--type",
        "orders.PlaceOrder",
        "--format",
        "json-schema",
    ])
    .await;
    assert_eq!(run.status.code(), Some(0), "{}", text(&run));
    let index = read_json(&only.join("index.json"));
    let types: Vec<&str> = index
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["orders.PlaceOrder"]);
    assert!(only.join("orders.PlaceOrder").is_dir());
    assert!(!only.join("orders.FindOrders").exists());
    assert!(!only.join("events").exists());

    // A type nobody serves: an error, nothing written.
    let none = out_dir("export-none");
    let run = export(&[
        "--hub",
        &hub,
        "--out",
        none.to_str().unwrap(),
        "--type",
        "orders.Missing",
    ])
    .await;
    assert_eq!(run.status.code(), Some(2), "{}", text(&run));
    assert!(!none.exists());

    // Nothing answers at this address: a connection error.
    let run = export(&["--hub", "127.0.0.1:1", "--out", none.to_str().unwrap()]).await;
    assert_eq!(run.status.code(), Some(2), "{}", text(&run));
    assert!(!none.exists());

    service.shutdown().await;
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&only);
}

/// Registers `count` commands `big.<session>.N`, each with two ~50 KB schemas, on a raw session;
/// the returned sender keeps the session open.
async fn register_big(
    hub: &str,
    session: u32,
    count: u32,
) -> tokio::sync::mpsc::Sender<ClientMessage> {
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{hub}"))
        .unwrap()
        .connect()
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let filler = "x".repeat(50 * 1024);
    let types: Vec<String> = (0..count)
        .map(|n| format!("big.s{session}.Do{n}"))
        .collect();
    let schema =
        |n: &str| format!(r#"{{"description":"{n} {filler}","type":"object"}}"#).into_bytes();
    let contracts = types
        .iter()
        .map(|t| MessageContract {
            r#type: t.clone(),
            kind: ContractKind::Command as i32,
            payload_version: 1,
            response_version: 1,
            payload_schema: schema(t),
            response_schema: schema(&format!("{t} reply")),
            ..MessageContract::default()
        })
        .collect();
    tx.send(ClientMessage {
        message: Some(client_message::Message::Register(Register {
            service_name: format!("big-service-{session}"),
            instance_id: format!("big-{session}"),
            command_types: types,
            contracts,
            client_version: "export-test/1.0".into(),
            initial_permits: 1,
            ..Register::default()
        })),
    })
    .await
    .unwrap();
    let mut stream = HubClient::new(channel)
        .connect(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .unwrap()
        .into_inner();
    // The first answer is the RegisterAck.
    stream.message().await.unwrap().expect("a RegisterAck");
    tokio::spawn(async move { while let Ok(Some(_)) = stream.message().await {} });
    tx
}

#[tokio::test]
async fn export_reads_a_catalogue_over_4_mib() {
    let (hub, _container) = hub(&[]).await;
    // Three sessions of 25 contracts of ~100 KB each: ~7.5 MB in one List answer, each Register
    // under the hub's own 4 MiB limit.
    let mut sessions = Vec::new();
    for session in 0..3 {
        sessions.push(register_big(&hub, session, 25).await);
    }
    let out = out_dir("export-big");
    let run = export(&["--hub", &hub, "--out", out.to_str().unwrap()]).await;
    assert_eq!(run.status.code(), Some(0), "{}", text(&run));
    let index = read_json(&out.join("index.json"));
    assert_eq!(index.as_array().unwrap().len(), 75);
    drop(sessions);
    let _ = std::fs::remove_dir_all(&out);
}

#[tokio::test]
async fn export_with_catalogue_off_writes_nothing() {
    let (hub, _container) = hub(&[("SNODRA_SERVER_CATALOG", "off")]).await;
    let service = orders_service(&hub).await;

    let out = out_dir("export-off");
    let run = export(&["--hub", &hub, "--out", out.to_str().unwrap(), "--events"]).await;
    assert_eq!(run.status.code(), Some(2), "{}", text(&run));
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("the catalogue is off on this hub"),
        "{}",
        text(&run)
    );
    assert!(!out.exists(), "nothing written");
    service.shutdown().await;
}

#[tokio::test]
async fn export_usage_errors_exit_2() {
    for args in [
        &[][..],
        &["--hub", "127.0.0.1:7000"][..],
        &["--out", "x", "--format", "openapi"][..],
        &["--out", "x", "--bogus"][..],
    ] {
        let run = export(args).await;
        assert_eq!(run.status.code(), Some(2), "{args:?}: {}", text(&run));
        assert!(
            String::from_utf8_lossy(&run.stderr).contains("usage"),
            "{}",
            text(&run)
        );
    }
}
