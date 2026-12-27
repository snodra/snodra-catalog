//! `snodra-catalog export`: writes a hub's live catalogue as JSON Schema files, for client
//! generators (quicktype, datamodel-code-generator, …).
//!
//! The command reads the hub's `snodra.hub.v1.Catalog` service once (`List` with
//! `include_events`) and writes, under `--out`:
//!
//! - `<type>/v<payload>-r<response>.payload.schema.json` and `….response.schema.json` for every
//!   live command and query contract;
//! - `events/<type>/v<payload>.schema.json` for every live event contract (with `--events`);
//! - `index.json`: one row per contract (`type`, `kind`, `payloadVersion`, `responseVersion`,
//!   `shared`, `subscription`, `override`, `payloadHash`, `responseHash`, `files`).
//!
//! Each file is the hub's canonical document with `$id` set to `snodra:<type>:<kind>:v<payload>`
//! (`…:r<response>` for a response) and `title` set to the type name when it has none. A type
//! name is the directory name as given when it matches `^[A-Za-z0-9_.-]{1,200}$` and is safe on
//! every file system: not `.`, `..`, `events` or `index.json` in any case, no Windows device stem
//! (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9` before the first `.`, any case), no
//! trailing `.` or space, no `sha256-` prefix (any case), and no other type name differs from it
//! only in letter case. Any other name becomes `sha256-<hex of the name>`, and `files` in the index
//! tells which. No path is ever built from anything else, so nothing is written outside `--out`.
//!
//! Nothing is written unless the whole catalogue was read and every document parsed, and `--out`
//! must be new or empty. A failed export leaves nothing: into an existing empty directory the
//! files go straight in and a failure removes what this run wrote there; a new `--out` is written
//! as `<out>.tmp-<pid>` and renamed into place at the end. A hub with the catalogue off writes nothing and exits [`EXIT_ERROR`].
//! The connection uses the library's hub settings (`SNODRA_SERVER_ADDRESS`, `SNODRA_SERVER_TOKEN`
//! or `_FILE`, TLS, mTLS, OAuth2 variables); `--hub` and `--token` override the address and the
//! token. Prefer the token variables: an argument is visible to other processes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use snodra_messaging::hub::{HubTargets, TokenProvider, read_ca_file};
use snodra_messaging::{Config, SecretString};
use tonic::Code;
use tonic::metadata::MetadataValue;
use tonic::transport::{Certificate, ClientTlsConfig, Endpoint, Identity};

use crate::cli::tokenize;
use crate::proto::catalog_client::CatalogClient;
use crate::proto::{
    CatalogEntry, ContractKind, EventCatalogEntry, GetCatalogRequest, ListCatalogRequest,
    ListCatalogResponse,
};

/// The service name the command authenticates as (the OAuth2 client id defaults to it).
pub const EXPORT_SERVICE: &str = "snodra-catalog-export";
/// Written.
pub const EXIT_OK: u8 = 0;
/// A usage error, a connection error, a hub that cannot answer, or a catalogue that is off.
pub const EXIT_ERROR: u8 = 2;
/// How long the command waits for the hub to accept the connection.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the command waits for an answer.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
/// What the command says about a hub whose catalogue is off.
pub const CATALOGUE_OFF: &str = "the catalogue is off on this hub";
/// The largest answer the command reads: a whole catalogue in one `List` (tonic's default, 4 MiB,
/// is a few dozen contracts at the hub's 64 KiB schema limit).
pub const MAX_ANSWER_BYTES: usize = 256 * 1024 * 1024;
/// The longest type name written as given.
const MAX_NAME: usize = 200;
/// Names the layout itself uses, compared without regard to letter case.
const RESERVED: [&str; 4] = [".", "..", "events", "index.json"];
/// The prefix of a hashed name: a type name starting with it (any case) is hashed too.
const HASHED: &str = "sha256-";
/// Windows device names: a file whose stem (before the first `.`) is one of them, in any case,
/// cannot be created there.
const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
/// Windows device names followed by a digit 1-9.
const NUMBERED_DEVICES: [&str; 2] = ["com", "lpt"];

pub const USAGE: &str =
    "usage: snodra-catalog export --hub <address> --out <dir> [--type <name>]... \
[--events] [--format json-schema]

  --hub      the hub's gRPC address (host:port, static://host:port, dns:///name:port);
             default SNODRA_SERVER_ADDRESS
  --token    the hub token; prefer SNODRA_SERVER_TOKEN or SNODRA_SERVER_TOKEN_FILE (the default):
             a command-line argument is visible to other processes
  --out      the directory to write; it must be new or empty
  --type     export only this type (repeatable); each must be live
  --events   export the live event contracts too (events/<type>/v<N>.schema.json)
  --format   json-schema (the only format)

