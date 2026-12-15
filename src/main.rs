mod appearance;
mod auth;
mod chat;
mod clipboard;
mod composer;
mod helper;
mod history;
mod links;
mod photos;
mod search;
mod settings;
mod shared_media;
mod stories;
mod voice;

use std::{env, error::Error, ffi::OsString, io::IsTerminal, process::ExitCode};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use image::{DynamicImage, ImageReader};
use ratatui::{
    DefaultTerminal,
    layout::{Constraint, Layout},
    widgets::{Block, Paragraph},
};
use ratatui_image::{StatefulImage, picker::Picker};

use crate::{auth::AuthMode, helper::Network};

const USAGE: &str = "\
Usage: gossip [--fake]
       gossip auth [messenger|instagram] [--manual]
       gossip preview <IMAGE>

Read Facebook Messenger and Instagram chats in the terminal.";

enum Command {
    Help,
    Chat { auth: Option<AuthMode>, fake: bool },
    Preview(OsString),
}

fn parse_args(mut args: impl Iterator<Item = OsString>) -> Result<Command, &'static str> {
    let Some(first) = args.next() else {
        return Ok(Command::Chat {
            auth: None,
            fake: false,
        });
    };
    match first.to_str() {
        Some("-h" | "--help") => Ok(Command::Help),
        Some("--fake") => {
            if args.next().is_some() {
                return Err(USAGE);
            }
            Ok(Command::Chat {
                auth: None,
                fake: true,
            })
        }
        Some("auth") => {
            let auth = match args.next().as_deref().and_then(|arg| arg.to_str()) {
                None => AuthMode::Browser(None),
                Some(arg @ ("messenger" | "instagram")) => {
                    let network = if arg == "messenger" {
                        Network::Messenger
                    } else {
                        Network::Instagram
                    };
                    match args.next().as_deref().and_then(|flag| flag.to_str()) {
                        None => AuthMode::Browser(Some(network)),
                        Some("--manual") => {
                            if args.next().is_some() {
                                return Err(USAGE);
                            }
                            AuthMode::Manual(network)
                        }
                        _ => return Err(USAGE),
                    }
                }
                _ => return Err(USAGE),
            };
            Ok(Command::Chat {
                auth: Some(auth),
                fake: false,
            })
        }
        Some("preview") => {
            let Some(path) = args.next() else {
                return Err(USAGE);
            };
            if args.next().is_some() {
                return Err(USAGE);
            }
            Ok(Command::Preview(path))
        }
        _ => Err(USAGE),
    }
}

fn main() -> ExitCode {
    if let Err(error) = run() {
        eprintln!("{error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run() -> Result<(), Box<dyn Error>> {
    let command = parse_args(env::args_os().skip(1))?;
    if matches!(command, Command::Help) {
        println!("{USAGE}");
        return Ok(());
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("Gossip requires an interactive terminal".into());
    }
    match command {
        Command::Help => unreachable!(),
        Command::Chat { auth, fake } => chat::start(auth, fake),
        Command::Preview(path) => {
            let image = ImageReader::open(path)?.with_guessed_format()?.decode()?;
            ratatui::run(|terminal| run_preview(terminal, image))
        }
    }
}

fn run_preview(terminal: &mut DefaultTerminal, image: DynamicImage) -> Result<(), Box<dyn Error>> {
    let picker = Picker::from_query_stdio()?;
    let protocol = picker.protocol_type();
    let mut image = picker.new_resize_protocol(image);

    loop {
        terminal.draw(|frame| {
            let [content, footer] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
            let block = Block::bordered().title(" Gossip ");
            let inner = block.inner(content);
            frame.render_widget(block, content);
            frame.render_stateful_widget(StatefulImage::default(), inner, &mut image);
            frame.render_widget(Paragraph::new(format!("{protocol:?}   q Quit")), footer);
        })?;

        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if key.code == KeyCode::Esc
                    || key.code == KeyCode::Char('q')
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL))
                {
                    return Ok(());
                }
            }
            Event::Resize(..) => {}
            _ => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, &'static str> {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn parses_chat_auth_and_preview_commands() {
        assert!(matches!(
            parse(&[]),
            Ok(Command::Chat {
                auth: None,
                fake: false
            })
        ));
        assert!(matches!(
            parse(&["--fake"]),
            Ok(Command::Chat {
                auth: None,
                fake: true
            })
        ));
        assert!(matches!(
            parse(&["auth"]),
            Ok(Command::Chat {
                auth: Some(AuthMode::Browser(None)),
                fake: false
            })
        ));
        assert!(matches!(
            parse(&["auth", "messenger"]),
            Ok(Command::Chat {
                auth: Some(AuthMode::Browser(Some(Network::Messenger))),
                fake: false
            })
        ));
        assert!(matches!(
            parse(&["auth", "instagram"]),
            Ok(Command::Chat {
                auth: Some(AuthMode::Browser(Some(Network::Instagram))),
                fake: false
            })
        ));
        assert!(matches!(
            parse(&["auth", "messenger", "--manual"]),
            Ok(Command::Chat {
                auth: Some(AuthMode::Manual(Network::Messenger)),
                fake: false
            })
        ));
        assert!(matches!(
            parse(&["auth", "instagram", "--manual"]),
            Ok(Command::Chat {
                auth: Some(AuthMode::Manual(Network::Instagram)),
                fake: false
            })
        ));
        assert!(matches!(
            parse(&["preview", "photo.png"]),
            Ok(Command::Preview(path)) if path == "photo.png"
        ));
        assert!(matches!(parse(&["--help"]), Ok(Command::Help)));
        assert!(parse(&["auth", "--manual"]).is_err());
        assert!(parse(&["auth", "other"]).is_err());
        assert!(parse(&["auth", "messenger", "--bogus"]).is_err());
        assert!(parse(&["auth", "messenger", "--manual", "extra"]).is_err());
        assert!(parse(&["preview"]).is_err());
        assert!(parse(&["chat"]).is_err());
    }
}
