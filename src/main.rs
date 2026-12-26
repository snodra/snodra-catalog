//! `snodra-catalog`: Snodra Server's schema catalogue add-on (see the crate docs and the README).
//!
//! - `snodra-catalog --version` prints the version.

use std::process::ExitCode;

use snodra_catalog::SERVICE;

const USAGE: &str = "usage:\n  snodra-catalog --version  print the version";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["--version"] => {
            println!("{SERVICE} {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}
