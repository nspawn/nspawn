//! nspawn: management of systemd-nspawn machines and the OCI images they come from.
//!
//! Images come from an OCI registry (the hub) and are stored as shared layers under
//! /var/lib/nspawn. Machines are driven through the D-Bus APIs of
//! systemd-machined and systemd itself, never through machinectl.

mod api;
mod attach;
mod auth;
mod backend;
mod bridge;
mod build;
mod cdi;
mod cli;
mod client;
mod columns;
mod commands;
mod completion;
mod compose;
mod config;
mod daemon;
mod dockerapi;
mod getent;
mod gotemplate;
mod health;
mod hostnet;
mod hub;
mod install;
mod journal;
mod kvfile;
mod layout;
mod mountopt;
mod nsenter;
mod oci;
mod output;
mod policy;
mod portproxy;
mod pty;
mod reference;
mod search;
mod settings;
mod store;
mod systemd;
mod tuning;
mod uidshift;
mod unitname;
mod verify;
mod volmount;
mod volume;

use clap::Parser;

fn main() {
    // Behave like a normal Unix tool in pipelines: die quietly on a closed pipe instead of
    // panicking in println!.
    unsafe {
        let _ = nix::sys::signal::signal(
            nix::sys::signal::Signal::SIGPIPE,
            nix::sys::signal::SigHandler::SigDfl,
        );
    }
    // The relay of an app's output lives as long as the machine, without a runtime; a
    // journal that went away costs it a write error, not its life.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|a| a == "attach-relay")
    {
        unsafe {
            let _ = nix::sys::signal::signal(
                nix::sys::signal::Signal::SIGPIPE,
                nix::sys::signal::SigHandler::SigIgn,
            );
        }
        attach::relay();
    }
    // A shell asking for completions (NSPAWN_COMPLETE=bash nspawn -- WORDS) gets them and
    // nothing else; the names come from the service, through a runtime of their own.
    clap_complete::CompleteEnv::with_factory(completion::command)
        .var(completion::VARIABLE)
        .complete();
    api::copy::raise_open_files();
    run();
}

#[tokio::main]
async fn run() {
    // nspawn compose reads its arguments by rules of its own, which are not clap's.
    let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(args) = compose::arguments(&argv) {
        std::process::exit(compose::main(&args));
    }
    let args = cli::Cli::parse();
    // The service writes into its clients' pipes (events, attached runs): a client that
    // leaves must cost it a write error, not its life.
    if matches!(
        args.command,
        cli::Command::Daemon(_) | cli::Command::ApiServe { .. } | cli::Command::PortProxy { .. }
    ) {
        unsafe {
            let _ = nix::sys::signal::signal(
                nix::sys::signal::Signal::SIGPIPE,
                nix::sys::signal::SigHandler::SigIgn,
            );
        }
    }
    if let Err(err) = commands::run(args).await {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}
