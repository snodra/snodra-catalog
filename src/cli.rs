//! `snodra-catalog check`: asks the catalogue, through a hub, how a schema file compares with the
//! recorded history before anything is deployed (a CI step).
//!
//! The command connects as service [`CHECK_SERVICE`] on the library's hub client, registers no
//! handler, and sends one `snodra.catalog.Check` query for one contract. It records nothing. The
//! hub connection is the library's (`SNODRA_SERVER_ADDRESS`, `SNODRA_SERVER_TOKEN`, TLS, OAuth2
//! variables); `--hub` and `--token` override the address and the token. Prefer the token
//! variables: an argument is visible to other processes on the machine.
//!
//! A schema file is read as a checked-in override (`schemaOverride: true`, standard JSON Schema:
//! an object without `additionalProperties` is open) unless `--generated` says the library
//! generated it.
//!
//! Exit codes: [`EXIT_PASS`] for `compatible`, `new`, and `cannot-prove` without `--strict`;
//! [`EXIT_FAIL`] for `incompatible`, `content-changed`, `retired`, and `cannot-prove` with
//! `--strict`; [`EXIT_ERROR`] for a usage error, an unreadable file, or a hub or catalogue that
//! cannot answer.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use snodra_messaging::{Config, MessagingError, SecretString, SendOptions, SnodraMessaging};

use crate::messages::{Check, CheckResult, ContractDoc, ContractRef, Kind, Verdict};

/// The service name the command connects as.
pub const CHECK_SERVICE: &str = "snodra-catalog-check";
/// The contract is compatible, new, or (without `--strict`) cannot be proven either way.
pub const EXIT_PASS: u8 = 0;
/// The contract would break its readers, changes a recorded version, or is retired.
pub const EXIT_FAIL: u8 = 1;
/// A usage error, an unreadable file, or no answer from the hub or the catalogue.
pub const EXIT_ERROR: u8 = 2;
/// How long the command waits for a hub to accept it.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the command waits for the answer.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);

pub const USAGE: &str =
    "usage: snodra-catalog check --hub <address> [--token <token>] --type <name> \
--kind command|query|event --payload-version N --schema <file> \
[--response-version M --response-schema <file>] [--strict] [--generated]

  --hub               the hub's gRPC address (host:port, static://host:port, dns:///name:port);
                      default SNODRA_SERVER_ADDRESS
  --token             the hub token; prefer SNODRA_SERVER_TOKEN or SNODRA_SERVER_TOKEN_FILE (the
                      default): a command-line argument is visible to other processes
  --type              the message type, for example orders.PlaceOrder
  --kind              command, query or event
  --payload-version   the payload's schema version (at least 1)
  --schema            the payload's JSON Schema file
  --response-version  the response's schema version (commands and queries)
  --response-schema   the response's JSON Schema file (commands and queries)
  --strict            fail when the checker cannot prove compatibility (cannot-prove)
  --generated         the files are library-generated schemas, not checked-in overrides

exit 0: compatible, new, or cannot-prove without --strict
exit 1: incompatible, content-changed, retired, or cannot-prove with --strict
exit 2: usage error, unreadable file, or no answer from the hub or the catalogue";

/// The arguments of `snodra-catalog check`.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckArgs {
    /// `--hub`; `None`: the library's `SNODRA_SERVER_ADDRESS`.
    pub hub: Option<String>,
    /// `--token`; `None`: the library's token settings. Never printed (`Debug` shows `***`).
    pub token: Option<SecretString>,
    pub type_name: String,
    pub kind: Kind,
    pub payload_version: u32,
    pub schema: PathBuf,
    /// `--response-version` and `--response-schema`, both or neither; commands and queries need
    /// them, events refuse them.
    pub response: Option<(u32, PathBuf)>,
    pub strict: bool,
    /// The files are library-generated (`schemaOverride: false`).
    pub generated: bool,
}

const VALUED: [&str; 8] = [
    "--hub",
    "--token",
    "--type",
    "--kind",
    "--payload-version",
    "--schema",
    "--response-version",
    "--response-schema",
];