TLS, mTLS and OAuth2 come from the library's SNODRA_SERVER_* variables, as for `check`.

exit 0: written
exit 2: usage error, no answer from the hub, a type not live, or the catalogue is off";

/// The arguments of `snodra-catalog export`.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportArgs {
    /// `--hub`; `None`: the library's `SNODRA_SERVER_ADDRESS`.
    pub hub: Option<String>,
    /// `--token`; `None`: the library's token settings. Never printed (`Debug` shows `***`).
    pub token: Option<SecretString>,
    pub out: PathBuf,
    /// `--type`, in the order given; empty: every type.
    pub types: Vec<String>,
    pub events: bool,
}

/// Parses the arguments after `export`. A mistake is a message for the user (exit
/// [`EXIT_ERROR`]).
pub fn parse(args: &[String]) -> Result<ExportArgs, String> {
    let mut tokens = tokenize(
        args,
        &["--events"],
        &["--hub", "--token", "--out", "--type", "--format"],
        &["--type"],
    )?;
    if let Some(format) = tokens.take("--format")
        && format != "json-schema"
    {
        return Err(format!("--format must be json-schema, not '{format}'"));
    }
    let out = tokens.take("--out").ok_or("--out is required")?;
    Ok(ExportArgs {
        hub: tokens.take("--hub"),
        token: tokens.take("--token").map(SecretString::new),
        out: PathBuf::from(out),
        types: tokens.values.remove("--type").unwrap_or_default(),
        events: tokens.flag("--events"),
    })
}

/// The directory name of `type_name`: as given when safe (see the module docs), else
/// `sha256-<hex>`. `clashes` holds the lowercased names two or more types share.
pub fn file_name(type_name: &str, clashes: &[String]) -> String {
    let lower = type_name.to_ascii_lowercase();
    let stem = lower.split('.').next().unwrap_or_default();
    let device = DEVICES.contains(&stem)
        || NUMBERED_DEVICES.iter().any(|d| {
            stem.strip_prefix(d)
                .is_some_and(|n| n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9'))
        });
    let safe = (1..=MAX_NAME).contains(&type_name.len())
        && type_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        && !type_name.ends_with(['.', ' '])
        && !RESERVED.contains(&lower.as_str())
        && !lower.starts_with(HASHED)
        && !device
        && !clashes.contains(&lower);
    if safe {
        type_name.to_string()
    } else {
        let digest = Sha256::digest(type_name.as_bytes());
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        format!("{HASHED}{hex}")
    }
}

/// What an export writes: every file (a path relative to `--out`, safe by construction) and
/// `index.json`.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub files: Vec<(PathBuf, Vec<u8>)>,
    pub index: Value,
}

/// The document as written: the canonical schema with `$id`, and `title` when it has none.
fn document(bytes: &[u8], id: String, type_name: &str, what: &str) -> Result<Vec<u8>, String> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("the {what} schema of {type_name} is not JSON: {e}"))?;
    let Value::Object(mut doc) = value else {
        return Err(format!(
            "the {what} schema of {type_name} is not a JSON object"
        ));
    };
    doc.insert("$id".into(), Value::String(id));
    doc.entry("title")
        .or_insert_with(|| Value::String(type_name.into()));
    let mut out = serde_json::to_vec_pretty(&Value::Object(doc)).expect("a JSON value serialises");
    out.push(b'\n');
    Ok(out)
}

fn kind_name(kind: ContractKind) -> Result<&'static str, String> {
    match kind {
        ContractKind::Command => Ok("command"),
        ContractKind::Query => Ok("query"),
        ContractKind::Unspecified => Err("the hub listed a contract of no kind".into()),
    }
}

/// The lowercased names two or more distinct types share (they would clash on a case-insensitive
/// file system).
fn clashes<'a>(names: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut seen: HashMap<String, Vec<&str>> = HashMap::new();
    for name in names {
        let entry = seen.entry(name.to_ascii_lowercase()).or_default();
        if !entry.contains(&name) {
            entry.push(name);
        }
    }
    seen.into_iter()
        .filter(|(_, names)| names.len() > 1)
        .map(|(lower, _)| lower)
        .collect()
}

