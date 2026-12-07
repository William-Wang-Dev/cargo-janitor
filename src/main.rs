mod clean;
mod config;
mod scan;
mod service;
mod util;

use std::env;
use std::process;

use crate::config::InitOptions;
use crate::service::{ServiceInstallOptions, ServiceUninstallOptions};
use crate::util::{Error, Paths};

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP_TEXT: &str = "\
cargo-janitor - Watch and limit Rust build disk usage with stock cargo

USAGE:
    cargo-janitor <COMMAND> [OPTIONS]
    cargo janitor <COMMAND> [OPTIONS]

COMMANDS:
    init       Configure cargo build.build-dir and create janitor.toml
    status     Show build cache disk usage and unit states
    run        Run one cleanup pass according to janitor.toml
    service    Install or uninstall the background cleanup timer

OPTIONS:
    -h, --help       Print help information
    -V, --version    Print version information

Run `cargo-janitor <COMMAND> --help` for command-specific options.
";

const INIT_HELP: &str = "\
USAGE:
    cargo-janitor init [--dry-run] [--no-sccache] [--force]

OPTIONS:
    --dry-run       Show changes without modifying any files
    --no-sccache    Do not configure sccache as rustc-wrapper
    --force         Replace an existing custom build-dir setting
    -h, --help      Print this help message
";

const STATUS_HELP: &str = "\
USAGE:
    cargo-janitor status [--json]

OPTIONS:
    --json      Output machine-readable JSON
    -h, --help  Print this help message
";

const RUN_HELP: &str = "\
USAGE:
    cargo-janitor run [--dry-run]

OPTIONS:
    --dry-run   Show what would be removed without deleting anything
    -h, --help  Print this help message
";

const SERVICE_HELP: &str = "\
USAGE:
    cargo-janitor service install [--dry-run] [--no-enable]
    cargo-janitor service uninstall [--no-enable]

OPTIONS:
    --dry-run     Show service files without writing them (install only)
    --no-enable   Do not enable/disable or reload the service manager
    -h, --help    Print this help message
";

fn main() {
    if let Err(err) = run() {
        eprintln!("cargo-janitor: error: {err}");
        process::exit(err.exit_code());
    }
}

fn run() -> Result<(), Error> {
    let mut args: Vec<String> = env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "janitor") {
        args.remove(0);
    }

    if args.is_empty() {
        print!("{HELP_TEXT}");
        return Ok(());
    }

    match args[0].as_str() {
        "-h" | "--help" => {
            print!("{HELP_TEXT}");
            Ok(())
        }
        "-V" | "--version" => {
            println!("cargo-janitor {VERSION}");
            Ok(())
        }
        "init" => handle_init(&args[1..]),
        "status" => handle_status(&args[1..]),
        "run" => handle_run(&args[1..]),
        "service" => handle_service(&args[1..]),
        other => Err(Error::usage(format!(
            "unknown command {other:?} (try `cargo-janitor --help`)"
        ))),
    }
}

fn handle_init(args: &[String]) -> Result<(), Error> {
    let mut opts = InitOptions::default();
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{INIT_HELP}");
                return Ok(());
            }
            "--dry-run" => opts.dry_run = true,
            "--no-sccache" => opts.no_sccache = true,
            "--force" => opts.force = true,
            other => {
                return Err(Error::usage(format!("unknown option for `init`: {other}")));
            }
        }
    }
    let paths = Paths::resolve()?;
    config::cmd_init(&paths, opts)
}

fn handle_status(args: &[String]) -> Result<(), Error> {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{STATUS_HELP}");
                return Ok(());
            }
            "--json" => json = true,
            other => {
                return Err(Error::usage(format!(
                    "unknown option for `status`: {other}"
                )));
            }
        }
    }
    let paths = Paths::resolve()?;
    scan::cmd_status(&paths, json)
}

fn handle_run(args: &[String]) -> Result<(), Error> {
    let mut dry_run = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{RUN_HELP}");
                return Ok(());
            }
            "--dry-run" => dry_run = true,
            other => {
                return Err(Error::usage(format!("unknown option for `run`: {other}")));
            }
        }
    }
    let paths = Paths::resolve()?;
    clean::cmd_run(&paths, dry_run)
}

fn handle_service(args: &[String]) -> Result<(), Error> {
    let Some(sub) = args.first() else {
        return Err(Error::usage(
            "missing subcommand for `service` (expected `install` or `uninstall`)",
        ));
    };
    match sub.as_str() {
        "-h" | "--help" => {
            print!("{SERVICE_HELP}");
            Ok(())
        }
        "install" => {
            let mut opts = ServiceInstallOptions::default();
            for arg in &args[1..] {
                match arg.as_str() {
                    "-h" | "--help" => {
                        print!("{SERVICE_HELP}");
                        return Ok(());
                    }
                    "--dry-run" => opts.dry_run = true,
                    "--no-enable" => opts.no_enable = true,
                    other => {
                        return Err(Error::usage(format!(
                            "unknown option for `service install`: {other}"
                        )));
                    }
                }
            }
            let paths = Paths::resolve()?;
            service::cmd_install(&paths, opts)
        }
        "uninstall" => {
            let mut opts = ServiceUninstallOptions::default();
            for arg in &args[1..] {
                match arg.as_str() {
                    "-h" | "--help" => {
                        print!("{SERVICE_HELP}");
                        return Ok(());
                    }
                    "--no-enable" => opts.no_enable = true,
                    other => {
                        return Err(Error::usage(format!(
                            "unknown option for `service uninstall`: {other}"
                        )));
                    }
                }
            }
            let paths = Paths::resolve()?;
            service::cmd_uninstall(&paths, opts)
        }
        other => Err(Error::usage(format!(
            "unknown subcommand for `service`: {other:?} (expected `install` or `uninstall`)"
        ))),
    }
}
