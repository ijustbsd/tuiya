mod api;
mod app;
mod audio;
mod cache;
mod config;
mod login;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod media;
mod settings;
mod stream;
mod ui;
mod update;
mod wave_settings;

use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::app::App;
use crate::audio::Audio;
use crate::config::Config;

#[tokio::main]
async fn main() -> Result<()> {
    match command(&std::env::args().skip(1).collect::<Vec<_>>())? {
        Command::Version => {
            println!("tuiya {}", env!("TUIYA_VERSION"));
            return Ok(());
        }
        Command::Help => {
            println!(
                "Usage: tuiya [COMMAND]\n\n\
                 Run without arguments to start the player.\n\n\
                 Commands:\n\
                 \x20 login        Sign in by device code, or by link if unsupported\n\
                 \x20 login --link Sign in directly by link\n\
                 \x20 self-update  Install the latest release from GitHub\n\
                 \x20 version      Print the installed version\n\
                 \x20 help         Show this help"
            );
            return Ok(());
        }
        Command::Update => return update::run().await,
        Command::Login(method) => {
            login::run(&mut Config::load_for_login()?, method).await?;
            return Ok(());
        }
        Command::Play => {}
    }

    let mut config = Config::load()?;

    let client = if config.token.trim().is_empty() {
        login::run(&mut config, login::Method::Auto).await?
    } else {
        api::Client::new(&config.token, config.api_quality(), config.codecs())
            .await
            .context("cannot connect to Yandex Music; run tuiya login to sign in again")?
    };

    let cache_dir = Config::cache_dir()?;
    std::fs::create_dir_all(&cache_dir)
        .with_context(|| format!("cannot create the cache at {}", cache_dir.display()))?;

    let audio = Audio::new(config.volume)?;
    let app = App::new(Arc::new(client), audio, cache_dir, config.preferences());

    let terminal = ratatui::init();
    let result = app.run(terminal).await;
    ratatui::restore();

    result
}

#[derive(Debug, PartialEq)]
enum Command {
    Play,
    Version,
    Help,
    Update,
    Login(login::Method),
}

fn command(args: &[String]) -> Result<Command> {
    match args {
        [] => Ok(Command::Play),
        [arg] => match arg.as_str() {
            "version" => Ok(Command::Version),
            "help" => Ok(Command::Help),
            "self-update" => Ok(Command::Update),
            "login" => Ok(Command::Login(login::Method::Auto)),
            _ => bail!("Unknown command: {arg}. Run tuiya help for usage."),
        },
        [cmd, flag] if cmd == "login" && flag == "--link" => {
            Ok(Command::Login(login::Method::Link))
        }
        _ => bail!("Unexpected arguments. Run tuiya help for usage."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_do_not_fall_through_to_player_startup() {
        assert_eq!(command(&[]).unwrap(), Command::Play);
        for (arg, expected) in [
            ("self-update", Command::Update),
            ("version", Command::Version),
            ("help", Command::Help),
            ("login", Command::Login(login::Method::Auto)),
        ] {
            assert_eq!(command(&[arg.into()]).unwrap(), expected);
        }
        assert_eq!(
            command(&["login".into(), "--link".into()]).unwrap(),
            Command::Login(login::Method::Link)
        );
        assert!(command(&["login".into(), "--unknown".into()]).is_err());
        for arg in ["self-updat", "--version", "-V", "--help", "-h"] {
            assert!(command(&[arg.into()]).is_err());
        }
        assert!(command(&["self-update".into(), "version".into()]).is_err());
    }
}
