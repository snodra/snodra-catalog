//! `snodra-catalog`: Snodra Server's catalogue add-on (see the crate docs and the
//! README).
//!
//! - `snodra-catalog` runs it (settings from the environment);
//! - `snodra-catalog --health-check` probes the local catalogue's gRPC health service (the
//!   image's `HEALTHCHECK`) and exits 0 when it is `SERVING`, 1 otherwise;
//! - `snodra-catalog --version` prints the version;
//! - `snodra-catalog check …` asks the catalogue, through a hub, how a schema file compares with
//!   the recorded history (a CI step, see [`snodra_catalog::cli`]);
//! - `snodra-catalog export …` writes a hub's live catalogue as JSON Schema files (see
//!   [`snodra_catalog::export`]).

use std::process::ExitCode;
use std::time::Duration;

use snodra_catalog::{SERVICE, Settings, cli, export, health, telemetry};
use snodra_messaging::Config;

const USAGE: &str = "usage:\n  snodra-catalog                 run the catalogue\n  snodra-catalog --health-check  probe the local catalogue's gRPC health service\n  snodra-catalog --version       print the version\n  snodra-catalog check ...       check a schema file against the catalogue (snodra-catalog check --help)\n  snodra-catalog export ...      write the hub's live catalogue as JSON Schema files (snodra-catalog export --help)";
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("check") {
        return check(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("export") {
        return export(&args[1..]);
    }
    let mode = match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Mode::Run,
        ["--health-check"] => Mode::HealthCheck,
        ["--version"] => {
            println!("{SERVICE} {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    // The catalogue registers as `snodra-catalog`; the library reads the service name (and
    // derives the OAuth2 client id from it) from SNODRA_SERVICE_NAME. Set before any thread
    // exists, so changing the environment is sound.
    if std::env::var_os("SNODRA_SERVICE_NAME").is_none() {
        // SAFETY: single-threaded here: no runtime or other thread has started.
        unsafe { std::env::set_var("SNODRA_SERVICE_NAME", SERVICE) };
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        match mode {
            Mode::HealthCheck => health_check().await,
            Mode::Run => run().await,
        }
    })
}

/// `snodra-catalog check …`: exit 0 pass, 1 fail, 2 usage or connection error.
fn check(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", cli::USAGE);
        return ExitCode::SUCCESS;
    }
    let parsed = match cli::parse(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("snodra-catalog check: {e}\n\n{}", cli::USAGE);
            return ExitCode::from(cli::EXIT_ERROR);
        }
    };
    // The library's settings (address, token, TLS, OAuth2) from the environment, as the check
    // service. Set before any thread exists, so changing the environment is sound.
    // SAFETY: single-threaded here: no runtime or other thread has started.
    unsafe { std::env::set_var("SNODRA_SERVICE_NAME", cli::CHECK_SERVICE) };
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("snodra-catalog check: invalid hub settings: {e}");
            return ExitCode::from(cli::EXIT_ERROR);
        }
    };
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => ExitCode::from(runtime.block_on(cli::run(parsed, config))),
        Err(e) => {
            eprintln!("snodra-catalog check: cannot start the runtime: {e}");
            ExitCode::from(cli::EXIT_ERROR)
        }
    }
}

/// `snodra-catalog export …`: exit 0 written, 2 usage or connection error, or the catalogue off.
fn export(args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{}", export::USAGE);
        return ExitCode::SUCCESS;
    }
    let parsed = match export::parse(args) {
        Ok(parsed) => parsed,
        Err(e) => {
            eprintln!("snodra-catalog export: {e}\n\n{}", export::USAGE);
            return ExitCode::from(export::EXIT_ERROR);
        }
    };
    // The library's settings (address, token, TLS, OAuth2) from the environment, as the export
    // service. Set before any thread exists, so changing the environment is sound.
    // SAFETY: single-threaded here: no runtime or other thread has started.
    unsafe { std::env::set_var("SNODRA_SERVICE_NAME", export::EXPORT_SERVICE) };
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            eprintln!("snodra-catalog export: invalid hub settings: {e}");
            return ExitCode::from(export::EXIT_ERROR);
        }
    };
    match tokio::runtime::Runtime::new() {
        Ok(runtime) => ExitCode::from(runtime.block_on(export::run(parsed, config))),
        Err(e) => {
            eprintln!("snodra-catalog export: cannot start the runtime: {e}");
            ExitCode::from(export::EXIT_ERROR)
        }
    }
}

enum Mode {
    Run,
    HealthCheck,
}

async fn run() -> ExitCode {
    telemetry::init_logs();
    let started = async {
        let config = Config::from_env().map_err(|e| e.to_string())?;
        let settings = Settings::from_env()?;
        Ok::<_, String>((config, settings))
    };
    let (config, settings) = match started.await {
        Ok(started) => started,
        Err(e) => {
            tracing::error!(error = %e, "invalid settings");
            return ExitCode::FAILURE;
        }
    };
    let _metrics = match telemetry::init_metrics(&config, settings.otlp_endpoint.as_deref()) {
        Ok(guard) => guard,
        Err(e) => {
            tracing::error!(error = %e, "cannot export metrics");
            return ExitCode::FAILURE;
        }
    };
    match snodra_catalog::run(config, settings, snodra_catalog::shutdown_signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "catalogue failed");
            ExitCode::FAILURE
        }
    }
}

async fn health_check() -> ExitCode {
    let listen = match Settings::from_env().map(|s| s.health_listen) {
        Ok(Some(listen)) => listen,
        Ok(None) => {
            println!("{SERVICE}: the health service is off (SNODRA_CATALOG_HEALTH_LISTEN)");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            println!("{SERVICE}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let addr = snodra_catalog::probe_address(listen);
    match tokio::time::timeout(PROBE_TIMEOUT, health::probe(addr)).await {
        Ok(Ok(true)) => {
            println!("{SERVICE} at {addr}: SERVING");
            ExitCode::SUCCESS
        }
        Ok(Ok(false)) => {
            println!("{SERVICE} at {addr}: NOT_SERVING");
            ExitCode::FAILURE
        }
        Ok(Err(e)) => {
            println!("{SERVICE} at {addr}: health check failed: {e}");
            ExitCode::FAILURE
        }
        Err(_) => {
            println!("{SERVICE} at {addr}: health check timed out after {PROBE_TIMEOUT:?}");
            ExitCode::FAILURE
        }
    }
}
