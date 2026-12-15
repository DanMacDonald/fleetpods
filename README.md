# FleetPods

**Your AirPods, on every computer you own.**

[![plugins.omarchy.org: listed](https://img.shields.io/badge/plugins.omarchy.org-listed-8957e5)](https://plugins.omarchy.org/plugin.html?id=io.github.danmacdonald.fleetpods)
[![version](https://img.shields.io/github/v/release/DanMacDonald/fleetpods?include_prereleases&label=version&color=0a7bbb)](https://github.com/DanMacDonald/fleetpods/releases)

![FleetPods showing AirPods Pro 3 connected to iPhone and omarchy-xps alongside Mac, MacBook Pro, omarchy-mbp, lg-gram, and AirPods Max 2](preview.png)

**FleetPods is in beta.** It runs on both `x86_64` and `aarch64` (ARM64) Linux—including Apple Silicon Macs running Omarchy—is tested with AirPods Pro 3 and AirPods Max 2, and also works with AirPods Pro 2. The rest of the AirPods catalog and a cleaner animation core are the goals for version 1.0.

## The Problem

AirPods are some of the best earbuds on the market, and they work wonderfully so long as everything you own is made by Apple.

The trouble starts when you add a third device that isn’t made by Apple. Swapping back and forth between two devices works fine. But if the last audio you played was on an Omarchy machine, pressing play on your iPhone or Mac may not automatically pull the AirPods back. It depends on which Apple device, if any, still has a background connection to them, and there’s no clear way to tell which devices are connected. So you end up switching the pods manually through the Bluetooth menu on your Mac, over and over: a huge step backwards in usability.

The key to seamless switching across three or more devices is a smart routing request: a device that wants to connect asks a connected device to make room. Apple sends these requests only to other Apple devices signed into the same Apple account. An Omarchy machine can hold one of the AirPods’ two connections, but it never receives that request. The connection works; the coordination needed to share it is missing.

## How FleetPods Helps

FleetPods adds that request and yield coordination between Omarchy machines, along with a live view of the AirPods’ connections. A fleet member that wants to connect can ask a connected member to make room, while the plugin shows which devices are connected and which one owns the audio. These requests travel over encrypted Bluetooth Low Energy advertisements, authenticated with a shared fleet key. New devices join the fleet through a short pairing-code exchange.

## What the Plugin Shows

![FleetPods showing omarchy-mbp playing alongside omarchy-xps in the Omarchy seat, Reconnect in the Apple seat, one bud docked in the open case, and live battery levels](docs/images/fleetpods-omarchy-playback.png)

The Omarchy plugin shows the state of play: which devices currently hold the two AirPods connections, which fleet devices are nearby, when an Apple device can take over seamlessly, and when a manual connection is still required.

> [!NOTE]
> **Known issue on macOS:** macOS does not report media pauses to the AirPods right away. After you pause on a Mac, the plugin may keep showing the Mac as playing for 5–10 seconds before the pause clears. Pauses on an iPhone clear almost immediately. FleetPods displays the state as soon as the AirPods report it; the delay is in macOS's reporting, not in the plugin.

## Fleet Management

![FleetPods Fleet settings modal showing omarchy-xps, omarchy-mbp, and lg-gram with member removal, Change password, and Sign out controls](docs/images/fleetpods-fleet-settings.png)

Fleet membership lives in an encrypted, signed roster protected by an admin password set when you start a fleet. Sign in on any member computer to add or remove devices or change the admin password. Removing a member rotates both the fleet encryption key and admin signing key so the removed machine can no longer decrypt fleet traffic, while remaining members catch up automatically when nearby.

## Supported AirPods

![FleetPods showing AirPods Max 2 connected to iPhone and omarchy-xps alongside nearby AirPods Pro 3 in their closed case](docs/images/fleetpods-airpods-max.png)

FleetPods keeps track of every pair of AirPods you have paired and follows the one you are using. Putting a pair on, or pressing play on it, makes it the active pair. Each pair keeps its own listening settings.

| AirPods | Status | Panel artwork |
| --- | --- | --- |
| AirPods Pro 3 | Tested: switching, battery, listening controls, high-resolution microphone | Dot-mesh earbuds and case |
| AirPods Max 2 | Tested: switching, wear detection on each cup, high-resolution microphone | Dot-mesh headset |
| AirPods Pro 2 | Works, with less testing; high-resolution microphone checked on the Lightning model | Dot-mesh earbuds and case |
| Other AirPods | Not yet validated; discovery and some controls may work | Outline icon |

See [support and known limitations](docs/support.md) for the details of what was tested.

## Features

- **Automatic AirPods switching:** Press play on any machine in your fleet—including apps and browsers without media-player controls, detected through PipeWire peak monitoring—and the AirPods move there (routing 3+ node fleets cleanly through an idle seated peer when both slots are full). The machine giving them up mutes and pauses first, so nothing plays through the wrong speakers, and stem or Digital Crown pause/resume stays on the paused owner without speaker leaks.
- **Activity takes an idle seat:** When two fleet machines are connected and nothing is playing, using one makes it the audio owner without dropping either connection; desktop activity can also hand over a seated background fleet slot while an Apple device is playing, without interrupting Apple audio. Unworn headsets and AirPods in a closed case are left alone.
- **Works alongside Apple devices:** FleetPods does not pull the AirPods away from an iPhone or Mac that is playing—desktop activity, short system or notification sounds (`paplay`, `mako`, `swayosd`, etc.), and background microphone apps stay off the AirPods while an Apple device owns playback, unowned AirPods outputs are kept off PipeWire's default sink, and if an Apple device takes them back while this machine connects, the notification names it. **Reconnect** on the Apple seat releases the Omarchy connections, shows a live `apple device` placeholder while disconnected and connected elsewhere, waits until the Apple device starts playing over BLE before silently rejoining to refresh the live seat view (avoiding a second connection chime), and connects right away if you play audio or click the Omarchy seat.
- **Encrypted multi-node fleet protocol:** Machines in your fleet find each other and coordinate over unified, version-bound AEAD BLE fleet beacons across dedicated channels (with single-channel adapter fallback), monotonic replay protection, and fail-closed peer confirmation leases. New machines join with a six-digit pairing code and receive an admin-signed, per-member encrypted fleet roster. Admin sign-ins expire automatically, and removing a member rotates both the fleet and admin keys so removed devices are cryptographically locked out while remaining members catch up automatically when nearby. Enrolled devices stay invisible to strangers while the panel is closed and become discoverable for cross-fleet moves when the panel is open.
- **x86_64 and ARM64 (`aarch64`) support:** Builds and runs natively on both `x86_64` and `aarch64` Linux (tested in CI on both architectures), with opt-in fractional BLE scan duty-cycling (`FLEETPODS_SCAN_ON_SECS` / `FLEETPODS_SCAN_OFF_SECS`) for shared Wi-Fi/Bluetooth radios.
- **Bluetooth health checks:** `./setup` and the panel detect missing Apple multi-host `DeviceID` settings and guard against Linux `CVE-2026-143309` BLE advertising crashes when `Privacy = device` is active on kernels prior to `6.12.120` / `6.18.66` / `7.3.7` / `7.4` (automatically retiring on patched kernels).
- **Multiple pairs of AirPods:** Several pairs are tracked at once, with the pair you are wearing or playing on taking over.
- **Listening controls:** Right-click the bar icon to cycle noise control (Off, Noise Cancellation, Transparency, Adaptive). The `fleetpods` command also sets the adaptive level, Conversation Awareness, single-bud noise cancellation, and what happens when you take the AirPods off, as each model supports them.
- **Ear detection:** Playback pauses when you take a bud out or lift a Max cup, and resumes when you put it back. When the AirPods come fully off, audio plays on your speakers and switches back automatically when you put them on again—even after a manual speaker change—while an explicit switch to the AirPods sink is honored. FleetPods resumes only playback it paused itself.
- **High-resolution microphone:** The AirPods microphone records at 64 kHz on AirPods Pro 3, Pro 2 (Lightning), and Max 2, keeping playback in stereo. It initializes and captures only while this machine owns the AirPods and stays hidden while the AirPods are off-ear, so background audio or mic apps never interrupt an iPhone or Mac or capture from unworn pods.
- **Live connection view:** See which devices hold each of the AirPods' two connections, which one is playing, pulsing outline feedback while a device connects or hands over a seat, nearby fleet machines, and battery for each bud, the case, or the headset.
- **Notifications:** Self-contained Omarchy overlay toasts with live AirPods artwork follow each connection from start to playing, display volume changes made on the AirPods, and show clickable fleet invitations (alongside a red bar indicator) when the panel is closed—following your Omarchy theme font, respecting Do Not Disturb and fullscreen windows, and compatible with Omarchy 4.5 / 4.6+ plugin isolation (`ShellIpc`) and horizontal or vertical bars.
- **Audio recovery & profile selection:** Prefers AAC stereo over SBC/SBC-XQ (preventing single-channel audio on AirPods Max 2), recognizes Asahi speaker DSP sinks, and automatically recovers PipeWire cards left on `off` or silent outputs; `fleetpods audio reset` does the same on demand.

## Road to 1.0

Version 1.0 targets:

- **Full AirPods hardware support:** Support the full Apple AirPods catalog, including AirPods, AirPods Pro, and AirPods Max, with each model tested on real hardware.
- **Matching artwork:** Model-specific artwork for standard AirPods, which still show an outline icon.
- **An explicit animation state machine:** Boil the plugin's accumulated animation rules down to a clear set of seat and connection states, with named actions for the transitions between them, replacing the transition logic that grew rule by rule.

**On hold: magic pairing.** Pairing the AirPods with one fleet machine so that every other member can use them without pairing again would mean installing a plugin into the system Bluetooth service, which needs root. FleetPods' daemon and plugin run purely in user space, so this is paused. The investigation is kept on the `fleet-pairing` branch.

Future versions may also include a macOS daemon that brings Apple computers into the FleetPods protocol, so every machine in the fleet can request and yield the AirPods the same way.

FleetPods includes a Rust daemon and an Omarchy plugin. Behavior is specified in [REQUIREMENTS.md](REQUIREMENTS.md).

## Layout

```
src/             the Rust daemon
  types.rs       shared words: addresses, clocks, evidence, model data
  pods/          this machine's AirPods: link, reports, saved preferences
  fleet/         the other computers: beacons, nearby hosts, enrollment, members, routes
  audio/         this machine's sound: playback, microphone, who is playing
  panel/         the socket verbs and the status snapshot
  linux/         signals, paths, BlueZ, and the control socket
  daemon.rs      the one struct; sends each command to one module
  daemon/        the connection session and when to reopen it
  step.rs        one input, one clock, a list of effects
  retry.rs       shared retry timing, budgets, and stale-reply rejection
  handshake.rs   the pairing-code exchange that admits a new member
  devices.rs     names of the Apple devices the AirPods have connected to
  bin/           fleetpodsd, fleetpods
plugin/          the Quickshell panel and its dot-mesh artwork
wireplumber/     the microphone hooks for WirePlumber 0.5
packaging/       the systemd user service
tests/           acceptance scenarios and real-boundary E2E tests
formal/          Stateright formal verification models
tools/artwork/   the artwork pipeline, previews, and logo
docs/            guides, design notes, and validation reports
```

`plugin/` holds the QML and `Model.js`. The Omarchy manifest at this repository root points at `plugin/Panel.qml`. The panel reads the status file and runs `fleetpods`. It does not import the crate. `src/panel/` is the daemon side of that same contract.

The socket is `$XDG_RUNTIME_DIR/fleetpods.sock`. The status file is `${XDG_STATE_HOME:-~/.local/state}/fleetpods/status.json`. An unset or unsafe runtime directory is an error. There is no `/tmp` fallback.

`pods`, `fleet`, and `audio` return effects. They do not open BlueZ or PipeWire themselves. Status JSON is not read back into a decision. The field map is [docs/status-fields.md](docs/status-fields.md). How the modules divide the work is [docs/architecture.md](docs/architecture.md).

## Install

On Omarchy with shell plugin support, install Rust and Cargo and the [build dependencies](docs/installation.md#requirements), then run from this checkout:

```sh
./setup
```

This builds FleetPods, installs its user service and microphone support, and enables the plugin in the bar. Open the FleetPods icon to get started. Pair your AirPods through Bluetooth if this is their first connection to the machine.

If you are migrating from the standalone AirPods (Omapods) plugin, stop and disable its daemon first (`systemctl --user disable --now librepods.service`) and remove its bar widget so the two daemons do not contend for Bluetooth. Your Bluetooth pairing stays intact.

All FleetPods runtime files install for your user only:

- the binaries go to `~/.local/bin`;
- the daemon becomes a `systemctl --user` service;
- the plugin goes to `~/.config/omarchy/plugins`;
- the microphone support goes to your WirePlumber config under `~/.local/share` and `~/.config`.

During `./setup`, if `/etc/bluetooth/main.conf` is missing FleetPods' Bluetooth settings (`DeviceID = bluetooth:004C:0000:0000` for AirPods multi-host sharing, LE scan intervals, and—on Linux kernels before `6.12.120` / `6.18.66` / `7.3.7` / `7.4`—disabling `Privacy = device` to avoid CVE-2026-143309), `./setup` asks before applying them with `sudo` (backing up the previous file first). If BlueZ's built-in user service `mpris-proxy.service` is installed and disabled, interactive `./setup` also offers to enable and start it (without restarting Bluetooth) so AirPods stem and Digital Crown taps control local media players. If you decline or run non-interactively, it prints the settings and command so you can apply them yourself. `./setup --bin-dir DIRECTORY` installs already-built binaries and skips the build and its dependency checks.

See the [installation guide](docs/installation.md) for cloning, first pairing, joining a fleet, and upgrades. See [support and known limitations](docs/support.md) for compatibility and troubleshooting.

## Remove

To remove the service, plugin, binaries, and microphone support:

```sh
fleetpods fleet reset   # optional: leave the fleet first, while the daemon runs
systemctl --user disable --now fleetpods.service
omarchy plugin remove io.github.danmacdonald.fleetpods --yes
rm -f ~/.local/bin/fleetpods ~/.local/bin/fleetpodsd
systemctl --user daemon-reload
```

Saved fleet membership, keyring records, and Bluetooth pairing stay in place for a later reinstall; the full removal steps, including the microphone files, are in the [installation guide](docs/installation.md#remove-fleetpods).

Check the connection with:

```sh
fleetpods status
```

To test joining a fleet again, run `fleetpods fleet reset` while the daemon is running. This resets only this machine’s fleet membership and keeps its AirPods pairing.

To remove a member and rotate the fleet's encryption and admin keys (locking the removed device out cryptographically), open **Fleet settings** in the plugin panel or run `fleetpods fleet remove <Bluetooth address>` (which prompts for your fleet passphrase). Other members catch up automatically when nearby, and AirPods pairings stay intact.

## License

FleetPods is dual-licensed under the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your option.

FleetPods uses permissive licenses to make it easy for others to use, improve, and build on the project, including in commercial products. I believe the lasting value of open source comes from the community, shared knowledge, and ecosystem around it. Making the code easy to reuse invites scrutiny and collaboration, helping that community grow and the software improve.
