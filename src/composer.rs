use std::collections::VecDeque;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{appearance::Chrome, clipboard::Attachment, photos::Photos};

const SEND_LIMIT: usize = 64 * 1024;
const MAX_IMAGES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Send {
    Request(u64),
    Message(i64),
}

pub struct ReplyTarget {
    pub message_id: i64,
    pub preview: String,
}

#[derive(Default)]
pub struct Composer {
    text: String,
    cursor: usize,
    pub sending: Option<Send>,
    pub error: Option<String>,
    pub reply_to: Option<ReplyTarget>,
    pub attachments: VecDeque<Attachment>,
}

impl Composer {
    pub fn at_start(&self) -> bool {
        self.cursor == 0
    }

    pub fn edit(&mut self, key: KeyEvent) {
        if self.sending.is_some() {
            return;
        }
        match key.code {
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.reply_to = None;
                self.error = None;
            }
            KeyCode::Char('x') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.attachments.pop_back().is_some() {
                    self.error = None;
                }
            }
            KeyCode::Left => self.cursor = self.previous(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace if self.cursor > 0 => self.remove(self.previous(), self.cursor),
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.remove(self.cursor, self.next())
            }
            KeyCode::Char(ch)
                if !key.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) && !ch.is_control() =>
            {
                self.insert(ch.encode_utf8(&mut [0; 4]));
            }
            _ => {}
        }
    }

    pub fn paste(&mut self, text: &str) {
        if self.sending.is_none() {
            let single_line: String = text
                .chars()
                .filter_map(|ch| match ch {
                    '\r' => None,
                    '\n' | '\t' => Some(' '),
                    ch if ch.is_control() => None,
                    ch => Some(ch),
                })
                .take(SEND_LIMIT + 1)
                .collect();
            self.insert(&single_line);
        }
    }

    pub fn message(&self) -> Option<&str> {
        (self.sending.is_none() && !self.text.trim().is_empty()).then_some(self.text.as_str())
    }

    pub fn attach(&mut self, attachment: Attachment) {
        if self.attachments.len() == MAX_IMAGES {
            self.error = Some(format!("Attach up to {MAX_IMAGES} images at a time"));
            return;
        }
        self.attachments.push_back(attachment);
        self.error = None;
    }

    pub fn fail(&mut self, error: String) {
        self.sending = None;
        self.error = Some(error);
    }

    pub fn draw(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        editing: bool,
        photos: &mut Photos,
        chrome: Chrome,
    ) {
        let title = if self.sending.is_some() {
            " Sending… ".into()
        } else if !self.attachments.is_empty() {
            format!(" Attached images ({}) ", self.attachments.len())
        } else if self.reply_to.is_some() {
            " Reply ".into()
        } else {
            " Message ".into()
        };
        let block = Block::bordered()
            .style(chrome.panel())
            .border_style(if editing {
                chrome.accent
            } else {
                chrome.border
            })
            .title(title);
        let mut inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.is_empty() {
            return;
        }

        if let Some(reply) = &self.reply_to
            && inner.height > 1
        {
            frame.render_widget(
                Paragraph::new(Line::styled(format!("↪ {}", reply.preview), Modifier::DIM)),
                Rect::new(inner.x, inner.y, inner.width, 1),
            );
            inner.y += 1;
            inner.height -= 1;
        }
        if !self.attachments.is_empty() && inner.height >= 3 {
            photos.draw_draft_images(
                frame,
                Rect::new(inner.x, inner.y, inner.width, 2),
                &self.attachments,
            );
            inner.y += 2;
            inner.height -= 2;
        }

        if self.text.is_empty() && self.attachments.is_empty() && !editing {
            frame.render_widget(Paragraph::new("Press Enter to write"), inner);
            return;
        }

        let mut start = self.cursor;
        let mut cursor_column = 0;
        for (index, grapheme) in self.text[..self.cursor].grapheme_indices(true).rev() {
            let width = Span::raw(grapheme).width();
            if cursor_column + width >= usize::from(inner.width) {
                break;
            }
            start = index;
            cursor_column += width;
        }
        frame.render_widget(Paragraph::new(&self.text[start..]), inner);
        if editing && self.sending.is_none() {
            frame.set_cursor_position((inner.x + cursor_column as u16, inner.y));
        }
    }

    fn insert(&mut self, value: &str) {
        if self.text.len() + value.len() > SEND_LIMIT {
            self.error = Some("Message is too long".into());
            return;
        }
        self.text.insert_str(self.cursor, value);
        self.set_cursor(self.cursor + value.len());
        self.error = None;
    }

    fn remove(&mut self, start: usize, end: usize) {
        self.text.replace_range(start..end, "");
        self.set_cursor(start);
        self.error = None;
    }

    fn previous(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(index, _)| index)
    }

    fn next(&self) -> usize {
        self.text[self.cursor..]
            .graphemes(true)
            .next()
            .map_or(self.cursor, |grapheme| self.cursor + grapheme.len())
    }

    fn set_cursor(&mut self, position: usize) {
        self.cursor = self
            .text
            .grapheme_indices(true)
            .find(|(index, _)| *index >= position)
            .map_or(self.text.len(), |(index, _)| index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_preserves_graphemes_and_keeps_pasted_text_on_one_line() {
        let mut composer = Composer::default();
        composer.paste("A👩‍💻B\r\nC");
        composer.edit(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        composer.edit(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        composer.edit(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        composer.edit(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT));
        assert_eq!(composer.message(), Some("A!B C"));
    }

    #[test]
    fn clearing_the_quote_keeps_the_draft() {
        let mut composer = Composer {
            reply_to: Some(ReplyTarget {
                message_id: 12,
                preview: "Question".into(),
            }),
            ..Composer::default()
        };
        composer.paste("My draft");
        composer.edit(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));

        assert!(composer.reply_to.is_none());
        assert_eq!(composer.message(), Some("My draft"));
    }
}
