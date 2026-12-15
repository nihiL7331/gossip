use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use aes::Aes128;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use hmac::Hmac;
use pbkdf2::pbkdf2;
use rusqlite::{Connection, params_from_iter};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256};

use super::{CookieEntry, DetectedSession, build_cookie_header, network_spec, random_hex};
use crate::helper::Network;

type Aes128CbcDec = cbc::Decryptor<Aes128>;

const CHROMIUM_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;
const CHROMIUM_SALT: &[u8] = b"saltysalt";
const CHROMIUM_IV: [u8; 16] = [b' '; 16];
const SECRET_TOOL_TIMEOUT: Duration = Duration::from_secs(2);

struct ChromiumRoot {
    browser: &'static str,
    path: PathBuf,
    keyring_apps: &'static [&'static str],
    qtwebengine: bool,
}

struct GeckoRoot {
    browser: &'static str,
    path: PathBuf,
}

fn xdg_config_home(home: &Path) -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
}

fn xdg_data_home(home: &Path) -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".local/share"))
}

fn chromium_roots(home: &Path) -> Vec<ChromiumRoot> {
    let config = xdg_config_home(home);
    let data = xdg_data_home(home);
    vec![
        ChromiumRoot {
            browser: "Helium",
            path: config.join("net.imput.helium"),
            keyring_apps: &["helium", "chromium", "chrome"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Google Chrome",
            path: config.join("google-chrome"),
            keyring_apps: &["chrome", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Google Chrome Beta",
            path: config.join("google-chrome-beta"),
            keyring_apps: &["chrome", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Google Chrome Unstable",
            path: config.join("google-chrome-unstable"),
            keyring_apps: &["chrome", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Chrome for Testing",
            path: config.join("google-chrome-for-testing"),
            keyring_apps: &["chrome", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Google Chrome (Flatpak)",
            path: home.join(".var/app/com.google.Chrome/config/google-chrome"),
            keyring_apps: &["chrome", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Chromium",
            path: config.join("chromium"),
            keyring_apps: &["chromium", "chrome"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Chromium (Snap)",
            path: home.join("snap/chromium/common/chromium"),
            keyring_apps: &["chromium", "chrome"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Chromium (Flatpak)",
            path: home.join(".var/app/org.chromium.Chromium/config/chromium"),
            keyring_apps: &["chromium", "chrome"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Ungoogled Chromium (Flatpak)",
            path: home
                .join(".var/app/io.github.ungoogled_software.ungoogled_chromium/config/chromium"),
            keyring_apps: &["chromium", "chrome"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Brave",
            path: config.join("BraveSoftware/Brave-Browser"),
            keyring_apps: &["brave", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Brave (Flatpak)",
            path: home.join(".var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser"),
            keyring_apps: &["brave", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Vivaldi",
            path: config.join("vivaldi"),
            keyring_apps: &["vivaldi", "chromium", "chrome"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Microsoft Edge",
            path: config.join("microsoft-edge"),
            keyring_apps: &["microsoft-edge", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Opera",
            path: config.join("opera"),
            keyring_apps: &["opera", "chromium", "chrome"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Thorium",
            path: config.join("thorium"),
            keyring_apps: &["thorium", "chromium"],
            qtwebengine: false,
        },
        ChromiumRoot {
            browser: "Qutebrowser",
            path: data.join("qutebrowser/webengine"),
            keyring_apps: &["chromium", "chrome", "qutebrowser"],
            qtwebengine: true,
        },
    ]
}

fn gecko_roots(home: &Path) -> Vec<GeckoRoot> {
    let config = xdg_config_home(home);
    vec![
        GeckoRoot {
            browser: "Firefox",
            path: config.join("mozilla/firefox"),
        },
        GeckoRoot {
            browser: "Firefox",
            path: home.join(".mozilla/firefox"),
        },
        GeckoRoot {
            browser: "Firefox (Snap)",
            path: home.join("snap/firefox/common/.mozilla/firefox"),
        },
        GeckoRoot {
            browser: "Firefox (Flatpak)",
            path: home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"),
        },
        GeckoRoot {
            browser: "Zen",
            path: home.join(".zen"),
        },
        GeckoRoot {
            browser: "Zen",
            path: config.join("zen"),
        },
        GeckoRoot {
            browser: "Zen (Flatpak)",
            path: home.join(".var/app/app.zen_browser.zen/.zen"),
        },
        GeckoRoot {
            browser: "LibreWolf",
            path: home.join(".librewolf"),
        },
        GeckoRoot {
            browser: "LibreWolf (Flatpak)",
            path: home.join(".var/app/io.gitlab.librewolf-community/.librewolf"),
        },
        GeckoRoot {
            browser: "Floorp",
            path: home.join(".floorp"),
        },
        GeckoRoot {
            browser: "Floorp (Flatpak)",
            path: home.join(".var/app/one.ablaze.floorp/.floorp"),
        },
        GeckoRoot {
            browser: "Waterfox",
            path: home.join(".waterfox"),
        },
    ]
}

pub fn detect_sessions(network: Network) -> Vec<DetectedSession> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    let mut seen_accounts: HashSet<(String, String, String)> = HashSet::new();
    let mut keyring_cache: HashMap<String, Vec<Vec<u8>>> = HashMap::new();

    for root in chromium_roots(&home) {
        if !root.path.is_dir() {
            continue;
        }
        let profile_names = read_chromium_profile_names(&root.path);
        let candidates = collect_chromium_dbs(&root.path, root.qtwebengine, &profile_names);
        for (profile, db_path) in candidates {
            let entries = read_chromium_cookies_db_cached(
                &db_path,
                network,
                root.keyring_apps,
                &mut keyring_cache,
            );
            push_session(
                network,
                root.browser,
                &profile,
                &entries,
                &mut seen_accounts,
                &mut sessions,
            );
        }
    }

    for root in gecko_roots(&home) {
        if !root.path.is_dir() {
            continue;
        }
        let profile_names = read_gecko_profile_names(&root.path);
        let Ok(dir_entries) = fs::read_dir(&root.path) else {
            continue;
        };
        let mut profiles: Vec<(String, PathBuf)> = Vec::new();
        for entry in dir_entries.flatten() {
            let dir_path = entry.path();
            if !dir_path.is_dir() {
                continue;
            }
            let db_path = dir_path.join("cookies.sqlite");
            if db_path.is_file() {
                let folder = entry.file_name().to_string_lossy().into_owned();
                let profile = profile_names.get(&folder).cloned().unwrap_or(folder);
                profiles.push((profile, db_path));
            }
        }
        profiles.sort_by(|a, b| a.0.cmp(&b.0));
        for (profile, db_path) in profiles {
            let entries = read_firefox_cookies_db(&db_path, network);
            push_session(
                network,
                root.browser,
                &profile,
                &entries,
                &mut seen_accounts,
                &mut sessions,
            );
        }
    }

    sessions
}

fn push_session(
    network: Network,
    browser: &str,
    profile: &str,
    entries: &[CookieEntry],
    seen_accounts: &mut HashSet<(String, String, String)>,
    sessions: &mut Vec<DetectedSession>,
) {
    let Some((account_id, cookie_header, cookie_count)) = build_cookie_header(network, entries)
    else {
        return;
    };
    let key = (browser.to_owned(), profile.to_owned(), account_id.clone());
    if !seen_accounts.insert(key) {
        return;
    }
    let id = random_hex(12).map_or_else(
        |_| format!("sess_{}", sessions.len() + 1),
        |hex| format!("sess_{hex}"),
    );
    sessions.push(DetectedSession {
        id,
        browser: browser.to_owned(),
        profile: profile.to_owned(),
        account_id,
        cookie_count,
        cookie_header,
    });
}

fn read_chromium_profile_names(root: &Path) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(root.join("Local State")) else {
        return names;
    };
    let Ok(json) = serde_json::from_str::<Value>(&raw) else {
        return names;
    };
    let Some(cache) = json
        .get("profile")
        .and_then(|profile| profile.get("info_cache"))
        .and_then(Value::as_object)
    else {
        return names;
    };
    for (dir_name, info) in cache {
        if let Some(name) = info.get("name").and_then(Value::as_str)
            && !name.trim().is_empty()
        {
            names.insert(dir_name.clone(), name.trim().to_owned());
        }
    }
    names
}

fn collect_chromium_dbs(
    root: &Path,
    qtwebengine: bool,
    profile_names: &BTreeMap<String, String>,
) -> Vec<(String, PathBuf)> {
    let mut dbs = Vec::new();
    if qtwebengine {
        let db = root.join("Cookies");
        if db.is_file() {
            dbs.push(("Default".to_owned(), db));
        }
        return dbs;
    }

    let Ok(entries) = fs::read_dir(root) else {
        return dbs;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().into_owned();
        if folder != "Default"
            && !folder.starts_with("Profile ")
            && !profile_names.contains_key(&folder)
        {
            continue;
        }
        let label = profile_names
            .get(&folder)
            .cloned()
            .unwrap_or_else(|| folder.clone());
        let network_db = dir.join("Network/Cookies");
        let root_db = dir.join("Cookies");
        if network_db.is_file() {
            dbs.push((label, network_db));
        } else if root_db.is_file() {
            dbs.push((label, root_db));
        }
    }
    dbs.sort_by(|a, b| a.0.cmp(&b.0));
    dbs
}

fn read_gecko_profile_names(root: &Path) -> BTreeMap<String, String> {
    let mut names = BTreeMap::new();
    let Ok(raw) = fs::read_to_string(root.join("profiles.ini")) else {
        return names;
    };
    let mut current_name: Option<String> = None;
    let mut current_path: Option<String> = None;
    let mut is_relative = true;
    for line in raw.lines().chain(std::iter::once("[")) {
        let line = line.trim();
        if line.starts_with('[') {
            if let (Some(name), Some(path)) = (current_name.take(), current_path.take())
                && is_relative
            {
                let folder = Path::new(&path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&path)
                    .to_owned();
                names.insert(folder, name);
            }
            is_relative = true;
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "Name" => current_name = Some(value.trim().to_owned()),
                "Path" => current_path = Some(value.trim().to_owned()),
                "IsRelative" => is_relative = value.trim() == "1",
                _ => {}
            }
        }
    }
    names
}

fn copy_sqlite_to_temp(db_path: &Path) -> Option<(tempfile::TempDir, PathBuf)> {
    let temp = tempfile::tempdir().ok()?;
    let file_name = db_path.file_name()?.to_str()?;
    let dest = temp.path().join(file_name);
    fs::copy(db_path, &dest).ok()?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let sibling_name = format!("{file_name}{suffix}");
        let sibling = db_path.with_file_name(&sibling_name);
        if sibling.is_file() {
            let _ = fs::copy(sibling, temp.path().join(sibling_name));
        }
    }
    Some((temp, dest))
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

pub fn read_chromium_cookies_db(
    db_path: &Path,
    network: Network,
    keyring_apps: &[&str],
) -> Vec<CookieEntry> {
    let mut cache = HashMap::new();
    read_chromium_cookies_db_cached(db_path, network, keyring_apps, &mut cache)
}

fn read_chromium_cookies_db_cached(
    db_path: &Path,
    network: Network,
    keyring_apps: &[&str],
    keyring_cache: &mut HashMap<String, Vec<Vec<u8>>>,
) -> Vec<CookieEntry> {
    let Some(spec) = network_spec(network) else {
        return Vec::new();
    };
    let Some((_temp, temp_db)) = copy_sqlite_to_temp(db_path) else {
        return Vec::new();
    };
    let Ok(conn) = Connection::open(&temp_db) else {
        return Vec::new();
    };

    let meta_version: i64 = conn
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'version'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);

    let placeholders = vec!["?"; spec.domains.len()].join(", ");
    let query = format!(
        "SELECT host_key, name, value, encrypted_value, expires_utc, last_access_utc \
         FROM cookies WHERE host_key IN ({placeholders})"
    );
    let Ok(mut stmt) = conn.prepare(&query) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params_from_iter(spec.domains.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Vec<u8>>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
        ))
    }) else {
        return Vec::new();
    };

    let min_expiry = now_unix_secs()
        .saturating_add(CHROMIUM_EPOCH_OFFSET_SECS)
        .saturating_mul(1_000_000);

    let peanuts_key = derive_chromium_key(b"peanuts");
    let mut v11_keys: Option<Vec<[u8; 16]>> = None;
    let mut winning_v11_key: Option<[u8; 16]> = None;
    let mut entries = Vec::new();

    for row in rows.flatten() {
        let (host_key, name, plain_value, encrypted_value, expires_utc, last_access_utc) = row;
        if expires_utc != 0 && expires_utc <= min_expiry {
            continue;
        }
        let value = if !plain_value.is_empty() {
            plain_value
        } else if encrypted_value.starts_with(b"v10") {
            let ciphertext = &encrypted_value[3..];
            match decrypt_chromium_value(&peanuts_key, ciphertext, &host_key, meta_version) {
                Some(decrypted) => decrypted,
                None => continue,
            }
        } else if encrypted_value.starts_with(b"v11") {
            let ciphertext = &encrypted_value[3..];
            if let Some(key) = winning_v11_key {
                match decrypt_chromium_value(&key, ciphertext, &host_key, meta_version) {
                    Some(decrypted) => decrypted,
                    None => continue,
                }
            } else {
                let candidates = v11_keys.get_or_insert_with(|| {
                    candidate_v11_keys(keyring_apps, keyring_cache, peanuts_key)
                });
                let mut matched = None;
                for &key in candidates.iter() {
                    if let Some(decrypted) =
                        decrypt_chromium_value(&key, ciphertext, &host_key, meta_version)
                    {
                        winning_v11_key = Some(key);
                        matched = Some(decrypted);
                        break;
                    }
                }
                match matched {
                    Some(decrypted) => decrypted,
                    None => continue,
                }
            }
        } else {
            continue;
        };

        entries.push(CookieEntry {
            host: host_key,
            name,
            value,
            last_updated: last_access_utc,
        });
    }

    entries
}

pub fn read_firefox_cookies_db(db_path: &Path, network: Network) -> Vec<CookieEntry> {
    let Some(spec) = network_spec(network) else {
        return Vec::new();
    };
    let Some((_temp, temp_db)) = copy_sqlite_to_temp(db_path) else {
        return Vec::new();
    };
    let Ok(conn) = Connection::open(&temp_db) else {
        return Vec::new();
    };

    let placeholders = vec!["?"; spec.domains.len()].join(", ");
    let query = format!(
        "SELECT host, name, value, expiry, lastAccessed \
         FROM moz_cookies WHERE host IN ({placeholders})"
    );
    let Ok(mut stmt) = conn.prepare(&query) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map(params_from_iter(spec.domains.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
        ))
    }) else {
        return Vec::new();
    };

    let now = now_unix_secs();
    let mut entries = Vec::new();
    for row in rows.flatten() {
        let (host, name, value, expiry, last_accessed) = row;
        if expiry != 0 && expiry <= now {
            continue;
        }
        entries.push(CookieEntry {
            host,
            name,
            value,
            last_updated: last_accessed,
        });
    }
    entries
}

pub fn derive_chromium_key(password: &[u8]) -> [u8; 16] {
    let mut key = [0u8; 16];
    let _ = pbkdf2::<Hmac<Sha1>>(password, CHROMIUM_SALT, 1, &mut key);
    key
}

pub fn decrypt_chromium_value(
    key: &[u8; 16],
    ciphertext: &[u8],
    host_key: &str,
    meta_version: i64,
) -> Option<String> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return None;
    }
    let mut buf = ciphertext.to_vec();
    let plaintext = Aes128CbcDec::new_from_slices(key, &CHROMIUM_IV)
        .ok()?
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .ok()?;

    let payload = if meta_version >= 24 {
        if plaintext.len() < 32 {
            return None;
        }
        let expected = Sha256::digest(host_key.as_bytes());
        if plaintext[..32] != expected[..] {
            return None;
        }
        &plaintext[32..]
    } else {
        plaintext
    };

    let text = std::str::from_utf8(payload).ok()?;
    if text.chars().any(|ch| ch.is_control()) {
        return None;
    }
    Some(text.to_owned())
}

fn candidate_v11_keys(
    keyring_apps: &[&str],
    keyring_cache: &mut HashMap<String, Vec<Vec<u8>>>,
    peanuts_key: [u8; 16],
) -> Vec<[u8; 16]> {
    let mut keys = Vec::new();
    for &app in keyring_apps {
        let secrets = keyring_cache
            .entry(app.to_owned())
            .or_insert_with(|| lookup_secret_tool(app));
        for secret in secrets {
            let derived = derive_chromium_key(secret);
            if !keys.contains(&derived) {
                keys.push(derived);
            }
        }
    }
    if !keys.contains(&peanuts_key) {
        keys.push(peanuts_key);
    }
    keys
}

fn lookup_secret_tool(app: &str) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for args in [
        [
            "lookup",
            "xdg:schema",
            "chrome_libsecret_os_crypt_password_v2",
            "application",
            app,
        ]
        .as_slice(),
        ["lookup", "application", app].as_slice(),
    ] {
        if let Some(secret) = run_secret_tool(args)
            && !found.contains(&secret)
        {
            found.push(secret);
        }
    }
    found
}

fn run_secret_tool(args: &[&str]) -> Option<Vec<u8>> {
    let mut child = Command::new("secret-tool")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + SECRET_TOOL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let output = child.wait_with_output().ok()?;
                let mut value = output.stdout;
                while matches!(value.last(), Some(b'\n' | b'\r')) {
                    value.pop();
                }
                return (!value.is_empty()).then_some(value);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};

    use super::*;

    type Aes128CbcEnc = cbc::Encryptor<Aes128>;

    fn encrypt_chromium(
        password: &[u8],
        prefix: &[u8],
        host_key: &str,
        value: &str,
        v24: bool,
    ) -> Vec<u8> {
        let key = derive_chromium_key(password);
        let mut plaintext = Vec::new();
        if v24 {
            plaintext.extend_from_slice(&Sha256::digest(host_key.as_bytes()));
        }
        plaintext.extend_from_slice(value.as_bytes());
        let mut buf = vec![0u8; plaintext.len() + 16];
        buf[..plaintext.len()].copy_from_slice(&plaintext);
        let encrypted = Aes128CbcEnc::new_from_slices(&key, &CHROMIUM_IV)
            .unwrap()
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
            .unwrap()
            .to_vec();
        let mut out = prefix.to_vec();
        out.extend_from_slice(&encrypted);
        out
    }

    #[test]
    fn decrypts_v10_and_v11_chromium_cookies_including_v24_hash_prefix() {
        let v10_blob = encrypt_chromium(b"peanuts", b"v10", ".instagram.com", "sess_abc", true);
        let peanuts = derive_chromium_key(b"peanuts");
        assert_eq!(
            decrypt_chromium_value(&peanuts, &v10_blob[3..], ".instagram.com", 24).as_deref(),
            Some("sess_abc")
        );
        assert!(decrypt_chromium_value(&peanuts, &v10_blob[3..], ".facebook.com", 24).is_none());

        let v11_blob = encrypt_chromium(b"ring-secret", b"v11", ".messenger.com", "xs_xyz", false);
        let ring_key = derive_chromium_key(b"ring-secret");
        assert_eq!(
            decrypt_chromium_value(&ring_key, &v11_blob[3..], ".messenger.com", 20).as_deref(),
            Some("xs_xyz")
        );
    }

    #[test]
    fn reads_synthetic_chromium_db_with_v24_encryption_and_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("Cookies");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE meta(key TEXT NOT NULL PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta(key, value) VALUES ('version', '24');
             CREATE TABLE cookies(
                host_key TEXT NOT NULL,
                name TEXT NOT NULL,
                value TEXT NOT NULL,
                encrypted_value BLOB NOT NULL,
                expires_utc INTEGER NOT NULL,
                last_access_utc INTEGER NOT NULL
             );",
        )
        .unwrap();

        let future = (now_unix_secs() + CHROMIUM_EPOCH_OFFSET_SECS + 3600) * 1_000_000;
        let past = (now_unix_secs() + CHROMIUM_EPOCH_OFFSET_SECS - 3600) * 1_000_000;
        for (host, name, val, exp, ts) in [
            (".messenger.com", "c_user", "100200300", future, 50),
            (".messenger.com", "xs", "secret_xs", future, 50),
            (".facebook.com", "datr", "secret_datr", 0, 40),
            (".messenger.com", "expired", "stale", past, 99),
        ] {
            let blob = encrypt_chromium(b"peanuts", b"v10", host, val, true);
            conn.execute(
                "INSERT INTO cookies(host_key, name, value, encrypted_value, expires_utc, last_access_utc) VALUES (?1, ?2, '', ?3, ?4, ?5)",
                rusqlite::params![host, name, blob, exp, ts],
            )
            .unwrap();
        }
        drop(conn);

        let entries = read_chromium_cookies_db(&db_path, Network::Messenger, &[]);
        let (account, header, count) = build_cookie_header(Network::Messenger, &entries).unwrap();
        assert_eq!(account, "100200300");
        assert_eq!(count, 3);
        assert_eq!(header, "c_user=100200300; datr=secret_datr; xs=secret_xs");
    }

    #[test]
    fn reads_synthetic_firefox_cookies_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("cookies.sqlite");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE moz_cookies(
                host TEXT,
                name TEXT,
                value TEXT,
                expiry INTEGER,
                lastAccessed INTEGER
             );",
        )
        .unwrap();

        let future = now_unix_secs() + 3600;
        let past = now_unix_secs() - 3600;
        for (host, name, val, exp, ts) in [
            (".instagram.com", "sessionid", "ig_sess", future, 20),
            (".instagram.com", "ds_user_id", "987654", future, 20),
            (".instagram.com", "csrftoken", "csrf_val", 0, 20),
            (".instagram.com", "stale", "bad", past, 99),
        ] {
            conn.execute(
                "INSERT INTO moz_cookies(host, name, value, expiry, lastAccessed) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![host, name, val, exp, ts],
            )
            .unwrap();
        }
        drop(conn);

        let entries = read_firefox_cookies_db(&db_path, Network::Instagram);
        let (account, header, count) = build_cookie_header(Network::Instagram, &entries).unwrap();
        assert_eq!(account, "987654");
        assert_eq!(count, 3);
        assert_eq!(
            header,
            "csrftoken=csrf_val; ds_user_id=987654; sessionid=ig_sess"
        );
    }
}