/// The arguments of a subcommand, split: every valued argument's values and the flags given.
#[derive(Debug, Default)]
pub(crate) struct Tokens {
    pub values: std::collections::HashMap<&'static str, Vec<String>>,
    pub flags: Vec<&'static str>,
}

impl Tokens {
    /// The one value of `key`, taken out.
    pub fn take(&mut self, key: &str) -> Option<String> {
        self.values.remove(key).and_then(|mut v| v.pop())
    }

    pub fn flag(&self, name: &str) -> bool {
        self.flags.contains(&name)
    }
}

/// Splits `args` (`--name value` or `--name=value`, and bare flags). A valued argument given twice
/// is an error unless it is `repeatable`; so is a flag given twice, an unknown argument, or an
/// empty value.
pub(crate) fn tokenize(
    args: &[String],
    flags: &[&'static str],
    valued: &[&'static str],
    repeatable: &[&str],
) -> Result<Tokens, String> {
    let mut tokens = Tokens::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        if let Some(&flag) = flags.iter().find(|&&f| f == name)
            && inline.is_none()
        {
            if tokens.flag(flag) {
                return Err(format!("{flag} given twice"));
            }
            tokens.flags.push(flag);
            continue;
        }
        let Some(&key) = valued.iter().find(|&&k| k == name) else {
            return Err(if name.starts_with('-') {
                format!("unknown argument {name}")
            } else {
                format!("unexpected argument {name}")
            });
        };
        let value = match inline {
            Some(value) => value,
            None => rest
                .next()
                .filter(|v| !v.starts_with("--"))
                .cloned()
                .ok_or_else(|| format!("{key} needs a value"))?,
        };
        if value.is_empty() {
            return Err(format!("{key} needs a value"));
        }
        let entry = tokens.values.entry(key).or_default();
        if !entry.is_empty() && !repeatable.contains(&key) {
            return Err(format!("{key} given twice"));
        }
        entry.push(value);
    }
    Ok(tokens)
}

/// Parses the arguments after `check`. A mistake is a message for the user (exit [`EXIT_ERROR`]).
pub fn parse(args: &[String]) -> Result<CheckArgs, String> {
    let mut tokens = tokenize(args, &["--strict", "--generated"], &VALUED, &[])?;
    let (strict, generated) = (tokens.flag("--strict"), tokens.flag("--generated"));
    let mut take = |key: &str| tokens.take(key);
    let required = |value: Option<String>, key: &str| value.ok_or(format!("{key} is required"));
    let version = |value: String, key: &str| {
        value
            .parse::<u32>()
            .ok()
            .filter(|&n| n >= 1 && n <= i32::MAX as u32)
            .ok_or(format!(
                "{key} must be a number of at least 1, not '{value}'"
            ))
    };
    let hub = take("--hub");
    let token = take("--token").map(SecretString::new);
    let type_name = required(take("--type"), "--type")?;
    let kind = required(take("--kind"), "--kind")?;
    let kind = Kind::parse(&kind).ok_or(format!(
        "--kind must be command, query or event, not '{kind}'"
    ))?;
    let payload_version = version(
        required(take("--payload-version"), "--payload-version")?,
        "--payload-version",
    )?;
    let schema = PathBuf::from(required(take("--schema"), "--schema")?);
    let response = match (kind, take("--response-version"), take("--response-schema")) {
        (Kind::Event, None, None) => None,
        (Kind::Event, _, _) => {
            return Err(
                "an event has no response: drop --response-version and --response-schema".into(),
            );
        }
        (_, Some(v), Some(file)) => Some((version(v, "--response-version")?, file.into())),
        (kind, _, _) => {
            return Err(format!(
                "a {kind} needs --response-version and --response-schema"
            ));
        }
    };
    Ok(CheckArgs {
        hub,
        token,
        type_name,
        kind,
        payload_version,
        schema,
        response,
        strict,
        generated,
    })
}

/// The exit code of a verdict.
pub fn exit_code(verdict: Verdict, strict: bool) -> u8 {
    match verdict {
        Verdict::Compatible | Verdict::New => EXIT_PASS,
        Verdict::CannotProve if !strict => EXIT_PASS,
        Verdict::CannotProve
        | Verdict::Incompatible
        | Verdict::ContentChanged
        | Verdict::Retired => EXIT_FAIL,
    }
}

/// The lines printed for a result: the verdict line, then one line per reason.
pub fn render(result: &CheckResult) -> Vec<String> {
    let mut head = format!(
        "{}: {} (policy {}",
        result.verdict.as_str(),
        result.contract,
        result.policy
    );
    if result.lifecycle != crate::messages::LifecycleState::Active {
        head.push_str(", ");
        head.push_str(result.lifecycle.as_str());
        if let Some(message) = result.message.as_deref().filter(|m| !m.is_empty()) {
            head.push_str(": ");
            head.push_str(message);
        }
        if let Some(at) = result.retire_at {
            head.push_str(&format!(
                ", retires at {}",
                at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ));
        }
    }
    head.push(')');
    std::iter::once(head)
        .chain(result.reasons.iter().map(|r| format!("  {r}")))
        .collect()
}

/// The contract sent for checking, from the arguments and the documents read.
pub fn contract_doc(
    args: &CheckArgs,
    payload_schema: Value,
    response_schema: Option<Value>,
    instance: &str,
) -> ContractDoc {
    ContractDoc {
        contract: ContractRef {
            type_name: args.type_name.clone(),
            kind: args.kind,
            payload_version: args.payload_version,
            response_version: args.response.as_ref().map_or(0, |(v, _)| *v),
        },
        payload_schema,
        response_schema: match args.kind {
            Kind::Event => None,
            _ => response_schema,
        },
        service: CHECK_SERVICE.into(),
        instance: instance.into(),
        schema_override: !args.generated,
    }
}

/// A JSON Schema file: it must hold a JSON object.
fn read_schema(path: &std::path::Path) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("{} is not JSON: {e}", path.display()))?;
    if !value.is_object() {
        return Err(format!("{} is not a JSON Schema object", path.display()));
    }
    Ok(value)
}

