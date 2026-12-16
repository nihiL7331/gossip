# Gossip

Gossip is a fast, lightweight terminal client for **Facebook Messenger** and **Instagram DMs**, written in Rust with [Ratatui](https://ratatui.rs/).

It lets you read conversations, send messages, reply, react, listen to voice messages, view inline photos and stickers, and watch shared Instagram reels directly in your terminal.

## How it works

Gossip renders the terminal interface and spawns a local `tuimeta-helper` child process (built from [tuimeta](https://github.com/erictran308/tuimeta) with Gossip's patches and Mautrix's encrypted-device registration fix). The helper handles Meta authentication, session storage, and network protocols, communicating with Gossip over JSON on stdin/stdout.

### Highlights

- **Messenger & Instagram DMs** — Unified conversation list with unread navigation, read receipts, conversation nicknames, encrypted Messenger chats, and 6-digit PIN encrypted history restore.
- **Inline terminal media** — Photos, stickers, chat avatars, and post/reel thumbnails rendered via the **Kitty graphics protocol**.
- **Video, reels, and voice messages** — Play shared Instagram reels, videos, and voice/audio messages via `mpv` (including in-terminal video playback with Kitty graphics and voice playback speed controls).
- **Rich messaging** — Replies, custom and quick-key (`1`–`9`) emoji reactions, unsending your own messages, pasting/queuing clipboard images, and opening web links.
- **Customizable appearance** — Built-in and custom themes (global or per-conversation), optional Messenger bubble colors, and editable quick reactions.
- **Offline demo & image preview** — Try the full interface without logging in (`--fake`), or test terminal image rendering with any local photo.

---

## Prerequisites

### Required

- **Rust 1.85+** (`cargo` / `rustc`) — Gossip uses the Rust 2024 edition.
- **Go 1.27+** — Required by `./build-helper.sh` to compile `tuimeta-helper`.
- **Git** — Used by `./build-helper.sh` to fetch pinned upstream `tuimeta` and `mautrix-meta` sources and apply patches.
- **An interactive terminal** — [Kitty](https://sw.kovidgoyal.net/kitty/) (or another terminal that supports the Kitty graphics protocol, such as `st` with a compatible graphics patch) is recommended for inline photos, avatars, stickers, and in-terminal video playback.

### Optional (recommended for full functionality)

- **`mpv`** — Plays videos, Instagram reels, and voice/audio messages.
- **`xclip`** — Enables queuing clipboard images (PNG, JPEG, WebP) with `Ctrl+V` on Linux/X11 (not yet supported on Wayland, macOS, or Windows; normal terminal text paste works on all platforms).
- **`xdg-open`** — Opens web links and Instagram permalinks in your default browser on Linux (not yet supported on macOS or Windows).

---

## Step-by-step setup

### 1. Clone the repository

```sh
git clone https://github.com/nihiL7331/gossip.git
cd gossip
```

### 2. Build and install `gossip` and `tuimeta-helper`

Install `gossip` into Cargo's bin directory (`~/.cargo/bin` by default) and build `tuimeta-helper` right alongside it:

```sh
cargo install --locked --path .
./build-helper.sh "${CARGO_HOME:-$HOME/.cargo}/bin/tuimeta-helper"
```

Make sure `~/.cargo/bin` (or `$CARGO_HOME/bin`) is on your `PATH`. For example, in `~/.bashrc` or `~/.zshrc`:

```sh
export PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
```

The helper build script fetches the pinned `tuimeta` and `mautrix-meta` commits, applies Gossip's patches from `patches/`, and compiles the helper binary.

> **Helper lookup order:** Gossip locates `tuimeta-helper` in this order:
> 1. The `GOSSIP_HELPER` environment variable
> 2. A `tuimeta-helper` binary in the same directory as the `gossip` executable
> 3. `tuimeta-helper` on your `PATH`
>
> Gossip currently expects helper protocol version **12**. If you prefer running from the repository without installing, run `./build-helper.sh` (which writes `target/debug/tuimeta-helper`) and use `cargo run --locked -- ...` in place of `gossip ...`.

### 3. Verify terminal graphics (optional)

From a Kitty window (or another Kitty-protocol terminal), preview any local PNG, JPEG, or WebP image:

```sh
gossip preview /path/to/photo.png
```

Check that the footer displays `Kitty` when graphics support is detected. Resize the window to confirm the image scales cleanly, then press `q` or `Esc` to exit.

### 4. Try the offline demo

Before connecting a real account, launch the offline demo to explore the interface:

```sh
gossip --fake
```

- Direct messages echo back what you send.
- Select **Alice Example** and press `Page Up` to test inline photo loading.
- Select **Climbing crew** under Instagram and scroll near the end to test a shared reel preview.

### 5. Sign in to Messenger and Instagram

Gossip starts a local browser-based authentication page to sign in:

```sh
# Connect Messenger, Instagram, or both
gossip auth

# Or target a single network directly
gossip auth messenger
gossip auth instagram
```

Running `gossip auth` binds a short-lived, token-protected page on `127.0.0.1` and opens it in your browser. From there you can:

- **Use an existing browser session** — Gossip automatically scans local browser profiles (Chromium-family browsers like Helium, Chrome, Chromium, Brave, Vivaldi, Edge, Opera, Thorium, Qutebrowser, plus Firefox/Zen/LibreWolf/Floorp/Waterfox) for active Messenger or Instagram sessions so you can sign in with one click.
- **Sign in to another account** — Launch an isolated temporary browser window to log in to any account (including 2FA) without touching your regular browser profile; Gossip captures the session automatically as soon as login finishes.
- **Manual fallback** — Expand the manual paste fallback in the web UI, or run `gossip auth <messenger|instagram> --manual` in headless environments to paste a single-line, semicolon-separated HTTP `Cookie` header (`c_user`, `xs`, `datr` for Messenger; `sessionid`, `ds_user_id`, `csrftoken` for Instagram).

See also the [tuimeta login instructions](https://github.com/erictran308/tuimeta#logging-in) for additional details.

Sessions are saved under `${XDG_DATA_HOME:-$HOME/.local/share}/gossip/helper`. Gossip also creates a `session.lock` file in `${XDG_DATA_HOME:-$HOME/.local/share}/gossip/` so only one live session runs at a time.

> **Encrypted Messenger history:** If your Messenger account uses an encrypted backup PIN, select an encrypted Messenger conversation while browsing and press `r` to enter your 6-digit PIN and restore history.

### 6. Reconnect on future runs

Once signed in, launch Gossip directly to reconnect to all saved sessions without re-entering cookies:

```sh
gossip
```

---

## Using Gossip

### Browsing & writing

| Key / Input | Action |
| --- | --- |
| `↑` / `↓` or `k` / `j` | Move between conversations |
| `Ctrl+K` | Search conversations and contacts |
| `/` (in a chat or on a message) | Search messages via the Messenger/Instagram API (`Tab` switches between this chat and all chats) |
| `n` / `N` | Jump to next / previous unread conversation |
| `Page Up` / `Ctrl+B` / `Page Down` / `Ctrl+F` | Scroll the current conversation one page (loads older history at the top) |
| `G` / `gg` (while browsing messages) | Jump to the latest / oldest loaded messages |
| `End` (browsing) / `Ctrl+End` (writing) | Jump to the latest messages |
| `Enter`, `→`, or `i` | Focus the composer and start writing |
| `Enter` (while writing) | Send message or queued clipboard images |
| `Esc` | Leave composer (keeps draft) or step back one level |
| `←` (at start of composer / while browsing messages) | Return to the chat list |
| `b` (from chat list) / `Alt+B` | Toggle the conversations sidebar |
| `t` (from chat list) | Open appearance & reaction settings |
| `r` (in an encrypted Messenger chat) | Open Messenger 6-digit backup PIN prompt |
| `q` (outside composer) | Quit Gossip |
| Mouse wheel / click | Scroll pane under cursor; click a chat to write or a message for actions |

If a message fails to send, the draft remains in the composer so you can edit or retry it.

### Message actions, replies, and reactions

From the composer, press `↑` to highlight messages in the timeline (`↑`/`↓` to move, `Enter` to open the action menu, `Esc` to back out):

- **Select multiple** — Press `Space` (or `v`) on a highlighted message to mark it with `✓` and start a range selection; move `↑`/`↓` to extend or shrink the selection from that first message. Press `Space` or `v` again to finish the range, after which `↑`/`↓` moves freely and `Space`/`v` toggles individual messages. `Enter` opens actions that apply to all selected messages; `Esc` clears the selection. Selected messages can be reacted to together, and deleted together when every selected message is your own deletable message.
- **Jump to reply** — On a message replying to another message, choose **Jump to reply** (or press `g` while highlighted, or click the `↪` quote line) to jump directly to the original message.
- **Reply** — Returns to the composer with a quote (`Ctrl+R` clears the quote while keeping your draft).
- **React** — Pick an emoji with `←`/`→` and press `Enter`, choose **Custom…** to type or paste an emoji, or **Remove** to clear your reaction. While a message is highlighted, keys `1`–`9` apply your configured quick reactions. With messages selected, reactions apply to every selected message.
- **Delete** — Unsend your own deletable messages (asks for confirmation). With multiple messages selected, unsends them all when every selected message is your own deletable message.
- **Open image** — View a photo fitted to the terminal (`Esc` returns to the message).
- **Open link / Open Instagram** — Opens web links or Instagram permalinks via `xdg-open`.

### Clipboard images

While in the composer (requires `xclip` on Linux/X11; not yet supported on Wayland, macOS, or Windows):

- Press `Ctrl+V` repeatedly to paste text or queue clipboard images (PNG, JPEG, WebP; up to 20 MiB on Messenger, 8 MB on Instagram). Queued images show thumbnails in the composer when Kitty graphics are available.
- Press `Ctrl+X` to remove the last queued image.
- Press `Enter` to send the queued images in order.

### Reels, shared posts, and voice messages

- **Reels & videos:** Highlight a reel or video preview and press `Enter`, then choose **Play** to watch inside the terminal via `mpv` (when Kitty graphics are available) or **Play in window** to open a standalone `mpv` window. Press `q` in `mpv` to return to the chat.
- **Instagram posts:** Choose **Open post** to view a shared post inside Gossip. Use `←`/`→` to browse carousel slides, `Enter` to play a video slide, `o` to open in your browser, and `Esc` to return.
- **Voice & audio messages:** Open the action menu on a voice message to listen. While playing, press `+`/`=` or `-` to adjust playback speed (`1×`–`2×`) and `s` to stop.

### Appearance & configuration

Press `t` from the chat list to open settings:

- Choose a global default theme or a per-conversation theme (`←`/`→`, or **Inherit** to follow the default).
- Toggle **Use Messenger colors in inherited chats**.
- Edit custom bubble/outline hex colors and assign emoji to quick-reaction keys `1`–`9` (`Enter` to edit).

Settings are saved to `${XDG_CONFIG_HOME:-$HOME/.config}/gossip/config.json` (manual edits take effect on restart):

```json
{
  "incoming_bubble": "#313845",
  "outgoing_bubble": "#1a5b53",
  "media_outline": "#62dfe8",
  "messenger_colors": true,
  "reactions": ["👍", "❤️", "🫶🏽", "🔥"]
}
```

---

## Development

Run formatting, lint, and test checks before submitting changes:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

See [ROADMAP.md](ROADMAP.md) for project milestones, performance targets, and upcoming work.

---

P.S. If it wasn't obvious enough by the README above, the entire codebase is written
by an LLM in a couple of hours. It's an afternoon project I vibed because there's not
a good alternative out there. Hope it might be of use to someone anyway. <3
