# Plenka

Native GTK4 / libadwaita Jellyfin video client that launches your local `mpv`. *(From Russian **плёнка** — film strip.)*

## Features

- Uses your existing `~/.config/mpv/` and `uosc` setup untouched
- Standard and opt-in **Immersive** layouts (switchable live in Preferences)
- Multi-server, multi-account, LAN discovery, and Quick Connect
- Direct play / remux / transcode negotiation, audio & subtitle tracks, season or full-series playlists
- Progress reporting, WebSocket sync, and `uosc` trickplay seek previews on Linux

## Requirements

- Linux with GTK 4 (`>= 4.22`) and libadwaita (`>= 1.9`)
- Rust toolchain (`cargo`)
- [`mpv`](https://mpv.io/) in `PATH` (optional: [`uosc`](https://github.com/tomasklaen/uosc) for seek-bar previews)

## Installation

Local user install (`~/.local/bin` and `~/.local/share`):

```sh
./install.sh --user
```

Global system install (`/usr/local`):

```sh
./install.sh --global
```

Uninstall:

```sh
./install.sh --user --uninstall
./install.sh --global --uninstall
```

Run `./install.sh --help` for custom `--prefix`, `DESTDIR`, `--skip-build`, and other options.

## Credits

App icon from [jellyfin/jellyfin-ux](https://github.com/jellyfin/jellyfin-ux) ([CC-BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/)).