/// What the user reads for a failed call.
fn call_error(e: &MessagingError) -> String {
    match e {
        MessagingError::NoHandler { .. } => {
            "no snodra-catalog add-on is registered on the hub (nobody handles snodra.catalog.Check)"
                .into()
        }
        MessagingError::RemoteHandler { message, .. } => {
            format!("the catalogue refused the check: {message}")
        }
        other => format!("the check failed: {other}"),
    }
}

/// Runs `snodra-catalog check` on `config` (the library's settings, the service name already
/// [`CHECK_SERVICE`]): prints the verdict and its reasons on standard output, an error on standard
/// error, and returns the exit code.
pub async fn run(args: CheckArgs, mut config: Config) -> u8 {
    let fail = |message: String| {
        eprintln!("snodra-catalog check: {message}");
        EXIT_ERROR
    };
    let payload = match read_schema(&args.schema) {
        Ok(v) => v,
        Err(e) => return fail(e),
    };
    let response = match &args.response {
        Some((_, path)) => match read_schema(path) {
            Ok(v) => Some(v),
            Err(e) => return fail(e),
        },
        None => None,
    };
    config.service_name = CHECK_SERVICE.into();
    if let Some(hub) = &args.hub {
        config.hub_address = hub.clone();
    }
    if let Some(token) = &args.token {
        config.hub_token = Some(token.clone());
        config.hub_token_file = None;
    }
    config.hub_enabled = true;
    config.request_timeout = Some(ANSWER_TIMEOUT);
    let doc = contract_doc(&args, payload, response, &config.instance_id);
    let target = config.hub_address.clone();
    let app = match SnodraMessaging::builder(config).await {
        Ok(builder) => match builder.start().await {
            Ok(app) => app,
            Err(e) => return fail(format!("cannot start the hub client: {e}")),
        },
        Err(e) => return fail(format!("cannot start the hub client: {e}")),
    };
    let code = check_on(&app, &target, &args, doc).await;
    app.shutdown().await;
    code
}

