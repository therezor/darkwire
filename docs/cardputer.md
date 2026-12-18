# CardputerZero

DarkWire has a native app for the M5Stack CardputerZero running Gh0st OS. It talks to a
DarkWire server over HTTP and a WebSocket, with or without TLS, and covers what you do
from the web UI day to day: chats, approvals, files, jobs, notifications and settings,
all from the keyboard on a 320x170 screen.

The app lives in `clients/cardputer/`, a Cargo workspace of its own built on the Gh0st
SDK (`gh0st-app`).

## What it reaches

**A server on another computer.** It must run DarkWire 0.8.0 or later: with an older one
the app signs in, but its chats stay offline. Type its address as `https://name` for a
server behind TLS, such as a reverse proxy or a tunnel service, or `http://host:port` on
your own network: a WireGuard link, or an SSH tunnel such as
`ssh -L 3000:127.0.0.1:3000 you@host`. With no port named, `https` uses 443 and `http`
uses 3000. Over TLS the server's certificate must chain to one the device trusts (its
`ca-certificates` list) and carry the name you typed. A private CA or a self-signed
certificate is refused, and the sign-in form says why. Then sign in with the server's
name and password. A server not yet claimed asks for the setup code its console printed,
then a new password, then offers to add a provider and pick a model. Over the network
the app pings an open chat socket every 45 seconds, so a proxy in the way keeps it:
nginx closes a quiet WebSocket after 60 seconds, Cloudflare after 100.

**The server on the device itself.** The package installs one. Pick "This device" on the
Server page: the app connects to `/run/darkwire/darkwire.sock` and needs no sign-in, since
the server trusts this app there by its user and cgroup (`server.localTrust`). Account
sets a password, which you need before you turn on remote access. This socket is never
pinged, so an idle app never wakes for it.

The server costs nothing while nobody uses it. systemd holds the socket and starts the
server on the app's first connection. The server stops itself once nothing has been open
for 15 minutes (`server.idleExitMinutes`); it checks once per 15 minutes, so it goes
within 30. It stays up while an automation job is scheduled or a channel is on. Its home is `/var/lib/darkwire`, and its first config comes from
`/usr/lib/darkwire/device.yaml`: TCP off, small hub bounds, and web reads capped at 1 MiB.
Add a provider from the app's Setup, or in Settings.

## Install

Each release attaches `darkwire_<version>_arm64.deb`. To build one, take the release's
`aarch64-unknown-linux-gnu` server (or build it on an arm64 Linux machine), build the app
for the device, then the package:

```bash
cd clients/cardputer
cargo build --release --locked --target aarch64-unknown-linux-musl
./build-deb.sh path/to/server        # darkwire_<version>_arm64.deb, needs dpkg-deb
```

Copy the package to the device and install it:

```bash
sudo apt install ./darkwire_0.8.0_arm64.deb
```

The app is static (musl, linked by `rust-lld`), so it needs no libraries on the device.
Its TLS (rustls on ring) has some C and assembly, which `clang` builds for the device with
no sysroot; `.cargo/config.toml` names it. On macOS, also point
`AR_aarch64_unknown_linux_musl` at an `llvm-ar`, such as rustup's `llvm-tools`: Apple's
`ar` writes archives `rust-lld` cannot read. If ring was built before you set it, run
`cargo clean -p ring --release --target aarch64-unknown-linux-musl` once. It is built for the Cortex-A53 without its
crypto extension, which the device lacks, and prefers ChaCha20 over AES there. Its first
key share is X25519, so a server that prefers it never asks again. It asks
Gh0st for the network, used only for a server on another computer.

The package also installs the server at `/usr/lib/darkwire/darkwire`, with
`darkwire.socket` and `darkwire.service`. Installing enables the socket; removing the
package stops and disables both. The service runs as a user systemd makes for it
(`DynamicUser`), with two worker threads. `darkwire update` leaves this server alone:
update it with the package. Removing the package keeps the server's chats and settings in
`/var/lib/darkwire`.

