# Azzurro

An open-source controller for BluOS players — Bluesound, NAD and PSB — for
Linux, macOS and Windows.

Rust throughout, Slint for the GUI. No webview, no Electron, no Qt, no C++.

**Status: young, and exercised against real hardware.** Discovery, status, the
long poll and the transport verbs all run against a player rather than a
fixture, and firmware upgrades have been driven end to end on a Bluesound Powernode.

![Azzurro's Now Playing view, with large cover art, track details and the stream's audio format](packaging/screenshots/01-now-playing.png)

The window lists the players it finds and drives them:

- the selected player's queue, with cover art — play a row, remove one,
  reorder by dragging, save the lot as a playlist; long ones arrive five
  hundred tracks at a time as the list is scrolled
- browse and search every source the player offers, with Home rearrangeable,
  favorites to hand, and recent searches that survive a restart
- saved playlists: keep the queue as one, play it, and delete it
- transport, volume (with Fixed Volume, group `tell_slaves`, and optional dB
  readout), mute, Move Playback, and the physical inputs
- ad-hoc grouping (one player at a time or batched all-at-once) and persistent
  **Fixed Groups**: Stereo Pairs, Home Theater / Surround zones (with per-speaker
  distance & channel trim sliders and pink-noise speaker test), Named
  Multi-Player groups, Subwoofer+ pairing, and secondary speaker pairing
- per-player controls drawer: Audio Presets, Chassis Inputs, Bluetooth
  Headphones management, uninitialized player Setup, and direct Audio Settings
- the player's own settings, served from port 11001 and rendered natively
  (including dual-range Volume Limits, file backup download/upload, Default
  Player, Custom Installation bulk room naming, Autofill, and Reload Artwork)
- alarms: read, write, schedule, and choose what each one plays
- podcast interval skip/back (±15 s / ±30 s), Dolby Atmos / Surround & Amazon
  HD/UHD quality badges, Autofill & Clear Autofill, Now Playing context menu,
  and whatever track actions the service offers (Love, Ban, Shop)
- presets: the shelf, the screen, playing one, saving a station from its menu
  or from what is playing, full editing (name, slot 1–40, optional recall
  volume, shuffle, source URL, delete), and dragging them into a new order
- full server-driven UI support including inline input forms (`type="form"`),
  sort menus, list/grid style toggles, screen expiry, independent album/playlist
  quick-play buttons, mode indicator bars, and `sovi://` deep-link resolution
- radio stations typed in by hand, for the ones no directory carries — kept on
  this machine, since the player has nowhere to put them
- firmware upgrades: an offer on the way in, a confirmation, the install
  itself, and a strip that follows it stage by stage (including zone slave
  progress)
- dual discovery over LSDP (UDP 11430) and Bonjour/mDNS (`_musc`, `_musp`,
  `_musz`, `_mush`), automatic rescan on network switch or sleep/wake resume,
  HTTP Basic auth prompting for password-protected players, and optional
  DSD (`.dsf`/`.dff`) to 88.2 kHz / 24-bit FLAC folder conversion via `ffmpeg`
- keyboard shortcuts: `Space` (play/pause), `Ctrl/Cmd+Left/Right` (prev/next),
  `Ctrl/Cmd+Up/Down` (volume), `Ctrl/Cmd+T` (shuffle), `Ctrl/Cmd+R` (repeat),
  `Ctrl/Cmd+S` / `Ctrl/Cmd+D` (save/clear queue), `Ctrl/Cmd+1..9` (presets 1–9),
  `Ctrl/Cmd+F` or `/` (search), `Ctrl/Cmd+K/J/L/O` (navigation), `Ctrl/Cmd+/`
  (shortcuts reference), `Escape` / `Backspace` (back), `Home` / `End`, and
  letter-jump in long lists

On Linux each player is also exported over MPRIS, so the desktop's own media
controls work. That is the one feature that is not on all three: MPRIS is
D-Bus, and the other two have nothing to export to.

