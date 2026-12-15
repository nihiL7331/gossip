pub mod browser_login;
pub mod browser_sessions;
pub mod server;

use std::{collections::BTreeMap, error::Error, fmt, io};

use crate::helper::Network;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    Browser(Option<Network>),
    Manual(Network),
}

impl fmt::Debug for AuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Browser(None) => write!(f, "Browser(None)"),
            Self::Browser(Some(network)) => write!(f, "Browser({})", network.name()),
            Self::Manual(network) => write!(f, "Manual({})", network.name()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DetectedSession {
    pub id: String,
    pub browser: String,
    pub profile: String,
    pub account_id: String,
    pub cookie_count: usize,
    pub cookie_header: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CookieEntry {
    pub host: String,
    pub name: String,
    pub value: String,
    pub last_updated: i64,
}

#[derive(Clone, Copy)]
pub struct NetworkCookieSpec {
    pub title: &'static str,
    pub domains: &'static [&'static str],
    pub preferred_domain: &'static str,
    pub required_keys: &'static [&'static str],
    pub account_id_key: &'static str,
    pub login_url: &'static str,
}

pub fn network_spec(network: Network) -> Option<NetworkCookieSpec> {
    match network {
        Network::Messenger => Some(NetworkCookieSpec {
            title: "Facebook Messenger",
            domains: &[
                ".facebook.com",
                "facebook.com",
                "www.facebook.com",
                ".messenger.com",
                "messenger.com",
                "www.messenger.com",
            ],
            preferred_domain: ".messenger.com",
            required_keys: &["c_user", "xs", "datr"],
            account_id_key: "c_user",
            login_url: "https://www.messenger.com/",
        }),
        Network::Instagram => Some(NetworkCookieSpec {
            title: "Instagram",
            domains: &[".instagram.com", "instagram.com", "www.instagram.com"],
            preferred_domain: ".instagram.com",
            required_keys: &["sessionid", "ds_user_id", "csrftoken"],
            account_id_key: "ds_user_id",
            login_url: "https://www.instagram.com/accounts/login/",
        }),
        Network::Other => None,
    }
}

pub fn is_valid_cookie_part(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|ch| ch.is_control() || ch == ';')
}

pub fn build_cookie_header(
    network: Network,
    entries: &[CookieEntry],
) -> Option<(String, String, usize)> {
    let spec = network_spec(network)?;
    let mut selected: BTreeMap<&str, (&str, i64, bool)> = BTreeMap::new();

    for entry in entries {
        let host = entry.host.trim().to_ascii_lowercase();
        if !spec.domains.iter().any(|domain| *domain == host) {
            continue;
        }
        let name = entry.name.trim();
        let value = entry.value.trim();
        if !is_valid_cookie_part(name) || !is_valid_cookie_part(value) || name.contains('=') {
            continue;
        }
        let is_preferred = host == spec.preferred_domain;
        let replace = match selected.get(name) {
            None => true,
            Some((_, prev_ts, prev_pref)) => {
                entry.last_updated > *prev_ts
                    || (entry.last_updated == *prev_ts && is_preferred && !*prev_pref)
            }
        };
        if replace {
            selected.insert(name, (value, entry.last_updated, is_preferred));
        }
    }

    for &required in spec.required_keys {
        if !selected.contains_key(required) {
            return None;
        }
    }

    let account_id = selected.get(spec.account_id_key)?.0;
    if !account_id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }

    let count = selected.len();
    let header = selected
        .into_iter()
        .map(|(name, (value, _, _))| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");

    Some((account_id.to_owned(), header, count))
}