### If the app asks for a code

The server lets the app in by its user and the cgroup Gh0st starts it in. If Gh0st's
names differ from what `device.yaml` expects, "This device" opens Login and asks for a
setup code that was never printed. Read the app's cgroup while it is open:

```bash
cat /proc/$(pgrep -n -f APPLaunch/bin/darkwire)/cgroup
```

Then, with `sudo`, make `server.localTrust` in `/var/lib/darkwire/config.yaml` match it:
`under` names the shell's unit (`gh0st.service`), and `cgroup` the segment right after it
(`app-darkwire`). The server reads the file when it starts, so stop it and the next
connection starts it with the change:

```bash
sudo systemctl stop darkwire.service
```

Or remove `server.localTrust` instead. The server then prints a one-time setup code to its
journal, and Login claims the server with it. Gh0st OS keeps no logs until Settings,
Privacy, Keep logs is RAM only or Persistent, so set that first. Then stop the server as
above, open the app, and read the code with `sudo journalctl -u darkwire.service`. Set Keep
logs back afterwards.

## Keys

Gh0st's own: Enter opens or confirms, Esc goes back, key 8 opens the menu, which lists
every command a page has, and Fn+H shows its keys. A delete is held, not pressed. A letter
in the table is a key on that page.

The first page lists New chat, the three newest chats, All chats, then Notifications,
Automation, Files, Workspaces, Settings, Account and Server. All chats shows the whole list
in its place, and Esc comes back. Files lists a folder as Gh0st Files does: an icon for
each kind of file, and `..` above the entries in any folder below the top.

| Page          | Keys                                                                                                                                                                                                                                                                        |
| ------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| First page    | `n` new, `r` rename, `d` delete, `/` search, `m` load more, `g` refresh, `w` workspaces, `b` notifications, `a` automation, `o` files, `u` account, `p` settings, `s` server                                                                                                |
| Chat          | `i` write (Enter sends, Fn+Enter a new line, Ctrl+V pastes), Up selects an entry and Enter opens it, End back to the latest, Ctrl+C stop, `/` first in a message opens the commands, `r` reasoning, `t` tasks, `j` jobs, `u` context, `w` workspace, `a` review an approval |
| Approval      | `o` once, `s` this session, `a` always (a command pattern), held Deny, Enter reads the call whole                                                                                                                                                                           |
| Files         | Enter opens a folder or a text file, or goes up on `..`, `n` new folder, `r` rename, `m` move, `d` delete, `u` upload, `e` open in its app, `g` refresh                                                                                                                     |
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

The app is 4.0 MB. On a CardputerZero running Gh0st OS 0.7.0, with the server on the
device and a chat open:

|                                              | PSS             | CPU  |
| -------------------------------------------- | --------------- | ---- |
| The app, idle                                | 3.2 MB          | 0.0% |
| The app, streaming a long answer             | 3.3 MB at most  | 1.2% |
| The server, idle, 3 threads                  | 23.4 MB         | 0.0% |
| The server, through a turn with a web search | 32.9 MB at most |      |

Signing in to a server elsewhere over TLS (through Cloudflare) brought the app to 3.6 MB.

Under `--sim` on arm64 Linux, a chat of 500 seeded messages was opened, then got a 2 MiB
`write`, a compaction and a subagent run, and was read with 3,000 presses of Up. The app's
PSS stayed between 3.3 and 4.6 MB, with a peak RSS of 5.5 MB; the simulator also encodes
each frame as a PNG, which the device does not.

## Not on the device

- Syntax highlighting in code blocks, inline images, the theme switcher, browser
  notifications and drag and drop. The device has its own ways for the last four: the
  Gh0st palette, notices, and the file chooser.
- A private CA or a self-signed certificate for a server over TLS.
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

The package carries the SDK's notices (its fonts and icons) as
`packaging/gh0st-app-NOTICES.txt`, a copy of the SDK's `crates/gh0st-app/NOTICES.txt`. An
SDK update needs a new copy; the `cardputer` job fails while the two differ.
