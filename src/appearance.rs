use std::{collections::BTreeMap, env, fs, io, io::Write, path::PathBuf};

use ratatui::style::{Color, Style};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use unicode_segmentation::UnicodeSegmentation;

pub const OUTGOING_BACKGROUND: Color = Color::Rgb(26, 91, 83);
pub const INCOMING_BACKGROUND: Color = Color::Rgb(49, 56, 69);
pub const DEFAULT_REACTIONS: [&str; 8] = ["👍", "❤️", "😂", "😮", "😢", "😡", "😍", "🔥"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    Custom,
    Dusk,
    Ocean,
    Forest,
    Mocha,
    Gruvbox,
}

impl Theme {
    pub const CHOICES: [Self; 6] = [
        Self::Custom,
        Self::Dusk,
        Self::Ocean,
        Self::Forest,
        Self::Mocha,
        Self::Gruvbox,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Custom => "Custom",
            Self::Dusk => "Dusk",
            Self::Ocean => "Ocean",
            Self::Forest => "Forest",
            Self::Mocha => "Catppuccin Mocha",
            Self::Gruvbox => "Gruvbox Dark",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub outgoing: Color,
    pub incoming: Color,
    pub outline: Color,
}

#[derive(Clone, Copy)]
pub struct Chrome {
    pub canvas: Color,
    pub panel: Color,
    pub selected: Color,
    pub text: Color,
    pub muted: Color,
    pub border: Color,
    pub accent: Color,
}

impl Chrome {
    pub fn panel(self) -> Style {
        Style::new().fg(self.text).bg(self.panel)
    }
    pub fn selection(self) -> Style {
        Style::new().fg(self.text).bg(self.selected)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Appearance {
    #[serde(deserialize_with = "hex_color", serialize_with = "write_hex_color")]
    pub outgoing_bubble: Color,
    #[serde(deserialize_with = "hex_color", serialize_with = "write_hex_color")]
    pub incoming_bubble: Color,
    #[serde(deserialize_with = "hex_color", serialize_with = "write_hex_color")]
    pub media_outline: Color,
    pub theme: Theme,
    pub conversation_themes: BTreeMap<i64, Theme>,
    pub messenger_colors: bool,
    #[serde(deserialize_with = "reaction_palette")]
    pub reactions: Vec<String>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            outgoing_bubble: OUTGOING_BACKGROUND,
            incoming_bubble: INCOMING_BACKGROUND,
            media_outline: rgb_color(0x00ffff),
            theme: Theme::Custom,
            conversation_themes: BTreeMap::new(),
            messenger_colors: true,
            reactions: DEFAULT_REACTIONS.into_iter().map(str::to_owned).collect(),
        }
    }
}

impl Appearance {
    pub fn load() -> io::Result<Self> {
        let Some(path) = config_path() else {
            return Ok(Self::default());
        };
        match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{} ({error})", path.display()),
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let path = config_path().ok_or_else(|| io::Error::other("Set XDG_CONFIG_HOME or HOME"))?;
        let path = match fs::canonicalize(&path) {
            Ok(existing) => existing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => path,
            Err(error) => return Err(error),
        };
        let directory = path.parent().expect("configuration path has a parent");
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    fn active_theme(&self, chat: Option<i64>) -> Theme {
        chat.and_then(|id| self.conversation_themes.get(&id).copied())
            .unwrap_or(self.theme)
    }

    pub fn chrome(&self, chat: Option<i64>) -> Chrome {
        let colors = match self.active_theme(chat) {
            Theme::Custom => [
                0x161b22, 0x202832, 0x354956, 0xd8e3ed, 0xa2b4c5, 0x566879, 0x7ddfc8,
            ],
            Theme::Dusk => [
                0x211c2c, 0x2d233b, 0x49365d, 0xf0dfec, 0xc3abc8, 0x7b6487, 0xe9a9dc,
            ],
            Theme::Ocean => [
                0x12202e, 0x182c40, 0x294965, 0xd8ebfc, 0xa2c2d9, 0x547e9c, 0x77d6ff,
            ],
            Theme::Forest => [
                0x1b241e, 0x243228, 0x3c5143, 0xe1ecdb, 0xb3c6ae, 0x638269, 0xb3df8a,
            ],
            Theme::Mocha => [
                0x1e1e2e, 0x181825, 0x313244, 0xcdd6f4, 0xa6adc8, 0x6c7086, 0xcba6f7,
            ],
            Theme::Gruvbox => [
                0x282828, 0x32302f, 0x504945, 0xebdbb2, 0xbdae93, 0x928374, 0xfabd2f,
            ],
        };
        let [canvas, panel, selected, text, muted, border, accent] = colors.map(rgb_color);
        Chrome {
            canvas,
            panel,
            selected,
            text,
            muted,
            border,
            accent,
        }
    }

    pub fn palette(&self, chat: Option<i64>) -> Palette {
        let (outgoing, incoming, outline) = match self.active_theme(chat) {
            Theme::Custom => {
                return Palette {
                    outgoing: self.outgoing_bubble,
                    incoming: self.incoming_bubble,
                    outline: self.media_outline,
                };
            }
            Theme::Dusk => (0x674978, 0x393246, 0xe9a9dc),
            Theme::Ocean => (0x285a86, 0x243b52, 0x77d6ff),
            Theme::Forest => (0x365a3e, 0x333e35, 0xb3df8a),
            Theme::Mocha => (0x585b70, 0x313244, 0xcba6f7),
            Theme::Gruvbox => (0x665c54, 0x3c3836, 0xfabd2f),
        };
        Palette {
            outgoing: rgb_color(outgoing),
            incoming: rgb_color(incoming),
            outline: rgb_color(outline),
        }
    }

    pub fn use_messenger_color(&self, chat: i64) -> bool {
        self.messenger_colors && !self.conversation_themes.contains_key(&chat)
    }
}

fn config_path() -> Option<PathBuf> {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|root| root.join("gossip/config.json"))
}

fn hex_color<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Color, D::Error> {
    let value = String::deserialize(deserializer)?;
    parse_color(&value).ok_or_else(|| D::Error::custom("expected a color in #RRGGBB format"))
}

fn write_hex_color<S: Serializer>(color: &Color, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&color_hex(*color))
}