Two things are not reimplementable and are out of scope: linking a new music
service, which happens on Lenbrook's cloud control panel, and anything else
behind a BluOS account.

## What is not there yet

Measured against the official controller:

| Missing | Where it stands |
| --- | --- |
| **Renaming a saved playlist** | Saving, listing, playing and deleting all work — the player serves a BluOS Playlists shelf and a context menu with Delete on it. Renaming is not offered by the player at all, in any menu or in `/Services`, so it is not a matter of building it. |

Multi-speaker hardware flows — fixed groups (Stereo Pairs, Home Theater /
Surround zones, Named Multi-Player groups), Subwoofer+ and secondary speaker
pairing, per-channel trim sliders, pink-noise test tones, and slave firmware
checks via `&slave=` — are implemented against BluOS Controller 4.18.1's wire
format and verified against simulated players in the test suite, though not yet
exercised on multi-speaker physical hardware. `upgrade=all`, which would
upgrade a whole room on one press, is refused deliberately and stays that way.

## Layout

| Crate | Contents |
| --- | --- |
| `crates/bluos` | The protocol: LSDP & Bonjour/mDNS discovery, the control API, Fixed Groups & Zones, the long poll, settings, and server-driven screens. No GUI types, no UI dependencies. Meant to be published on its own. |
| `crates/bluos-cli` | `bluosctl`, the same crate with a command line on it. The fast way to check something against real hardware. |
| `crates/azzurro-gui` | Slint front end. Binary is `azzurro`. |
| `crates/fake-player` | A test double that answers like a player, so the protocol and the window can be driven with no speaker on the network. Not published. |

The GUI depends only on `bluos`'s own types — no XML parser or HTTP client
reaches a Slint callback — so the protocol layer stays usable by anything else.

## Trying it

```bash
cargo run --bin bluosctl -- discover
```

```bash
cargo run --bin bluosctl -- status 192.168.1.155
```

`bluosctl watch <player>` prints a block every time a player changes and is the
quickest way to see the long poll working. `cargo run --bin azzurro` opens the
window.

Players are addressed as `host` or `host:port`; a bare address means the
standard control port, 11000.

## How it fits together

One tokio runtime, one long-poll task per player, and a channel of commands
going the other way. A player's `/Status` is requested with a timeout and the
last etag, and the player holds the connection open until something changes —
so the UI is driven by the players rather than by a timer, and nothing is
missed between polls.

Discovery uses both LSDP (UDP broadcast on port 11430) and Bonjour/mDNS (UDP
multicast `224.0.0.251:5353` browsing `_musc`, `_musp`, `_musz`, and `_mush`
TCP services). Both sockets keep listening after startup so players switched on
later appear without a rescan, and a background network/wake monitor rebinds
them automatically when interfaces change or the system resumes from sleep.

Neither of those helps a player that was asleep at startup or sits behind
something that eats broadcast traffic, so addresses that have answered are
remembered in a file called `players` and tried again next time. Beside each
address it records the MAC the player answered with there, so a player that
takes a new address while the app is closed is recognized when it announces
from the new one, rather than left behind as a second row that never answers.
Until a player is chosen, the selection does not stay on a remembered address
that turns out not to answer: it moves to the first player that does. A player
that has stopped responding can also be forgotten from the player list, which
takes its address out of the file. An address can be pinned there by hand, or
typed into the box under the player list. The file lives in the app's config
directory: `~/.config/azzurro` on Linux (or under `$XDG_CONFIG_HOME`),
`~/Library/Application Support/azzurro` on macOS, and `%APPDATA%\azzurro` on
Windows.

Five more files sit beside it, all plain text and all the app's own: the
stations typed in by hand, the searches made, the order Home's shelves were
dragged into, the tier each player's decoder last named (with the track it
named it for — a player paused on an MQA track does not say MQA again until it
plays, so a window opened on one has nothing else to go on), and `prefs`
(Autofill, dB volume readout, startup default player, window size, Play Queue
visibility, and optional DSD conversion folder). The only other thing written is
downloaded cover art, cached in
`~/.cache/azzurro/artwork` on Linux (or under `$XDG_CACHE_HOME`),
`~/Library/Caches/azzurro/artwork` on macOS, and
`%LOCALAPPDATA%\azzurro\artwork` on Windows; deleting it costs nothing but the
fetches to fill it again. None of it is anything the player could hold.

