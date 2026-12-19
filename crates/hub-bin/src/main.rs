//! casita: a small home automation hub.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use hub_core::config::{Config, LogLevel};
use hub_core::shutdown::{self, Shutdown};
use tracing::{error, info, warn};

const USAGE: &str = "\
Usage: casita [--config <path>]

Options:
  -c, --config <path>  Config file (default: $CASITA_CONFIG or ./casita.toml)
  -h, --help           Show this help
  -V, --version        Show version";

enum Cli {
    Run { config: PathBuf },
    Help,
    Version,
}

fn parse_args(mut args: impl Iterator<Item = String>, env_config: Option<String>) -> Result<Cli> {
    let mut config = env_config.map(PathBuf::from);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Cli::Help),
            "-V" | "--version" => return Ok(Cli::Version),
            "-c" | "--config" => {
                let path = args.next().context("--config needs a path")?;
                config = Some(path.into());
            }
            other => match other.strip_prefix("--config=") {
                Some(path) => config = Some(path.into()),
                None => bail!("unknown argument {other:?}"),
            },
        }
    }
    Ok(Cli::Run {
        config: config.unwrap_or_else(|| "casita.toml".into()),
    })
}

fn init_tracing(level: LogLevel) {
    let level = match level {
        LogLevel::Trace => tracing::Level::TRACE,
        LogLevel::Debug => tracing::Level::DEBUG,
        LogLevel::Info => tracing::Level::INFO,
        LogLevel::Warn => tracing::Level::WARN,
        LogLevel::Error => tracing::Level::ERROR,
    };
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();
}

/// Resolves on SIGINT (Ctrl-C) or SIGTERM (`docker stop`).
async fn wait_for_signal() -> Result<&'static str> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).context("install SIGINT handler")?;
    let mut terminate = signal(SignalKind::terminate()).context("install SIGTERM handler")?;
    Ok(tokio::select! {
        _ = interrupt.recv() => "SIGINT",
        _ = terminate.recv() => "SIGTERM",
    })
}

async fn run(config: Config, shutdown: Shutdown) -> Result<()> {
    if config.read_only {
        info!("read_only is on: no command can be sent to any device");
    } else {
        warn!("read_only is off, but this build has no command support yet");
    }
    // Adapters, history and the API are started here in later steps.
    shutdown.requested().await;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match parse_args(
        std::env::args().skip(1),
        std::env::var("CASITA_CONFIG").ok(),
    ) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("error: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let path = match cli {
        Cli::Help => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Cli::Version => {
            println!("casita {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Cli::Run { config } => config,
    };
    let config = match Config::load(&path) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };
    init_tracing(config.log.level);
    info!(version = env!("CARGO_PKG_VERSION"), config = %path.display(), "starting casita");

    let (trigger, shutdown) = shutdown::channel();
    let mut hub = tokio::spawn(run(config, shutdown));

    let result = tokio::select! {
        signal = wait_for_signal() => match signal {
            Ok(name) => {
                info!(signal = name, "shutting down");
                trigger.trigger();
                (&mut hub).await
            }
            Err(err) => {
                trigger.trigger();
                Ok(Err(err))
            }
        },
        // The hub only returns on its own if something went fatally wrong.
        result = &mut hub => result,
    };

    match result {
        Ok(Ok(())) => {
            info!("stopped");
            ExitCode::SUCCESS
        }
        Ok(Err(err)) => {
            error!("fatal: {err:#}");
            ExitCode::FAILURE
        }
        Err(err) => {
            error!("hub task failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> impl Iterator<Item = String> {
        list.iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn config_path_precedence() {
        let path =
            |list: &[&str], env: Option<&str>| match parse_args(args(list), env.map(String::from))
                .unwrap()
            {
                Cli::Run { config } => config,
                _ => panic!("expected run"),
            };
        assert_eq!(path(&[], None), PathBuf::from("casita.toml"));
        assert_eq!(path(&[], Some("/env.toml")), PathBuf::from("/env.toml"));
        assert_eq!(
            path(&["-c", "/a.toml"], Some("/env.toml")),
            PathBuf::from("/a.toml")
        );
        assert_eq!(path(&["--config=/b.toml"], None), PathBuf::from("/b.toml"));
    }

    #[test]
    fn bad_arguments_are_rejected() {
        assert!(parse_args(args(&["--nope"]), None).is_err());
        assert!(parse_args(args(&["--config"]), None).is_err());
    }
}
