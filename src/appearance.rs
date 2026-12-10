use std::{env, fs, io, path::PathBuf};

use ratatui::style::Color;
use serde::{Deserialize, Deserializer, de::Error};
use unicode_segmentation::UnicodeSegmentation;

pub const OUTGOING_BACKGROUND: Color = Color::Rgb(26, 91, 83);
pub const INCOMING_BACKGROUND: Color = Color::Rgb(49, 56, 69);
pub const DEFAULT_REACTIONS: [&str; 8] = ["👍", "❤️", "😂", "😮", "😢", "😡", "😍", "🔥"];

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Appearance {
    #[serde(deserialize_with = "hex_color")]
    pub outgoing_bubble: Color,
    #[serde(deserialize_with = "hex_color")]
    pub incoming_bubble: Color,
    #[serde(deserialize_with = "hex_color")]
    pub media_outline: Color,
    pub messenger_colors: bool,
    #[serde(deserialize_with = "reaction_palette")]
    pub reactions: Vec<String>,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            outgoing_bubble: OUTGOING_BACKGROUND,
            incoming_bubble: INCOMING_BACKGROUND,
            media_outline: Color::Cyan,
            messenger_colors: true,
            reactions: DEFAULT_REACTIONS.into_iter().map(str::to_owned).collect(),
        }
    }
}

impl Appearance {
    pub fn load() -> io::Result<Self> {
        let Some(root) = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        else {
            return Ok(Self::default());
        };
        let path = root.join("gossip/config.json");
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
}

fn hex_color<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Color, D::Error> {
    let value = String::deserialize(deserializer)?;
    let rgb = value
        .strip_prefix('#')
        .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .and_then(|hex| u32::from_str_radix(hex, 16).ok())
        .ok_or_else(|| D::Error::custom("expected a color in #RRGGBB format"))?;
    Ok(rgb_color(rgb))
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
}
