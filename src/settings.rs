use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListState, Paragraph},
};

use crate::appearance::{
    Appearance, Theme, bubble_foreground, color_hex, parse_color, valid_reaction,
};

pub const REACTION_KEYS: usize = 9;

#[derive(Clone, Copy)]
enum Field {
    DefaultTheme,
    ConversationTheme,
    MessengerColors,
    Outgoing,
    Incoming,
    Outline,
    Reaction(usize),
}

impl Field {
    fn all(appearance: &Appearance) -> impl Iterator<Item = Self> {
        [
            Self::DefaultTheme,
            Self::ConversationTheme,
            Self::MessengerColors,
            Self::Outgoing,
            Self::Incoming,
            Self::Outline,
        ]
        .into_iter()
        .chain((0..(appearance.reactions.len() + 1).min(REACTION_KEYS)).map(Self::Reaction))
    }

    fn label(self) -> String {
        match self {
            Self::DefaultTheme => "Default theme".into(),
            Self::ConversationTheme => "This conversation".into(),
            Self::MessengerColors => "Use Messenger colors in inherited chats".into(),
            Self::Outgoing => "Custom outgoing bubble".into(),
            Self::Incoming => "Custom incoming bubble".into(),
            Self::Outline => "Custom media outline".into(),
            Self::Reaction(slot) => format!("Reaction key {}", slot + 1),
        }
    }

    fn value(self, appearance: &Appearance, room: Option<i64>) -> String {
        match self {
            Self::DefaultTheme => appearance.theme.name().into(),
            Self::ConversationTheme => room
                .map_or("No conversation", |room| {
                    appearance
                        .conversation_themes
                        .get(&room)
                        .map_or("Inherit", |theme| theme.name())
                })
                .into(),
            Self::MessengerColors => if appearance.messenger_colors {
                "On"
            } else {
                "Off"
            }
            .into(),
            Self::Outgoing => color_hex(appearance.outgoing_bubble),
            Self::Incoming => color_hex(appearance.incoming_bubble),
            Self::Outline => color_hex(appearance.media_outline),
            Self::Reaction(slot) => appearance
                .reactions
                .get(slot)
                .map_or("Unassigned", String::as_str)
                .into(),
        }
    }
}

pub struct Settings {
    selected: ListState,
    input: Option<String>,
    status: String,
    list: Rect,
    pointer: Option<Position>,
}

impl Settings {
    pub fn new() -> Self {
        Self {
            selected: ListState::default().with_selected(Some(0)),
            input: None,
            status: String::new(),
            list: Rect::default(),
            pointer: None,
        }
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(input) = &mut self.input {
            *input = text
                .trim()
                .chars()
                .filter(|ch| !ch.is_control())
                .take(64)
                .collect();
        }
    }

