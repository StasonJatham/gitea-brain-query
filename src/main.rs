mod cli;
mod config;
mod index;
mod server;
mod source;

use std::{env, path::Path};

use anyhow::{Context, Result, ensure};

fn main() -> Result<()> {
    let mut args = env::args_os().skip(1);
    let command = args.next().context(cli::USAGE)?;
    if command == "--help" || command == "-h" {
        println!("{}", cli::USAGE);
        return Ok(());
    }
    if command == "--version" || command == "-V" {
        println!("{}", cli::VERSION);
        return Ok(());
    }
    if command == "query" {
        let query = args
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| anyhow::anyhow!("query arguments must be UTF-8"))
            })
            .collect::<Result<Vec<_>>>();
        if let Err(error) = query.and_then(cli::query) {
            cli::report_error(&error);
            std::process::exit(1);
        }
        return Ok(());
    }
    let path = if command == "serve" {
        args.next()
            .context("usage: gitea-brain-query serve CONFIG.toml")?
    } else {
        command
    };
    ensure!(
        args.next().is_none(),
        "usage: gitea-brain-query serve CONFIG.toml"
    );
    server::serve(Path::new(&path))
}
