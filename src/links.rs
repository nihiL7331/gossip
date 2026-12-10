use std::{borrow::Cow, collections::HashSet, ops::Range};

use crate::helper::Message;

pub struct Link<'a> {
    pub range: Option<Range<usize>>,
    pub target: Cow<'a, str>,
}

pub fn in_message(message: &Message) -> Vec<Link<'_>> {
    let text = &message.text;
    let mut links: Vec<_> = message
        .entities
        .iter()
        .filter(|entity| entity.kind == "link")
        .filter_map(|entity| {
            let target = browser_url(entity.url.as_deref()?)?;
            let range = entity
                .offset
                .zip(entity.length)
                .and_then(|(offset, length)| utf16_range(text, offset, length));
            Some(Link { range, target })
        })
        .collect();
    let entities = links.len();
    let mut start = 0;
    for (end, ch) in text
        .char_indices()
        .chain(std::iter::once((text.len(), '\n')))
    {
        if ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '"' | '`' | '“' | '”')
        {
            let token = &text[start..end];
            let unwrapped = token.trim_start_matches(['(', '[', '{', '\'', '‘']);
            let displayed = trim_end(unwrapped);
            let begin = start + token.len() - unwrapped.len();
            let range = begin..begin + displayed.len();
            if let Some(target) = browser_url(displayed)
                && !links[..entities].iter().any(|link| {
                    link.range
                        .as_ref()
                        .is_some_and(|known| known.start < range.end && range.start < known.end)
                })
            {
                links.push(Link {
                    range: Some(range),
                    target,
                });
            }
            start = end + ch.len_utf8();
        }
    }
    links.sort_by_key(|link| link.range.as_ref().map_or(usize::MAX, |range| range.start));
    if let Some(target) = message
        .link_preview
        .as_ref()
        .and_then(|preview| browser_url(&preview.url))
    {
        links.push(Link {
            range: None,
            target,
        });
    }
    links
}

pub fn unique_targets<'a>(links: &'a [Link<'_>]) -> Vec<&'a str> {
    let mut seen = HashSet::new();
    links
        .iter()
        .map(|link| link.target.as_ref())
        .filter(|target| seen.insert(*target))
        .collect()
}

fn browser_url(value: &str) -> Option<Cow<'_, str>> {
    if value
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '\\' | '<' | '>' | '"'))
    {
        return None;
    }
    let (address, target) = if let Some((scheme, address)) = value.split_once("://")
        && (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
    {
        (address, Cow::Borrowed(value))
    } else if value
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("www."))
    {
        (value, Cow::Owned(format!("https://{value}")))
    } else {
        return None;
    };
    let host = address.split(['/', '?', '#']).next().unwrap_or_default();
    (!host.is_empty() && !host.contains('@') && host.chars().any(char::is_alphanumeric))
        .then_some(target)
}

fn trim_end(mut value: &str) -> &str {
    let pairs = [('(', ')'), ('[', ']'), ('{', '}')];
    let mut excess = [None; 3];
    loop {
        let trimmed = value.trim_end_matches(['.', ',', '!', ';', ':', '\'', '’']);
        let Some(index) = pairs
            .iter()
            .position(|&(_, close)| trimmed.ends_with(close))
        else {
            return trimmed;
        };
        let (open, close) = pairs[index];
        let remaining = excess[index].get_or_insert_with(|| {
            trimmed
                .matches(close)
                .count()
                .saturating_sub(trimmed.matches(open).count())
        });
        if *remaining == 0 {
            return trimmed;
        }
        *remaining -= 1;
        value = &trimmed[..trimmed.len() - 1];
    }
}

fn utf16_range(text: &str, offset: i64, length: i64) -> Option<Range<usize>> {
    if offset < 0 || length <= 0 {
        return None;
    }
    let end = offset.checked_add(length)?;
    let mut units = 0;
    let mut start = None;
    for (index, ch) in text
        .char_indices()
        .chain(std::iter::once((text.len(), '\0')))
    {
        if units == offset {
            start = Some(index);
        }
        if units == end {
            return start.map(|start| start..index);
        }
        if units > end {
            break;
        }
        units += ch.len_utf16() as i64;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_utf16_labels_and_plain_urls_in_display_order() {
        let message: Message = serde_json::from_value(json!({
            "id": 1, "chat_id": 1, "outgoing": false,
            "text": "🙂 docs, (https://example.test/a_(b)), www.example.org!",
            "entities": [{"type": "link", "offset": 3, "length": 4, "url": "https://example.test/docs"}],
            "link_preview": {"url": "https://example.test/docs"}
        })).unwrap();
        let links = in_message(&message);
        assert_eq!(&message.text[links[0].range.clone().unwrap()], "docs");
        assert_eq!(
            unique_targets(&links),
            [
                "https://example.test/docs",
                "https://example.test/a_(b)",
                "https://www.example.org"
            ]
        );
    }

    #[test]
    fn only_http_and_https_addresses_are_passed_to_the_browser() {
        for value in [
            "file:///tmp/file",
            "javascript:alert(1)",
            "https:///path",
            "http://user@example.com",
            "https://example.com\\foo",
        ] {
            assert!(browser_url(value).is_none(), "{value}");
        }
    }
}