async fn check_on(app: &SnodraMessaging, target: &str, args: &CheckArgs, doc: ContractDoc) -> u8 {
    let fail = |message: String| {
        eprintln!("snodra-catalog check: {message}");
        EXIT_ERROR
    };
    // Waits for a hub to accept the session; a refusal ends the wait at once.
    let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
    loop {
        if app.await_hub(Duration::from_millis(200)).await {
            break;
        }
        if let Some(rejection) = app.latest_rejection() {
            return fail(format!(
                "the hub {} refused the session: {}{}",
                rejection.hub,
                rejection.code,
                rejection
                    .description
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            ));
        }
        if tokio::time::Instant::now() >= deadline {
            return fail(format!(
                "no hub at {target} accepted the session within {CONNECT_TIMEOUT:?}"
            ));
        }
    }
    let options = SendOptions {
        timeout: Some(ANSWER_TIMEOUT),
        ..SendOptions::default()
    };
    let answer = match app
        .queries()
        .send(
            &Check {
                contracts: vec![doc],
            },
            options,
        )
        .await
    {
        Ok(answer) => answer,
        Err(e) => return fail(call_error(&e)),
    };
    let Some(result) = answer.results.into_iter().next() else {
        return fail("the catalogue answered no result".into());
    };
    for line in render(&result) {
        println!("{line}");
    }
    exit_code(result.verdict, args.strict)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::LifecycleState;
    use serde_json::json;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    const BASE: &str = "--hub localhost:7000 --type orders.PlaceOrder --kind command \
        --payload-version 2 --schema order.json --response-version 1 --response-schema reply.json";

    #[test]
    fn parses_a_command_check() {
        let parsed = parse(&args(BASE)).unwrap();
        assert_eq!(
            parsed,
            CheckArgs {
                hub: Some("localhost:7000".into()),
                token: None,
                type_name: "orders.PlaceOrder".into(),
                kind: Kind::Command,
                payload_version: 2,
                schema: "order.json".into(),
                response: Some((1, "reply.json".into())),
                strict: false,
                generated: false,
            }
        );
    }

    #[test]
    fn parses_flags_and_equals_forms() {
        let input = format!(
            "{} --strict --generated --token=s3cret --hub=static://hub:7000",
            BASE.replace("--hub localhost:7000", "")
        );
        let parsed = parse(&args(&input)).unwrap();
        assert!(parsed.strict);
        assert!(parsed.generated);
        assert_eq!(
            parsed.token.as_ref().map(SecretString::expose),
            Some("s3cret")
        );
        assert_eq!(parsed.hub.as_deref(), Some("static://hub:7000"));
    }

    #[test]
    fn the_token_never_shows_in_debug() {
        for input in [
            format!("{BASE} --token s3cret-token-value"),
            format!("{BASE} --token=s3cret-token-value"),
        ] {
            let parsed = parse(&args(&input)).unwrap();
            let shown = format!("{parsed:?} {parsed:#?}");
            assert!(!shown.contains("s3cret-token-value"), "{shown}");
            assert!(shown.contains("***"), "{shown}");
        }
    }

    #[test]
    fn parses_an_event_check_without_a_hub() {
        let parsed = parse(&args(
            "--type orders.OrderPlaced --kind event --payload-version 1 --schema e.json",
        ))
        .unwrap();
        assert_eq!(parsed.kind, Kind::Event);
        assert_eq!(parsed.hub, None);
        assert_eq!(parsed.response, None);
    }

    #[test]
    fn refuses_wrong_arguments() {
        let cases = [
            ("", "--type"),
            ("--type a --kind command --payload-version 1", "--schema"),
            (
                "--type a --kind thing --payload-version 1 --schema s",
                "kind",
            ),
            (
                "--type a --kind event --payload-version 0 --schema s",
                "payload-version",
            ),
            (
                "--type a --kind event --payload-version x --schema s",
                "payload-version",
            ),
            (
                "--type a --kind event --payload-version 1 --schema s --bogus",
                "--bogus",
            ),
            (
                "--type a --kind event --payload-version 1 --schema",
                "--schema",
            ),
            (
                "--type a --kind event --payload-version 1 --schema s --schema t",
                "twice",
            ),
            (
                "--type a --kind event --payload-version 1 --schema s --response-version 1 --response-schema r",
                "event",
            ),
            (
                "--type a --kind query --payload-version 1 --schema s",
                "--response-version",
            ),
            (
                "--type a --kind query --payload-version 1 --schema s --response-version 1",
                "--response-schema",
            ),
            (
                "--type a --kind query --payload-version 1 --schema s --response-schema r",
                "--response-version",
            ),
            (
                "--type a --kind query --payload-version 1 --schema s --response-version 0 --response-schema r",
                "response-version",
            ),
            (
                "--type a --kind event --payload-version 1 --schema s extra",
                "extra",
            ),
            (
                "--hub a --hub b --type a --kind event --payload-version 1 --schema s",
                "twice",
            ),
            (
                "--type a --kind event --payload-version 1 --schema s --strict --strict",
                "twice",
            ),
            (
                "--type a --kind event --payload-version 1 --schema=",
                "--schema",
            ),
        ];
        for (input, named) in cases {
            let err = parse(&args(input)).expect_err(input);
            assert!(
                err.contains(named),
                "{input:?}: {err:?} should name {named}"
            );
        }
    }

    #[test]
    fn exit_codes_follow_the_verdict() {
        for (verdict, normal, strict) in [
            (Verdict::Compatible, EXIT_PASS, EXIT_PASS),
            (Verdict::New, EXIT_PASS, EXIT_PASS),
            (Verdict::CannotProve, EXIT_PASS, EXIT_FAIL),
            (Verdict::Incompatible, EXIT_FAIL, EXIT_FAIL),
            (Verdict::ContentChanged, EXIT_FAIL, EXIT_FAIL),
            (Verdict::Retired, EXIT_FAIL, EXIT_FAIL),
        ] {
            assert_eq!(exit_code(verdict, false), normal, "{verdict:?}");
            assert_eq!(exit_code(verdict, true), strict, "{verdict:?} strict");
        }
    }

    #[test]
    fn renders_one_line_per_verdict_and_reason() {
        let result = CheckResult {
            contract: ContractRef {
                type_name: "orders.PlaceOrder".into(),
                kind: Kind::Command,
                payload_version: 2,
                response_version: 1,
            },
            verdict: Verdict::Incompatible,
            policy: "BACKWARD".into(),
            reasons: vec!["payload v2: /total is required".into(), "second".into()],
            lifecycle: LifecycleState::Deprecated,
            message: Some("use v3".into()),
            retire_at: None,
        };
        assert_eq!(
            render(&result),
            [
                "incompatible: command orders.PlaceOrder v2/1 (policy BACKWARD, deprecated: use v3)",
                "  payload v2: /total is required",
                "  second",
            ]
        );
    }

    #[test]
    fn builds_the_contract_with_the_override_flag() {
        let parsed = parse(&args(BASE)).unwrap();
        let doc = contract_doc(&parsed, json!({"type": "object"}), Some(json!({})), "i-1");
        assert!(doc.schema_override);
        assert_eq!(doc.service, CHECK_SERVICE);
        assert_eq!(doc.instance, "i-1");
        assert_eq!(doc.contract.payload_version, 2);
        assert_eq!(doc.contract.response_version, 1);
        let generated = CheckArgs {
            generated: true,
            ..parsed
        };
        assert!(!contract_doc(&generated, json!({}), None, "i").schema_override);
        let event = parse(&args(
            "--type orders.OrderPlaced --kind event --payload-version 3 --schema e.json",
        ))
        .unwrap();
        let doc = contract_doc(&event, json!({}), None, "i");
        assert_eq!(doc.contract.response_version, 0);
        assert_eq!(doc.response_schema, None);
    }
}
