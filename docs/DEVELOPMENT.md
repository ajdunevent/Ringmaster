# Developing Ringmaster

## Build and run

```sh
sudo apt install build-essential pkg-config libdbus-1-dev libgtk-4-dev libadwaita-1-dev
cargo build --release -p ringmaster -p ringmaster-service
target/release/ringmaster
```

The window starts `ringmaster-service` from beside itself when no service is running, so build
both. `target/release/ringmaster-service` on its own runs the service without a window, as at
login. Set `RUST_LOG=ringmaster_core=trace` for the service to log every frame sent and received.
Data lives in `~/.local/share/ringmaster/ringmaster.db`.

## Flatpak

`build-aux/dev.sh` asks for the architecture (this machine, the other one of x86_64 and aarch64,
or both), whether to write a `.flatpak` file to `dist/`, install it for the current user, or both,
and which build profile to use: fast release (the `release-dev` profile: optimised, no LTO,
incremental), debug, or release as published. It keeps the crate cache and each profile's compiled
output in `.flatpak/`, so a second build recompiles only what changed. Building for the other
architecture needs QEMU user emulation registered with binfmt_misc (`qemu-user-static`), and is
slow.

`build-aux/cargo-sources.json` lists every crate for the offline build. Regenerate it whenever
`Cargo.lock` changes, with `flatpak-cargo-generator.py Cargo.lock -o build-aux/cargo-sources.json`
from [flatpak-builder-tools](https://github.com/flatpak/flatpak-builder-tools). Under Flatpak the
database is in `~/.var/app/net.dunevent.Ringmaster/data/ringmaster/`, and start at login goes
through the Background portal.

## In the background

Ringmaster runs as two processes:

- **`ringmaster-service`** owns the ring's link, syncing, imports from the RingConn app,
  notifications and the background status. It links no GTK or libadwaita (about 16 MB resident,
  measured on x86_64 under Xvfb).
- **`ringmaster`** is the window. It reads the database for its pages and sends everything else
  to the service. Closing the window ends its process; the service carries on, so the link, a
  sync or a measurement continues uninterrupted. With Run in background off, closing the window
  stops the service as well. Quit stops both, and nothing starts the service again until
  Ringmaster is opened or the next login.

The service owns `net.dunevent.Ringmaster.Service` on the session bus
(`crates/ringmaster-core/src/service.rs`); the window's side is `crates/ringmaster/src/client.rs`.
Commands and events cross the bus as JSON. `Hello` returns the service's build and a snapshot of
the current state (the ring, its link and battery, and any sync, measurement or import in
progress), so a window opened in the middle of one shows it. The window starts the service when
none answers: through D-Bus activation under Flatpak, where
`data/net.dunevent.Ringmaster.Service.service` puts it outside the window's sandbox, and from
beside the window's executable otherwise. If the service stops without being asked to, the window
starts it again.

The window counts as one until it says goodbye or leaves the bus. While none is connected, the
service drops connections it kept only for the window.

### Versions and updates

When the window connects, it compares the service's version with its own, number by number
(0.1.10 is newer than 0.1.9). It replaces a service that is older, or reports no version: it asks
the service to stop once nothing is in progress and starts the installed one. A service of the
same or a newer version is left running, so a window left over from before an update never stops
the newer service.

The service restarts as a newly installed version on its own, even with no window open:

- Under Flatpak, it watches for `/app/.updated`, which Flatpak creates in the running version once
  a newer one is installed, and starts the newest version through the Flatpak portal's `Spawn`
  with the latest-version flag. The portal's update monitor is not used: it checks the network
  every 30 minutes, reacts late, and is skipped on metered connections.
- Otherwise it watches its own executable and, once that is replaced, executes the new one in its
  place.

Either way it restarts only once no sync, pairing, measurement or import is in progress and no
window is connected (an open window is from the older build), and it waits a few seconds after the
update appears for the installation to finish.

### Upgrading from 0.1.12 and earlier

Those versions ran in one process that switched between a window and `ringmaster --hidden`.
`ringmaster --hidden` now hands over to `ringmaster-service` before GTK loads, so login entries
from those versions keep working, and the window rewrites the entry once to start the service
directly (through the Background portal under Flatpak). If a process from those versions is still
running when the new window starts, the window asks it to quit first: a window through its quit
action, and a `--hidden` process by activating it, which makes it close its link and become a
window, and then the same.

### Background status

Under Flatpak the service also sets its status through the Background portal (version 2 and
later), which desktops show in their list of apps running in the background: the link state, the
ring's battery and the last sync, for example "Connected to Gen2 · 72 % · synced 15:40". The
status is sent once it has stayed the same for a second, and only when it changes.

## Distrobox

Inside a Distrobox container, Ringmaster and ringprobe find the host's Bluetooth service on their
own: distrobox leaves the host's system bus out of the container, so they use it from `/run/host`.
The container needs the build packages (on Fedora: `gcc pkgconf-pkg-config dbus-devel gtk4-devel
libadwaita-devel`). A ring paired with the phone has to be paired again on the computer, and only
one device should sync it.

## Layout

| Path | Contents |
|---|---|
| `crates/ringconn` | RingConn protocol without I/O: framing, authentication, record decoding, the history drain state machine |
| `crates/colmi` | Colmi protocol without I/O: packets, requests, history and big-data decoding |
| `crates/rwfit` | RWfit protocol without I/O: recognition, both framings, record decoding |
| `crates/ultrahuman` | Ultrahuman protocol without I/O: recognition, commands, responses, records, state |
| `crates/ringmaster-core` | Everything but the window: BlueZ transport, SQLite store, backend thread, sleep stages, imports, notifications and the bus service |
| `crates/ringmaster-service` | The background service's executable |
| `crates/ringmaster` | The GTK window, and its client for the service |
| `build-aux/` | Flatpak manifest, vendored crate list and `dev.sh` |
| `.forgejo/workflows/`, `.github/workflows/` | Tagging on the forge, building and releasing on GitHub |
| `tools/ringprobe` | Diagnostic probe: records a ring's answers in one text report; see its README |
| `docs/PROTOCOL.md` | The RingConn protocol as currently understood, with sources and confidence for each fact |
| `docs/COLMI.md`, `docs/RWFIT.md`, `docs/ULTRAHUMAN.md` | Notes on other brands, with sources |
| `docs/bluez/` | Why BlueZ drops RWfit rings, with a patch for BlueZ 5.85 |
| `docs/project/` | Conventions and the backlog |
| `.no-sync` | Build output that device sync should skip: one name per line, direct children of this folder only |

`crates/ringconn/tests/fixtures` holds real history pages from a tested ring.

## Tests

```sh
cargo test
```

The replay tests drive the drain state machine against a simulated ring that serves real Gen 2
pages with the fetch and ACK behaviour recorded from hardware.

## Releasing

Change the version in `Cargo.toml`, add a `<release>` at the top of `<releases>` in
`data/net.dunevent.Ringmaster.metainfo.xml`, and push to `main`. `.forgejo/workflows/tag.yml`
then tags the commit `v<version>` on the forge, or fails without tagging if the two versions
differ. The push mirror carries the tag to GitHub, where `.github/workflows/release.yml` runs the
[FrogPak releaser](https://github.com/FrogPak/releaser): it builds
`net.dunevent.Ringmaster-x86_64.flatpak` and `net.dunevent.Ringmaster-aarch64.flatpak` and
publishes a GitHub release with both, which FuriHub and AJHub pick up.

`Cargo.lock` does not need updating by hand for a version change; the Flatpak build updates the
workspace crates' versions in it offline.

Tags must not be made on GitHub: the mirror deletes any tag the forge does not have, and GitHub
then turns that tag's release into a draft, which the Ponds drop.
