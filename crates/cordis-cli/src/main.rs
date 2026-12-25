//! `cordis` — standalone CLI for scaffolding, building, inspecting, and managing
//! Cordis plugins and shared native runtime stores.

mod cmd;
mod rustc_wrapper;
mod tls_audit;
mod wasm_config;

use std::process::ExitCode;

use crate::rustc_wrapper::{ENV_RUSTC_WRAPPER_ACTIVE, run_rustc_wrapper};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();

    if std::env::var_os(ENV_RUSTC_WRAPPER_ACTIVE).is_some_and(|v| v == "1") {
        return match run_rustc_wrapper(&args[1..]) {
            Ok(code) => code,
            Err(err) => {
                eprintln!("cordis rustc-wrapper error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    match run(&args[1..]) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some((sub, rest)) = args.split_first() else {
        print_help();
        return Ok(ExitCode::SUCCESS);
    };

    match sub.as_str() {
        "-h" | "--help" | "help" => {
            print_help();
            Ok(ExitCode::SUCCESS)
        }
        "-V" | "--version" => {
            println!("cordis {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        "new" => {
            cmd::new::run(rest)?;
            Ok(ExitCode::SUCCESS)
        }
        "build" => {
            cmd::build::run(rest)?;
            Ok(ExitCode::SUCCESS)
        }
        "plugin" => {
            cmd::inspect::run_plugin_group(rest)?;
            Ok(ExitCode::SUCCESS)
        }
        "inspect" => {
            cmd::inspect::run(rest)?;
            Ok(ExitCode::SUCCESS)
        }
        "perms" => cmd::perms::run(rest),
        "runtime" => {
            cmd::runtime::run(rest)?;
            Ok(ExitCode::SUCCESS)
        }
        "rustc-wrapper" => run_rustc_wrapper(rest),
        other => Err(format!(
            "unknown subcommand '{other}' (run `cordis --help` for usage)"
        )),
    }
}

fn print_help() {
    println!(
        "\
cordis {} — Cordis plugin developer CLI

USAGE:
    cordis <SUBCOMMAND> [OPTIONS]

SUBCOMMANDS:
    new        Scaffold a new Rust or C Cordis plugin project
    build      Compile and package a Cordis plugin into cordis.bundle.json
    plugin     Inspect a cordis.plugin.json or cordis.bundle.json manifest (`plugin inspect`)
    inspect    Shorthand alias for `cordis plugin inspect`
    perms      Diff, check, or approve declarative plugin permissions (`perms diff|check|approve`)
    runtime    Manage the local shared native runtime store (`runtime gc|fetch`)

OPTIONS:
    -h, --help       Print help information
    -V, --version    Print version information",
        env!("CARGO_PKG_VERSION")
    );
}