/// The files and the index of `list`, filtered by `types` (empty: all) and `events`. Each type of
/// `types` must be live. Pure: nothing is written.
pub fn plan(list: &ListCatalogResponse, types: &[String], events: bool) -> Result<Plan, String> {
    let wanted = |name: &str| types.is_empty() || types.iter().any(|t| t == name);
    let entries: Vec<&CatalogEntry> = list.entries.iter().filter(|e| wanted(&e.r#type)).collect();
    let event_entries: Vec<&EventCatalogEntry> = if events {
        list.events.iter().filter(|e| wanted(&e.r#type)).collect()
    } else {
        Vec::new()
    };
    if let Some(missing) = types.iter().find(|t| {
        !entries.iter().any(|e| &e.r#type == *t) && !event_entries.iter().any(|e| &e.r#type == *t)
    }) {
        return Err(format!(
            "no live contract of type {missing}{}",
            if events {
                ""
            } else {
                " (an event type needs --events)"
            }
        ));
    }
    let top = clashes(entries.iter().map(|e| e.r#type.as_str()));
    let under_events = clashes(event_entries.iter().map(|e| e.r#type.as_str()));
    let mut files = Vec::new();
    let mut index = Vec::new();
    for entry in entries {
        let kind = kind_name(entry.kind())?;
        let (name, p, r) = (&entry.r#type, entry.payload_version, entry.response_version);
        let dir = PathBuf::from(file_name(name, &top));
        let payload = dir.join(format!("v{p}-r{r}.payload.schema.json"));
        let response = dir.join(format!("v{p}-r{r}.response.schema.json"));
        files.push((
            payload.clone(),
            document(
                &entry.payload_schema,
                format!("snodra:{name}:{kind}:v{p}"),
                name,
                "payload",
            )?,
        ));
        files.push((
            response.clone(),
            document(
                &entry.response_schema,
                format!("snodra:{name}:{kind}:v{p}:r{r}"),
                name,
                "response",
            )?,
        ));
        index.push(json!({
            "type": name,
            "kind": kind,
            "payloadVersion": p,
            "responseVersion": r,
            "shared": entry.shared,
            "subscription": entry.subscription,
            "override": entry.schema_override,
            "payloadHash": entry.payload_hash,
            "responseHash": entry.response_hash,
            "files": [slash(&payload), slash(&response)],
        }));
    }
    for event in event_entries {
        let (name, p) = (&event.r#type, event.payload_version);
        let path = Path::new("events")
            .join(file_name(name, &under_events))
            .join(format!("v{p}.schema.json"));
        files.push((
            path.clone(),
            document(
                &event.payload_schema,
                format!("snodra:{name}:event:v{p}"),
                name,
                "payload",
            )?,
        ));
        index.push(json!({
            "type": name,
            "kind": "event",
            "payloadVersion": p,
            "responseVersion": null,
            "shared": false,
            "subscription": false,
            "override": event.schema_override,
            "payloadHash": event.payload_hash,
            "responseHash": null,
            "files": [slash(&path)],
        }));
    }
    Ok(Plan {
        files,
        index: Value::Array(index),
    })
}

/// A relative path with `/` on every platform (the index is read by tools on any of them).
fn slash(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Refuses an `--out` that exists and is not an empty directory.
pub fn check_out(out: &Path) -> Result<(), String> {
    match std::fs::read_dir(out) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err(format!(
                "{} is not empty: export into a new or empty directory",
                out.display()
            )),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!(
            "cannot use {} as the output directory: {e}",
            out.display()
        )),
    }
}

/// Writes `plan` under `out`, which must be new or an empty directory ([`check_out`]); a failed
/// export leaves nothing.
///
/// - `out` exists (an empty directory, a mount point, `.`, or a symlink to one): the files go
///   straight into it, and a failure removes only the entries this run wrote there; `out` itself
///   stays.
/// - `out` does not exist: the files go into the sibling `<out>.tmp-<pid>`, renamed to `out` at
///   the end; a failure removes the temporary directory and any parent created for it.
pub fn write(out: &Path, plan: &Plan) -> Result<(), String> {
    if std::fs::metadata(out).is_ok_and(|m| m.is_dir()) {
        let result = write_files(out, plan);
        if result.is_err() {
            for name in top_level(plan) {
                let path = out.join(&name);
                let _ = match std::fs::symlink_metadata(&path) {
                    Ok(m) if m.is_dir() => std::fs::remove_dir_all(&path),
                    Ok(_) => std::fs::remove_file(&path),
                    Err(_) => Ok(()),
                };
            }
        }
        return result;
    }
    let name = out
        .file_name()
        .ok_or_else(|| format!("{} does not name a directory", out.display()))?;
    let parent = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut temp_name = name.to_os_string();
    temp_name.push(format!(".tmp-{}", std::process::id()));
    let temp = parent.join(temp_name);
    if temp.exists() {
        return Err(format!(
            "{} exists (left by an earlier export?): remove it and export again",
            temp.display()
        ));
    }
    // The highest missing ancestor of the temporary directory: what a failure removes.
    let mut created = temp.clone();
    while let Some(up) = created
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && !p.exists())
    {
        created = up.to_path_buf();
    }
    let fail = |path: &Path, e: std::io::Error| format!("cannot write {}: {e}", path.display());
    let result = std::fs::create_dir_all(&temp)
        .map_err(|e| fail(&temp, e))
        .and_then(|()| write_files(&temp, plan))
        .and_then(|()| {
            std::fs::rename(&temp, out)
                .map_err(|e| format!("cannot move the export into {}: {e}", out.display()))
        });
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&created);
    }
    result
}

/// The top-level entries a plan writes: its files' first components and `index.json`.
fn top_level(plan: &Plan) -> Vec<std::ffi::OsString> {
    let mut names: Vec<std::ffi::OsString> = plan
        .files
        .iter()
        .filter_map(|(p, _)| p.components().next())
        .map(|c| c.as_os_str().to_os_string())
        .chain(std::iter::once("index.json".into()))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Writes `plan` into the existing directory `dir`.
fn write_files(dir: &Path, plan: &Plan) -> Result<(), String> {
    let fail = |path: &Path, e: std::io::Error| format!("cannot write {}: {e}", path.display());
    for (relative, bytes) in &plan.files {
        let path = dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| fail(parent, e))?;
        }
        std::fs::write(&path, bytes).map_err(|e| fail(&path, e))?;
    }
    let path = dir.join("index.json");
    let mut bytes = serde_json::to_vec_pretty(&plan.index).expect("a JSON value serialises");
    bytes.push(b'\n');
    std::fs::write(&path, bytes).map_err(|e| fail(&path, e))
}

/// The hub to ask: the first of a static list, or the `dns:///` name.
fn target(address: &str) -> Result<String, String> {
    match HubTargets::parse(address).map_err(|e| e.to_string())? {
        HubTargets::Static(targets) => targets
            .into_iter()
            .next()
            .map(|t| t.strip_prefix("static://").unwrap_or(&t).to_string())
            .ok_or_else(|| format!("'{address}' names no hub")),
        HubTargets::Dns { host, port } => Ok(format!("{host}:{port}")),
    }
}

/// The channel's endpoint: plain, TLS or mTLS from the library's settings.
fn endpoint(config: &Config, target: &str) -> Result<Endpoint, String> {
    let scheme = if config.hub_tls.is_some() {
        "https"
    } else {
        "http"
    };
    let mut endpoint = Endpoint::from_shared(format!("{scheme}://{target}"))
        .map_err(|e| format!("invalid hub address '{target}': {e}"))?
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(ANSWER_TIMEOUT);
    if let Some(tls) = &config.hub_tls {
        let mut settings = ClientTlsConfig::new();
        settings = match &tls.ca_file {
            Some(path) => settings.ca_certificate(Certificate::from_pem(
                read_ca_file(path).map_err(|e| format!("hub CA file '{}' {e}", path.display()))?,
            )),
            None => settings.with_native_roots(),
        };
        if let Some(name) = tls
            .server_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            settings = settings.domain_name(name);
        }
        if let (Some(cert), Some(key)) = (&tls.client_cert_file, &tls.client_key_file) {
            let read = |path: &PathBuf| {
                std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
            };
            settings = settings.identity(Identity::from_pem(read(cert)?, read(key)?));
        }
        endpoint = endpoint
            .tls_config(settings)
            .map_err(|e| format!("invalid TLS configuration: {e}"))?;
    }
    Ok(endpoint)
}

/// The bearer credential: the static token, or an OAuth2 access token; `None` (mTLS or no auth).
async fn bearer(config: &Config) -> Result<Option<SecretString>, String> {
    if let Some(path) = &config.hub_token_file {
        let token = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let token = token.trim();
        return Ok((!token.is_empty()).then(|| SecretString::new(token)));
    }
    if let Some(token) = config.hub_token.as_ref().filter(|t| !t.is_blank()) {
        return Ok(Some(token.clone()));
    }
    if let Some(oauth2) = &config.hub_oauth2 {
        let provider = TokenProvider::new(oauth2.clone()).map_err(|e| e.to_string())?;
        let token = provider
            .token()
            .await
            .map_err(|e| format!("cannot get an OAuth2 token: {e}"))?;
        let value = token.value().clone();
        provider.close();
        return Ok(Some(value));
    }
    Ok(None)
}

fn status_text(status: &tonic::Status) -> String {
    match status.code() {
        Code::Unauthenticated | Code::PermissionDenied => format!(
            "the hub refused the call ({}): set SNODRA_SERVER_TOKEN, SNODRA_SERVER_TOKEN_FILE, a \
             client certificate or OAuth2",
            status.message()
        ),
        Code::Unimplemented => {
            "the hub has no Catalog service: it needs Snodra Server 0.15.0 or later".into()
        }
        _ => format!("{:?}: {}", status.code(), status.message()),
    }
}

/// Reads the whole live catalogue, events included. `Err(CATALOGUE_OFF)` for a hub whose
/// catalogue is off: it answers `Get` with NOT_FOUND before it looks at the request, while an
/// enabled one refuses the empty type with INVALID_ARGUMENT.
async fn read_catalogue(config: &Config, target: &str) -> Result<ListCatalogResponse, String> {
    let channel = endpoint(config, target)?
        .connect()
        .await
        .map_err(|e| format!("cannot connect to the hub at {target}: {}", chain(&e)))?;
    let token = bearer(config).await?;
    let header = match &token {
        Some(token) => Some(
            MetadataValue::try_from(format!("Bearer {}", token.expose()))
                .map_err(|_| "the hub token is not a valid header value".to_string())?,
        ),
        None => None,
    };
    let mut client =
        CatalogClient::with_interceptor(channel, move |mut request: tonic::Request<()>| {
            if let Some(header) = &header {
                request
                    .metadata_mut()
                    .insert("authorization", header.clone());
            }
            Ok(request)
        })
        .max_decoding_message_size(MAX_ANSWER_BYTES);
    let list = client
        .list(ListCatalogRequest {
            include_events: true,
        })
        .await
        .map_err(|s| status_text(&s))?
        .into_inner();
    if list.entries.is_empty() && list.events.is_empty() {
        match client.get(GetCatalogRequest::default()).await {
            Err(s) if s.code() == Code::NotFound => return Err(CATALOGUE_OFF.into()),
            Err(s) if s.code() == Code::InvalidArgument => {}
            Err(s) => return Err(status_text(&s)),
            Ok(_) => {}
        }
    }
    Ok(list)
}

/// The `Display` of an error and of every error it wraps: tonic's own says only "transport
/// error".
fn chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut out = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let part = s.to_string();
        if !out.contains(&part) {
            out.push_str(": ");
            out.push_str(&part);
        }
        source = s.source();
    }
    out
}

/// Runs `snodra-catalog export` on `config` (the library's settings): writes the files, prints a
/// summary on standard output or an error on standard error, and returns the exit code.
pub async fn run(args: ExportArgs, mut config: Config) -> u8 {
    let fail = |message: String| {
        eprintln!("snodra-catalog export: {message}");
        EXIT_ERROR
    };
    if let Err(e) = check_out(&args.out) {
        return fail(e);
    }
    if let Some(hub) = &args.hub {
        config.hub_address = hub.clone();
    }
    if let Some(token) = &args.token {
        config.hub_token = Some(token.clone());
        config.hub_token_file = None;
    }
    let target = match target(&config.hub_address) {
        Ok(target) => target,
        Err(e) => return fail(e),
    };
    let list = match read_catalogue(&config, &target).await {
        Ok(list) => list,
        Err(e) => return fail(e),
    };
    let plan = match plan(&list, &args.types, args.events) {
        Ok(plan) => plan,
        Err(e) => return fail(e),
    };
    if let Err(e) = write(&args.out, &plan) {
        return fail(e);
    }
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for row in plan.index.as_array().into_iter().flatten() {
        *kinds
            .entry(row["kind"].as_str().unwrap_or("?"))
            .or_default() += 1;
    }
    let summary: Vec<String> = kinds.iter().map(|(k, n)| format!("{n} {k}")).collect();
    println!(
        "wrote {} files to {} ({})",
        plan.files.len() + 1,
        args.out.display(),
        if summary.is_empty() {
            "no live contract".into()
        } else {
            summary.join(", ")
        }
    );
    EXIT_OK
}

/// The keys of an object, for the tests.
#[cfg(test)]
fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .map(serde_json::Map::keys)
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn command(name: &str, p: u32, r: u32) -> CatalogEntry {
        CatalogEntry {
            r#type: name.into(),
            kind: ContractKind::Command as i32,
            payload_version: p,
            response_version: r,
            payload_schema: br#"{"type":"object","properties":{"id":{"type":"string"}}}"#.to_vec(),
            response_schema: br#"{"title":"Accepted","type":"object"}"#.to_vec(),
            payload_hash: "aa".into(),
            response_hash: "bb".into(),
            ..CatalogEntry::default()
        }
    }

    fn event(name: &str, p: u32) -> EventCatalogEntry {
        EventCatalogEntry {
            r#type: name.into(),
            payload_version: p,
            payload_schema: br#"{"type":"object"}"#.to_vec(),
            payload_hash: "cc".into(),
            schema_override: true,
            ..EventCatalogEntry::default()
        }
    }

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "snodra-catalog-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn parses_the_export_arguments() {
        let parsed = parse(&args(
            "--hub localhost:7000 --out gen --type a.B --type=c.D --events --format json-schema",
        ))
        .unwrap();
        assert_eq!(
            parsed,
            ExportArgs {
                hub: Some("localhost:7000".into()),
                token: None,
                out: "gen".into(),
                types: vec!["a.B".into(), "c.D".into()],
                events: true,
            }
        );
        let parsed = parse(&args("--out gen --token s3cret-value")).unwrap();
        assert!(!format!("{parsed:?}").contains("s3cret-value"));
        for (input, named) in [
            ("", "--out"),
            ("--out a --out b", "twice"),
            ("--out a --format openapi", "json-schema"),
            ("--out a --events --events", "twice"),
            ("--out a --bogus", "--bogus"),
            ("--out a extra", "extra"),
            ("--out a --type", "--type"),
        ] {
            let err = parse(&args(input)).expect_err(input);
            assert!(
                err.contains(named),
                "{input:?}: {err:?} should name {named}"
            );
        }
    }

    #[test]
    fn export_file_names_are_safe() {
        assert_eq!(file_name("orders.PlaceOrder", &[]), "orders.PlaceOrder");
        assert_eq!(file_name("a_b-c.D9", &[]), "a_b-c.D9");
        let long_ok = "a".repeat(MAX_NAME);
        assert_eq!(file_name(&long_ok, &[]), long_ok);
        for unsafe_name in [
            "",
            ".",
            "..",
            "events",
            "index.json",
            "../../etc/passwd",
            "a/b",
            "a\\b",
            "/abs",
            "C:evil",
            "sp ace",
            "nul\0",
            "ünïcode",
            &"a".repeat(MAX_NAME + 1),
        ] {
            let name = file_name(unsafe_name, &[]);
            assert!(name.starts_with("sha256-"), "{unsafe_name:?} -> {name}");
            assert_eq!(name.len(), "sha256-".len() + 64);
            assert!(
                name[7..]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
        }
        // Windows and case-insensitive file systems: reserved names in any case, device stems,
        // a trailing dot or space, and the hashed prefix itself.
        for unsafe_name in [
            "EVENTS",
            "Index.JSON",
            "con",
            "CON",
            "Con.Orders",
            "prn.x",
            "aux",
            "NUL.txt",
            "com1",
            "COM9.Place",
            "lpt3",
            "Lpt1.a.b",
            "orders.",
            "orders ",
            "sha256-abc",
            "SHA256-0000",
        ] {
            assert!(
                file_name(unsafe_name, &[]).starts_with("sha256-"),
                "{unsafe_name:?}"
            );
        }
        for safe in [
            "console",
            "com",
            "com0",
            "com10",
            "lpt",
            "auxiliary.X",
            "orders.con",
            "sha256",
            "my.sha256-x",
        ] {
            assert_eq!(file_name(safe, &[]), safe);
        }
        // Distinct names stay distinct.
        assert_ne!(file_name("a/b", &[]), file_name("a\\b", &[]));
        // Two names one case-insensitive file system cannot tell apart are both hashed.
        let clash = clashes(["orders.X", "Orders.x", "other"].into_iter());
        assert_eq!(clash, ["orders.x"]);
        assert!(file_name("orders.X", &clash).starts_with("sha256-"));
        assert!(file_name("Orders.x", &clash).starts_with("sha256-"));
        assert_eq!(file_name("other", &clash), "other");
        // A clash with a reserved name in another case is hashed whatever the clash list says.
        let clash = clashes(["events", "Events"].into_iter());
        assert!(file_name("events", &clash).starts_with("sha256-"));
        assert!(file_name("Events", &clash).starts_with("sha256-"));

        // Planned and written: every file stays under --out, and the index names it.
        let list = ListCatalogResponse {
            entries: vec![
                command("../../escape", 1, 1),
                command(&"x".repeat(5000), 1, 1),
                command("..", 2, 1),
            ],
            events: vec![event("../../../etc/evil", 1), event("..", 1)],
        };
        let planned = plan(&list, &[], true).unwrap();
        let out = temp("safe");
        write(&out, &planned).unwrap();
        let root = out.canonicalize().unwrap();
        for (relative, _) in &planned.files {
            assert!(relative.is_relative(), "{relative:?}");
            assert!(
                relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
                "{relative:?}"
            );
            let written = out.join(relative).canonicalize().unwrap();
            assert!(written.starts_with(&root), "{written:?}");
        }
        for row in planned.index.as_array().unwrap() {
            for file in row["files"].as_array().unwrap() {
                assert!(out.join(file.as_str().unwrap()).is_file(), "{row}");
            }
        }
        // Nothing outside the directory: only the index, the hashed directories and `events`.
        let mut top: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        top.sort();
        assert_eq!(top.len(), 5, "{top:?}");
        assert!(
            top.iter()
                .all(|n| n == "events" || n == "index.json" || n.starts_with("sha256-"))
        );
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn export_layout_and_index() {
        let mut shared = command("orders.FindOrders", 2, 3);
        shared.kind = ContractKind::Query as i32;
        shared.shared = true;
        shared.subscription = true;
        shared.schema_override = true;
        let list = ListCatalogResponse {
            entries: vec![shared, command("orders.PlaceOrder", 1, 1)],
            events: vec![event("shipping.OrderShipped", 3)],
        };
        let planned = plan(&list, &[], true).unwrap();
        let out = temp("layout");
        check_out(&out).unwrap();
        write(&out, &planned).unwrap();

        let index: Value =
            serde_json::from_slice(&std::fs::read(out.join("index.json")).unwrap()).unwrap();
        assert_eq!(
            index,
            json!([
                {
                    "type": "orders.FindOrders", "kind": "query",
                    "payloadVersion": 2, "responseVersion": 3,
                    "shared": true, "subscription": true, "override": true,
                    "payloadHash": "aa", "responseHash": "bb",
                    "files": [
                        "orders.FindOrders/v2-r3.payload.schema.json",
                        "orders.FindOrders/v2-r3.response.schema.json"
                    ]
                },
                {
                    "type": "orders.PlaceOrder", "kind": "command",
                    "payloadVersion": 1, "responseVersion": 1,
                    "shared": false, "subscription": false, "override": false,
                    "payloadHash": "aa", "responseHash": "bb",
                    "files": [
                        "orders.PlaceOrder/v1-r1.payload.schema.json",
                        "orders.PlaceOrder/v1-r1.response.schema.json"
                    ]
                },
                {
                    "type": "shipping.OrderShipped", "kind": "event",
                    "payloadVersion": 3, "responseVersion": null,
                    "shared": false, "subscription": false, "override": true,
                    "payloadHash": "cc", "responseHash": null,
                    "files": ["events/shipping.OrderShipped/v3.schema.json"]
                }
            ])
        );
        let read = |p: &str| -> Value {
            serde_json::from_slice(&std::fs::read(out.join(p)).unwrap()).unwrap()
        };
        let payload = read("orders.FindOrders/v2-r3.payload.schema.json");
        assert_eq!(payload["$id"], "snodra:orders.FindOrders:query:v2");
        assert_eq!(
            payload["title"], "orders.FindOrders",
            "title added when absent"
        );
        assert_eq!(payload["properties"]["id"]["type"], "string");
        assert_eq!(keys(&payload), ["$id", "properties", "title", "type"]);
        let response = read("orders.FindOrders/v2-r3.response.schema.json");
        assert_eq!(response["$id"], "snodra:orders.FindOrders:query:v2:r3");
        assert_eq!(response["title"], "Accepted", "a title present is kept");
        let shipped = read("events/shipping.OrderShipped/v3.schema.json");
        assert_eq!(shipped["$id"], "snodra:shipping.OrderShipped:event:v3");

        // A second export into the same directory is refused: it is not empty.
        assert!(check_out(&out).unwrap_err().contains("not empty"));
        std::fs::remove_dir_all(&out).unwrap();

        // --type filters; without --events no event is planned, and an event type named
        // without --events is not live for the export.
        let only = plan(&list, &["orders.PlaceOrder".into()], false).unwrap();
        assert_eq!(only.files.len(), 2);
        assert_eq!(only.index.as_array().unwrap().len(), 1);
        let none = plan(&list, &[], false).unwrap();
        assert!(none.files.iter().all(|(p, _)| !p.starts_with("events")));
        let err = plan(&list, &["shipping.OrderShipped".into()], false).unwrap_err();
        assert!(err.contains("--events"), "{err}");
        assert!(
            plan(&list, &["nope".into()], true)
                .unwrap_err()
                .contains("nope")
        );
        // A command and an event of one name are both written, never merged.
        let both = ListCatalogResponse {
            entries: vec![command("x.Same", 1, 1)],
            events: vec![event("x.Same", 1)],
        };
        assert_eq!(plan(&both, &[], true).unwrap().files.len(), 3);
        // A schema that is not a JSON object fails the plan: nothing is written.
        let mut bad = command("x.Bad", 1, 1);
        bad.payload_schema = b"[1]".to_vec();
        let bad = ListCatalogResponse {
            entries: vec![bad],
            events: vec![],
        };
        assert!(plan(&bad, &[], false).unwrap_err().contains("x.Bad"));
    }

    #[test]
    fn a_failed_export_leaves_nothing() {
        let root = temp("atomic");
        std::fs::create_dir_all(&root).unwrap();
        let list = ListCatalogResponse {
            entries: vec![command("orders.PlaceOrder", 1, 1)],
            events: vec![],
        };
        let planned = plan(&list, &[], false).unwrap();

        // Into a new directory below a missing parent, and into an existing empty one.
        let fresh = root.join("a/b/out");
        write(&fresh, &planned).unwrap();
        assert!(fresh.join("index.json").is_file());
        let empty = root.join("empty");
        std::fs::create_dir(&empty).unwrap();
        write(&empty, &planned).unwrap();
        assert!(
            empty
                .join("orders.PlaceOrder/v1-r1.payload.schema.json")
                .is_file()
        );

        // A plan whose file cannot be written (its path is a directory the plan also writes
        // into) fails: no output, no temporary directory, no parent created for them.
        let mut broken = planned.clone();
        broken
            .files
            .push((PathBuf::from("orders.PlaceOrder"), b"{}".to_vec()));
        let failed = root.join("missing/parent/out");
        assert!(write(&failed, &broken).is_err());
        assert!(!root.join("missing").exists());
        let failed = root.join("out2");
        assert!(write(&failed, &broken).is_err());
        let left: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!left.iter().any(|n| n.starts_with("out2")), "{left:?}");

        // A failure inside an existing empty directory removes what it wrote, and leaves the
        // directory itself, empty (a mount point cannot be removed or renamed over).
        let mount = root.join("mount");
        std::fs::create_dir(&mount).unwrap();
        assert!(write(&mount, &broken).is_err());
        assert!(mount.is_dir(), "the existing directory stays");
        assert_eq!(
            std::fs::read_dir(&mount).unwrap().count(),
            0,
            "and is empty"
        );
        assert!(
            !std::fs::read_dir(&root).unwrap().any(|e| e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tmp-")),
            "no temporary directory"
        );
        // Written into an existing directory, `out` itself is never removed or replaced.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let inode = std::fs::metadata(&mount).unwrap().ino();
            write(&mount, &planned).unwrap();
            assert_eq!(std::fs::metadata(&mount).unwrap().ino(), inode);
            assert!(mount.join("index.json").is_file());
            // A symlink to an empty directory: written through, the link kept.
            let target = root.join("target");
            std::fs::create_dir(&target).unwrap();
            let link = root.join("link");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            write(&link, &planned).unwrap();
            assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
            assert!(target.join("index.json").is_file());
        }
        // A path with no file name (`<dir>/.`) is written into the directory.
        let dot = root.join("dot");
        std::fs::create_dir(&dot).unwrap();
        write(&dot.join("."), &planned).unwrap();
        assert!(dot.join("index.json").is_file());

        // A non-empty --out is refused before anything is written.
        assert!(check_out(&fresh).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn export_into_dot_writes_the_empty_working_directory() {
        // The only test that changes the working directory; every other path here is absolute.
        let cwd = temp("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        let before = std::env::current_dir().unwrap();
        std::env::set_current_dir(&cwd).unwrap();
        let list = ListCatalogResponse {
            entries: vec![command("orders.PlaceOrder", 1, 1)],
            events: vec![],
        };
        let planned = plan(&list, &[], false).unwrap();
        let checked = check_out(Path::new("."));
        let written = write(Path::new("."), &planned);
        std::env::set_current_dir(&before).unwrap();
        checked.unwrap();
        written.unwrap();
        assert!(cwd.join("index.json").is_file());
        assert!(
            cwd.join("orders.PlaceOrder/v1-r1.payload.schema.json")
                .is_file()
        );
        std::fs::remove_dir_all(&cwd).unwrap();
    }

    #[test]
    fn targets_take_the_first_hub() {
        assert_eq!(target("static://a:7000,b:7000").unwrap(), "a:7000");
        assert_eq!(target("dns:///hubs:7000").unwrap(), "hubs:7000");
        assert!(target("http://a:7000").is_err());
    }
}