pub fn parse_color(value: &str) -> Option<Color> {
    value
        .strip_prefix('#')
        .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .map(rgb_color)
}

pub fn color_hex(color: Color) -> String {
    if let Color::Rgb(r, g, b) = color {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        color.to_string()
    }
}

fn reaction_palette<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let entries = Vec::<String>::deserialize(deserializer)?;
    if entries.is_empty()
        || entries.len() > 32
        || entries.iter().any(|entry| !valid_reaction(entry))
    {
        return Err(D::Error::custom(
            "expected 1 to 32 reaction emojis, one grapheme each",
        ));
    }
    Ok(entries)
}

pub fn valid_reaction(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        && value.graphemes(true).count() == 1
}

pub fn rgb_color(rgb: u32) -> Color {
    let [_, r, g, b] = rgb.to_be_bytes();
    Color::Rgb(r, g, b)
}

pub fn bubble_foreground(background: Color) -> Color {
    match background {
        Color::Rgb(r, g, b)
            if 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b) > 145_000 =>
        {
            Color::Black
        }
        _ => Color::White,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearance_accepts_partial_colors_and_custom_emoji_clusters() {
        let appearance: Appearance =
            serde_json::from_str(r##"{"outgoing_bubble":"#aa55bb","reactions":["🫶🏽","🇵🇱"]}"##)
                .unwrap();
        assert_eq!(appearance.outgoing_bubble, Color::Rgb(170, 85, 187));
        assert_eq!(appearance.incoming_bubble, INCOMING_BACKGROUND);
        assert_eq!(appearance.reactions, ["🫶🏽", "🇵🇱"]);
        assert!(!valid_reaction("👍👍"));
    }

    #[test]
    fn saved_conversation_themes_override_only_the_selected_chat() {
        let appearance = Appearance {
            theme: Theme::Dusk,
            conversation_themes: BTreeMap::from([(1, Theme::Forest), (-1, Theme::Custom)]),
            ..Appearance::default()
        };
        let data = serde_json::to_string(&appearance).unwrap();
        let saved: Appearance = serde_json::from_str(&data).unwrap();
        assert_eq!(saved.palette(Some(1)).outgoing, rgb_color(0x365a3e));
        assert_eq!(saved.palette(Some(-1)).outgoing, OUTGOING_BACKGROUND);
        assert_eq!(saved.palette(Some(2)).outgoing, rgb_color(0x674978));
        assert!(!saved.use_messenger_color(1));
        assert!(saved.use_messenger_color(2));
    }
}
