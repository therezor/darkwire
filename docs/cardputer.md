# CardputerZero

DarkWire has a native app for the M5Stack CardputerZero running Gh0st OS. It talks to a
DarkWire server over plain HTTP and a WebSocket, and covers what you do from the web UI
day to day: chats, approvals, files, jobs, notifications and settings, all from the
keyboard on a 320x170 screen.

The app lives in `clients/cardputer/`, a Cargo workspace of its own built on the Gh0st
SDK (`gh0st-app`).

## What it reaches

**A server on another computer.** Type its address as `http://host:port`. The app speaks
plain HTTP, with no TLS, so reach a server away from your desk over your own network: a
WireGuard link, or an SSH tunnel such as `ssh -L 3000:127.0.0.1:3000 you@host`. Then sign
in with the server's name and password. A server not yet claimed asks for the setup code
its console printed, then a new password, then offers to add a provider and pick a model.

**A server on the device itself** is not in this version. The Server page shows the row,
switched off. It needs the server to listen on a Unix socket and to trust this app on it
without a password, which waits on a test on the device.

## Install

Build the app for the device, then the package:

```bash
cd clients/cardputer
cargo build --release --locked --target aarch64-unknown-linux-musl
./build-deb.sh                     # darkwire_<version>_arm64.deb, needs dpkg-deb
```

Copy the package to the device and install it:

```bash
sudo apt install ./darkwire_0.7.0_arm64.deb
```

The binary is static (musl, linked by `rust-lld`), so it needs no cross compiler and no
libraries on the device. It is built for the Cortex-A53 without its crypto extension,
which the device lacks. The package holds the app only, and asks Gh0st for the network.

## Keys

Gh0st's own: Enter opens or confirms, Esc goes back, key 8 opens the menu, which lists every command a page
has, and Fn+H shows its keys. A delete is held, not pressed. A letter in the table is a
key on that page.

| Page          | Keys                                                                                                                                                                                                                                                                        |
| ------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Chats         | `n` new, `r` rename, `d` delete, `/` search, `m` load more, `g` refresh, `w` workspaces, `b` notifications, `a` automation, `o` files, `u` account, `p` settings, `s` server                                                                                                |
| Chat          | `i` write (Enter sends, Fn+Enter a new line, Ctrl+V pastes), Up selects an entry and Enter opens it, End back to the latest, Ctrl+C stop, `/` first in a message opens the commands, `r` reasoning, `t` tasks, `j` jobs, `u` context, `w` workspace, `a` review an approval |
| Approval      | `o` once, `s` this session, `a` always (a command pattern), held Deny, Enter reads the call whole                                                                                                                                                                           |
| Files         | Enter opens a folder or a text file, `n` new folder, `r` rename, `m` move, `d` delete, `u` upload, `e` open in its app, `g` refresh                                                                                                                                         |
| A text file   | `i` edit, Ctrl+S save, `g` reload, `y` copy it all                                                                                                                                                                                                                          |
| Automation    | Enter runs, `r` run now, `n` new, `i` edit, `y` duplicate, `e` switch on or off, `d` delete, `g` refresh                                                                                                                                                                    |
| Notifications | Enter reads one, `o` opens its chat, `a` all read, `d` delete, `e` clear all                                                                                                                                                                                                |
| Settings      | Enter edits a row, Ctrl+S saves the section, `n` new, `r` rename, `d` delete, Ctrl+Up and Ctrl+Down move a list item                                                                                                                                                        |
| Account       | `p` change password, `t` time zone, sign out from the menu                                                                                                                                                                                                                  |

## Behind another app

The app may keep running behind others. While a turn runs or waits on an approval, its
socket carries only the frames that change state, and an approval, an answer or a
notification arrives as a Gh0st notice. With nothing running it closes the socket. Back
in front, it reads what it missed.

## Kept small

The device has 512 MB, so the app asks the server for less and keeps little:

- The socket asks for clipped strings, deltas merged every 150 ms, no reasoning and a
  summary line per subagent run ([API](api.md#a-sockets-view)).
- A chat opens at its end and reads older pages on the way up. A long tool call or result
  keeps its head and tail; opening it reads it whole, a slice at a time.
- Lists hold one page. A text file opens up to 64 KiB here; a larger one opens in the
  app Gh0st picks for it, from a copy, and text edited there is sent back.

The app is 3.2 MB. Its memory on the device with a long chat open is not yet measured.

## Not on the device

- Syntax highlighting in code blocks, inline images, the theme switcher, browser
  notifications and drag and drop. The device has its own ways for the last four: the
  Gh0st palette, notices, and the file chooser.
- TLS.
- Channels, extensions and environments, a provider's test button and a model refresh
  in settings, and OAuth providers. Use the web for these.
- A key or password longer than 255 bytes, the most a Gh0st dialog takes.

## Building and testing

```bash
cd clients/cardputer
cargo test                          # live tests skip without a server binary
cargo run -- --sim frames < keys    # headless: draws each frame to frames/
```

The live tests drive the app against a real `darkwire serve` with a fake model. They take
`DARKWIRE_BIN`, or the repo's own release build:

```bash
cargo build --release -p darkwire --features test-hooks    # at the repo root
```

CI runs all of it in the `cardputer` job, and the live tests in the `e2e` job. See
[Development](development.md#the-gate).