pub fn parse_manual_cookies(network: Network, raw: &str) -> Result<String, String> {
    let spec = network_spec(network).ok_or_else(|| "Unsupported network".to_owned())?;
    let trimmed = raw.trim();
    let without_prefix = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim();

    if without_prefix.is_empty() {
        return Err("Paste a Cookie header string first.".to_owned());
    }

    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    for segment in without_prefix.split(';') {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let Some((name, value)) = segment.split_once('=') else {
            return Err("Cookies must be semicolon-separated name=value pairs.".to_owned());
        };
        let name = name.trim();
        let value = value.trim();
        if !is_valid_cookie_part(name) || !is_valid_cookie_part(value) {
            return Err(format!("Invalid cookie entry for `{name}`."));
        }
        pairs.insert(name.to_owned(), value.to_owned());
    }

    let missing: Vec<&str> = spec
        .required_keys
        .iter()
        .copied()
        .filter(|key| !pairs.contains_key(*key))
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "Missing required {} cookies: {}",
            spec.title,
            missing.join(", ")
        ));
    }

    let header = pairs
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    Ok(header)
}

pub fn random_hex(bytes: usize) -> io::Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|error| io::Error::other(error.to_string()))?;
    let mut out = String::with_capacity(bytes * 2);
    for byte in buf {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

pub async fn authenticate(mode: AuthMode) -> Result<Vec<(Network, String)>, Box<dyn Error>> {
    match mode {
        AuthMode::Manual(network) => {
            let prompt = format!("{} browser cookies (hidden): ", network.name());
            let cookies = rpassword::prompt_password(prompt)?;
            Ok(vec![(network, cookies)])
        }
        AuthMode::Browser(target) => server::run_auth_server(target).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_messenger_cookie_header_with_recency_and_preferred_domain() {
        let entries = vec![
            CookieEntry {
                host: ".facebook.com".into(),
                name: "c_user".into(),
                value: "123456".into(),
                last_updated: 100,
            },
            CookieEntry {
                host: ".facebook.com".into(),
                name: "xs".into(),
                value: "old_xs".into(),
                last_updated: 100,
            },
            CookieEntry {
                host: ".messenger.com".into(),
                name: "xs".into(),
                value: "new_xs".into(),
                last_updated: 100,
            },
            CookieEntry {
                host: ".messenger.com".into(),
                name: "datr".into(),
                value: "datr_val".into(),
                last_updated: 100,
            },
            CookieEntry {
                host: ".evil.com".into(),
                name: "c_user".into(),
                value: "999999".into(),
                last_updated: 999,
            },
        ];

        let (account, header, count) = build_cookie_header(Network::Messenger, &entries).unwrap();
        assert_eq!(account, "123456");
        assert_eq!(count, 3);
        assert_eq!(header, "c_user=123456; datr=datr_val; xs=new_xs");
    }

    #[test]
    fn rejects_incomplete_or_non_numeric_account_cookies() {
        let incomplete = vec![CookieEntry {
            host: ".instagram.com".into(),
            name: "sessionid".into(),
            value: "abc".into(),
            last_updated: 10,
        }];
        assert!(build_cookie_header(Network::Instagram, &incomplete).is_none());

        let non_numeric_id = vec![
            CookieEntry {
                host: ".instagram.com".into(),
                name: "sessionid".into(),
                value: "abc".into(),
                last_updated: 10,
            },
            CookieEntry {
                host: ".instagram.com".into(),
                name: "ds_user_id".into(),
                value: "not_digits".into(),
                last_updated: 10,
            },
            CookieEntry {
                host: ".instagram.com".into(),
                name: "csrftoken".into(),
                value: "xyz".into(),
                last_updated: 10,
            },
        ];
        assert!(build_cookie_header(Network::Instagram, &non_numeric_id).is_none());
    }

    #[test]
    fn parses_manual_cookies_with_optional_prefix_and_reports_missing_keys() {
        let ok = parse_manual_cookies(
            Network::Instagram,
            "Cookie: sessionid=s1; ds_user_id=42; csrftoken=c1; extra=ok",
        )
        .unwrap();
        assert_eq!(ok, "csrftoken=c1; ds_user_id=42; extra=ok; sessionid=s1");

        let err = parse_manual_cookies(Network::Messenger, "c_user=1; xs=2").unwrap_err();
        assert!(err.contains("datr"));
    }
}
