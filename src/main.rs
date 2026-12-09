use std::{env, error::Error, io::IsTerminal};

use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use image::{DynamicImage, ImageReader};
use ratatui::{
    DefaultTerminal,
    layout::{Constraint, Layout},
    widgets::{Block, Paragraph},
};
use ratatui_image::{StatefulImage, picker::Picker};

const USAGE: &str =
    "Usage: gossip [IMAGE]\n\nOpen the terminal UI and optionally preview a PNG, JPEG, or WebP.";

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let path = args.next();
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    if matches!(
        path.as_deref().and_then(|value| value.to_str()),
        Some("-h" | "--help")
    ) {
        println!("{USAGE}");
        return Ok(());
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("Gossip requires an interactive terminal".into());
    }

    let image = path
        .map(|path| ImageReader::open(path)?.with_guessed_format()?.decode())
        .transpose()?;
    ratatui::run(|terminal| run(terminal, image))
}

fn run(terminal: &mut DefaultTerminal, image: Option<DynamicImage>) -> Result<(), Box<dyn Error>> {
    let mut preview = image
        .map(|image| {
            let picker = Picker::from_query_stdio()?;
            Ok::<_, ratatui_image::errors::Errors>((
                picker.protocol_type(),
                picker.new_resize_protocol(image),
            ))
        })
        .transpose()?;

    loop {
        terminal.draw(|frame| {
            let [content, footer] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
            let block = Block::bordered().title(" Gossip ");
            let inner = block.inner(content);
            frame.render_widget(block, content);

            match &mut preview {
                Some((protocol, image)) => {
                    frame.render_stateful_widget(StatefulImage::default(), inner, image);
                    frame.render_widget(Paragraph::new(format!("{protocol:?}   q Quit")), footer);
                }
                None => {
                    frame.render_widget(
                        Paragraph::new("Preview an image with gossip IMAGE."),
                        inner,
                    );
                    frame.render_widget(Paragraph::new("q Quit"), footer);
                }
            }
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