    pub fn mouse(
        &mut self,
        event: MouseEvent,
        appearance: &mut Appearance,
        room: Option<i64>,
    ) -> bool {
        let position = Position::new(event.column, event.row);
        let previous = self.pointer.replace(position);
        if event.kind == MouseEventKind::Moved {
            return previous != Some(position)
                && (self.list.contains(position)
                    || previous.is_some_and(|point| self.list.contains(point)));
        }
        if self.input.is_some() || !self.list.contains(position) {
            return false;
        }
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let index = self.selected.offset() + usize::from(position.y - self.list.y);
                if index >= Field::all(appearance).count() {
                    return false;
                }
                if self.selected.selected() == Some(index) {
                    self.key(
                        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                        appearance,
                        room,
                    );
                } else {
                    self.selected.select(Some(index));
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let key = if event.kind == MouseEventKind::ScrollUp {
                    KeyCode::Up
                } else {
                    KeyCode::Down
                };
                self.key(KeyEvent::new(key, KeyModifiers::NONE), appearance, room);
            }
            _ => return false,
        }
        true
    }

    pub fn key(&mut self, key: KeyEvent, appearance: &mut Appearance, room: Option<i64>) -> bool {
        let index = self.selected.selected().unwrap_or_default();
        let Some(field) = Field::all(appearance).nth(index) else {
            return false;
        };
        if let Some(input) = &mut self.input {
            match key.code {
                KeyCode::Esc => {
                    self.input = None;
                    self.status.clear();
                }
                KeyCode::Backspace => {
                    input.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.clear()
                }
                KeyCode::Char(ch)
                    if !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) && !ch.is_control()
                        && input.len() < 64 =>
                {
                    input.push(ch)
                }
                KeyCode::Enter if key.kind == KeyEventKind::Press => {
                    if let Some(next) = edit(field, input, appearance) {
                        if self.save(appearance, next) {
                            self.input = None;
                        }
                    } else {
                        self.status = if matches!(field, Field::Reaction(_)) {
                            "Enter one emoji".into()
                        } else {
                            "Enter a color in #RRGGBB format".into()
                        };
                    }
                }
                _ => {}
            }
            return false;
        }
        match key.code {
            KeyCode::Esc => return true,
            KeyCode::Up | KeyCode::Char('k') => self.selected.select(Some(index.saturating_sub(1))),
            KeyCode::Down | KeyCode::Char('j') => self
                .selected
                .select(Some((index + 1).min(Field::all(appearance).count() - 1))),
            KeyCode::Left | KeyCode::Right | KeyCode::Enter if key.kind == KeyEventKind::Press => {
                let mut next = appearance.clone();
                let backwards = key.code == KeyCode::Left;
                match field {
                    Field::DefaultTheme => {
                        let choices = Theme::CHOICES.map(Some);
                        next.theme =
                            cycle(&choices, Some(appearance.theme), backwards).unwrap_or_default();
                    }
                    Field::ConversationTheme => {
                        let Some(id) = room else {
                            return false;
                        };
                        let choices: Vec<_> = std::iter::once(None)
                            .chain(Theme::CHOICES.map(Some))
                            .collect();
                        if let Some(theme) = cycle(
                            &choices,
                            appearance.conversation_themes.get(&id).copied(),
                            backwards,
                        ) {
                            next.conversation_themes.insert(id, theme);
                        } else {
                            next.conversation_themes.remove(&id);
                        }
                    }
                    Field::MessengerColors => next.messenger_colors = !next.messenger_colors,
                    _ if key.code == KeyCode::Enter => {
                        self.input = Some(String::new());
                        self.status.clear();
                        return false;
                    }
                    _ => return false,
                }
                self.save(appearance, next);
            }
            _ => {}
        }
        false
    }

    fn save(&mut self, appearance: &mut Appearance, next: Appearance) -> bool {
        match next.save() {
            Ok(()) => {
                *appearance = next;
                self.status.clear();
                true
            }
            Err(error) => {
                self.status = format!("Couldn’t save settings · {error}");
                false
            }
        }
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        appearance: &Appearance,
        room: Option<i64>,
        room_title: Option<&str>,
    ) {
        let [list, preview, footer] = Layout::vertical([
            Constraint::Min(2),
            Constraint::Length(3),
            Constraint::Length(1),
        ])
        .areas(frame.area());
        self.list = Block::bordered().inner(list);
        let index = self.selected.selected().unwrap_or_default();
        let chrome = appearance.chrome(room);
        let rows = Field::all(appearance).enumerate().map(|(row, field)| {
            let value = self.input.as_ref().filter(|_| row == index).map_or_else(
                || field.value(appearance, room),
                |input| format!("{input}▏"),
            );
            Line::from(vec![
                Span::raw(field.label()),
                Span::raw("   "),
                Span::styled(value, Modifier::BOLD),
            ])
        });
        frame.render_stateful_widget(
            List::new(rows)
                .block(
                    Block::bordered()
                        .style(chrome.panel())
                        .border_style(chrome.border)
                        .title(room_title.map_or_else(
                            || " Appearance & reactions ".into(),
                            |title| format!(" Appearance & reactions · {title} "),
                        )),
                )
                .highlight_symbol("› ")
                .highlight_style(chrome.selection()),
            list,
            &mut self.selected,
        );
        if let Some(position) = self
            .pointer
            .filter(|&position| self.list.contains(position))
        {
            let index = self.selected.offset() + usize::from(position.y - self.list.y);
            if self.selected.selected() != Some(index) && index < Field::all(appearance).count() {
                frame.buffer_mut().set_style(
                    Rect::new(self.list.x, position.y, self.list.width, 1),
                    Style::new().bg(chrome.selected),
                );
            }
        }
        let palette = appearance.palette(room);
        let sample = Line::from(vec![
            Span::styled(
                " Incoming ",
                Style::new()
                    .fg(bubble_foreground(palette.incoming))
                    .bg(palette.incoming),
            ),
            Span::raw("  "),
            Span::styled(
                " Outgoing ",
                Style::new()
                    .fg(bubble_foreground(palette.outgoing))
                    .bg(palette.outgoing),
            ),
            Span::raw("  "),
            Span::styled("┌ Media ┐", Style::new().fg(palette.outline)),
        ]);
        frame.render_widget(
            Paragraph::new(sample).block(
                Block::bordered()
                    .style(chrome.panel())
                    .border_style(chrome.border)
                    .title(" Theme preview "),
            ),
            preview,
        );
        let hint = if !self.status.is_empty() {
            self.status.as_str()
        } else if self.input.is_some() {
            match Field::all(appearance).nth(index) {
                Some(Field::Reaction(_)) => "Type or paste one emoji   Enter Save   Esc Cancel",
                _ => "Type or paste #RRGGBB   Enter Save   Esc Cancel",
            }
        } else {
            match Field::all(appearance).nth(index) {
                Some(Field::DefaultTheme) => "←/→ Cycle preset   ↑/↓ Select   Esc Close",
                Some(Field::ConversationTheme) => {
                    "←/→ Cycle preset or Inherit   ↑/↓ Select   Esc Close"
                }
                Some(Field::MessengerColors) => "Enter Toggle   ↑/↓ Select   Esc Close",
                _ => "Enter Edit   ↑/↓ Select   Esc Close",
            }
        };
        frame.render_widget(
            Paragraph::new(hint).style(chrome.panel().fg(chrome.muted)),
            footer,
        );
    }
}

fn cycle(choices: &[Option<Theme>], current: Option<Theme>, backwards: bool) -> Option<Theme> {
    let index = choices
        .iter()
        .position(|&choice| choice == current)
        .unwrap_or_default();
    let step = if backwards { choices.len() - 1 } else { 1 };
    choices[(index + step) % choices.len()]
}

fn edit(field: Field, input: &str, appearance: &Appearance) -> Option<Appearance> {
    let mut next = appearance.clone();
    match field {
        Field::Outgoing => next.outgoing_bubble = parse_color(input)?,
        Field::Incoming => next.incoming_bubble = parse_color(input)?,
        Field::Outline => next.media_outline = parse_color(input)?,
        Field::Reaction(slot) if valid_reaction(input) => {
            if let Some(existing) = next.reactions.get_mut(slot) {
                *existing = input.into();
            } else {
                next.reactions.push(input.into());
            }
        }
        _ => return None,
    }
    Some(next)
}