On Linux every player is also exported on D-Bus as its own MPRIS media player,
named after the speaker rather than after the app — two speakers playing two
different things are two things the desktop should be able to see and drive.
Media keys, the GNOME shell menu, the KDE applet and a lock screen all reach a
player through the same command channel the window's own buttons use. The bus
names are the app's rather than the speakers' — one per player, each
`org.mpris.MediaPlayer2.blue.azzurro.Azzurro.instance…` — so
`playerctl -p blue.azzurro.Azzurro` picks out the app's players (`-a` reaches
every one of them), and the Flatpak needs no permission to claim them, since they
sit under the app's own id.

Browsing is server-driven. `/ui/Configuration` lists the screens a player
offers, each one arrives as XML describing rows and items, and every `browse`
action names the next document to fetch. The vocabulary is closed — about
twenty-five elements and nine action types — so `crates/bluos/src/screen.rs`
is a `match` rather than a general document renderer, and the app needs no
knowledge of any particular music service.

One obligation comes with that. A screen can offer a filter or a sort — Radio
Paradise's MQA against CD Quality — and choosing one is **not** state the
player keeps. It answers with an `X-Sovi-Ui-Context` header and expects it back
on every request afterwards; without that, the action succeeds, the screen
refreshes, and nothing changes.

The interface draws its own controls rather than using the platform's — a
music controller is one of the few app classes where looking like itself is
the expectation. `ui/theme.slint` holds the palette, spacing and type in one
place; `ui/widgets.slint` holds the pieces built from them. Icons are
[Lucide](https://lucide.dev), recolored through their alpha channel so one
copy of each glyph serves every color the theme has.

The now-playing panel takes a color from the cover art and washes it behind
everything at low opacity, so a red sleeve and a green one feel different from
across the room. Grays and near-blacks are discarded before averaging, because
the mean of a whole sleeve is always a muddy brown; a cover with no color in
it gets no tint rather than a dirty one.

Cover art is the one place Slint costs more than a toolkit with a URL-loading
image element: fetching, decoding, scaling and caching are all the app's job.
That work is confined to `crates/azzurro-gui/src/artwork.rs` — an LRU of
decoded pixels in front of a cache of fetched bytes on disk, deduplicated by
URL and bounded to four fetches at once.

`docs/protocol.md` is the reference for all of it, including what has been
confirmed against hardware and what has only been read out of the official
client.

## Installing

On Linux, Azzurro is on [FlatPark](https://flatpark.org/apps/blue.azzurro.Azzurro)
for `x86_64` and `aarch64` (add the remote once, then install), and each release
also carries standalone `.flatpak` bundles. Releases also carry a universal
`.app` for macOS, and for Windows one self-contained `.exe` and a per-user
installer around that same `.exe`. The macOS bundle is signed with a Developer
ID and notarized by Apple, so it opens without being allowed past Gatekeeper by
hand; neither Windows file is signed, so SmartScreen warns the first time one
downloaded in a browser is run, and then lets you through. Installing through
winget avoids that warning.

```bash
flatpak remote-add flatpark https://dl.flatpark.org/flatpark.flatpakrepo  # Linux, add FlatPark once
flatpak install flatpark blue.azzurro.Azzurro                             # Linux, from FlatPark
brew install --cask jzbz/tap/azzurro                                      # macOS, from the tap
winget install Azzurro.Azzurro                                            # Windows, from winget's repository
```

Or install a downloaded bundle directly with `flatpak install ./azzurro-*.flatpak`.

On Nix and NixOS, build the tagged release from the [`jzbz/nur`](https://github.com/jzbz/nur)
flake (`github:jzbz/azzurro` builds `master` from this repository's `flake.nix`,
and `nix develop` opens a build shell), or install `pkgs.nur.repos.jz.azzurro`
from [NUR](https://github.com/nix-community/NUR):

```bash
nix profile install github:jzbz/nur#azzurro
```

The installer, `azzurro-vX.Y.Z-x86_64-setup.exe` from the release after 0.1.0
on, installs Azzurro for your account only and without asking for an
administrator: Azzurro goes in the Start Menu and in Apps & Features, Win+R
`azzurro` starts it from a normal, not elevated, Run box, and uninstalling it,
with Azzurro closed, takes all of that away again without touching the players,
stations and everything else Azzurro remembers. The bare `.exe` keeps those in
the same places, so moving from one to the other loses nothing.

It is also what winget installs: Azzurro.Azzurro has been in winget's
community repository since 2026-10-07, starting with 0.2.0's installer.
`packaging/winget/README.md` has the detail.

Every release ships a `SHA256SUMS` signed with the maintainer's PGP key. It is
the one artifact that survives a compromise of GitHub, FlatPark, winget, NUR or
the Homebrew tap, so it is worth checking before trusting any of them:

```bash
gpg --verify SHA256SUMS.asc SHA256SUMS && sha256sum -c SHA256SUMS
```

Linux is where this is developed and used daily. The other two have each had
their artifact run on a real machine — the window drawn, a player found on the
network and its playback shown — rather than only compiled. That is worth doing
rather than trusting: the Windows build passed every test on every push while
being unable to start on any machine that was not the one that built it.

To put it in your desktop's menu from a checkout:

```bash
cargo build --release -p azzurro-gui
install -Dm755 target/release/azzurro ~/.local/bin/azzurro
install -Dm644 crates/azzurro-gui/desktop/blue.azzurro.Azzurro.desktop \
    ~/.local/share/applications/blue.azzurro.Azzurro.desktop
install -Dm644 crates/azzurro-gui/desktop/blue.azzurro.Azzurro-256.png \
    ~/.local/share/icons/hicolor/256x256/apps/blue.azzurro.Azzurro.png
```

If `build.target-dir` is set in your Cargo config the binary is under that
directory instead; `cargo build --release -p azzurro-gui --message-format=json`
reports where it actually went.

`packaging/macos-bundle.sh` lays out `Azzurro.app` around a universal binary;
nothing in it needs Xcode. On Windows `cargo build --release -p azzurro-gui`
is the whole of it — the binary sets `windows_subsystem = "windows"` in release
so it does not open a console behind the window, and `.cargo/config.toml` links
the Visual C++ runtime into it. Without that the exe exits on any machine
without the redistributable, which is most of them: `0xC0000135`, no window and
nothing in the event log. `packaging/windows/` wraps that exe in the per-user
installer, and its README says how to build one and how to check one against a
release.

`packaging/blue.azzurro.Azzurro.yml` is a Flatpak manifest for the same
thing. It needs `packaging/cargo-sources.json`, which is generated from
`Cargo.lock` because Flathub builds offline:

```bash
python3 packaging/cargo-sources.py > packaging/cargo-sources.json
```

The sandbox takes no filesystem permissions. It does need `--share=network`,
because the players are on the local network and nearly everything the app does
is too: discovery is a UDP broadcast to port 11430, and every control is an HTTP
request to the player. Only a streaming service's cover art comes from further
away. Without that permission Flatpak leaves the sandbox nothing but loopback,
so no player can be reached at all, not even one added by address.

## License

MIT. See `LICENSE`.

The release builds use [Slint](https://slint.dev) under its royalty-free
licence, which asks for this badge:

<a href="https://slint.dev"><picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/made-with-slint-dark.svg">
  <img src="docs/images/made-with-slint-light.svg" alt="Made with Slint" width="110">
</picture></a>

Not affiliated with, endorsed by, or supported by Lenbrook Industries. BluOS,
Bluesound, Powernode, NAD, PSB and MQA are their trademarks.
