# Install FleetPods

FleetPods installs for the current user. Run these steps from an Omarchy desktop session.

## Requirements

- Omarchy with the shell plugin system and `omarchy plugin` commands.
- Bluetooth with support for scanning and advertising over Bluetooth Low Energy.
- PipeWire, WirePlumber 0.5, BlueZ, and an unlocked login keyring providing Secret Service, such as GNOME Keyring.
- Git, Rust and Cargo, a C compiler, and pkg-config for building from source.

Install the native build dependencies and Qt modules:

```sh
omarchy pkg add base-devel git pkgconf ffmpeg pipewire libpulse dbus qt6-5compat qt6-svg
```

If you do not already have Rust and Cargo, install them:

```sh
omarchy pkg add rust
```

An existing Rust toolchain is fine. Make sure `cargo` and `~/.local/bin` are on your PATH. FleetPods does not declare a minimum Rust version; use a current stable toolchain.

## Build and install

```sh
git clone https://github.com/DanMacDonald/fleetpods.git
cd fleetpods
./setup
```

The installer builds the daemon and CLI, checks `/etc/bluetooth/main.conf` for AirPods multi-host Bluetooth settings, enables the user service, adds the plugin to the bar, and installs microphone support. It restarts WirePlumber when the microphone hooks change, which briefly interrupts audio.

## Bluetooth configuration

AirPods only keep two simultaneous connections with hosts that advertise Apple's Bluetooth vendor ID (`0x004C`). Without it, BlueZ advertises the default Linux Foundation ID and AirPods evict other Omarchy computers whenever this machine connects (and vice versa), including on dual-boot Macs running Omarchy.

When run interactively, `./setup` checks `/etc/bluetooth/main.conf` and prompts before applying changes with `sudo` (backing up the previous file first). On Linux kernels prior to `6.12.120`, `6.18.66`, `7.3.7`, or `7.4`, it also comments out `Privacy = device` if present to avoid CVE-2026-143309 BLE advertising RPA timer crashes; `fleetpodsd` disables BLE advertising at runtime on affected kernels while `Privacy` is active, and automatically retires the guard once you boot a patched kernel (or set `FLEETPODS_ALLOW_PRIVACY=1`). It ensures these settings are present and restarts `bluetooth.service`:

```ini
[General]
DeviceID = bluetooth:004C:0000:0000
#Privacy = off

[LE]
ScanIntervalDiscovery=72
ScanWindowDiscovery=18
```

If you ran `./setup` non-interactively or skipped the prompt, update `/etc/bluetooth/main.conf`, restart Bluetooth (`sudo systemctl restart bluetooth.service`), and confirm `bluetoothctl show` reports `Modalias: bluetooth:v004Cp0000d0000`. If `Privacy = device` was active on the current boot while `fleetpodsd` was running, reboot once cleanly after disabling it so any already-armed kernel RPA timer is cleared.

When run interactively, `./setup` also checks whether BlueZ's built-in user service `mpris-proxy.service` is installed and disabled, and offers to enable and start it (without restarting Bluetooth or touching masked/already-enabled units) so AirPods stem and Digital Crown taps control local media players. Non-interactive runs leave it unchanged and print the command; you can disable it anytime with `systemctl --user disable --now mpris-proxy.service`.

Confirm the service is running:

```sh
systemctl --user is-active fleetpods.service
fleetpods status
```

The service should report `active`. Being unpaired on a fresh install is expected. Open the FleetPods icon for pairing guidance.

## First connection

Pair the AirPods separately on each Omarchy machine through its Bluetooth panel. For AirPods Pro 3, leave both buds in the open case and double-tap the front until the light flashes white. Select the AirPods in the Bluetooth panel and leave the case open until pairing and connecting finish.

FleetPods uses nearby case reports to show instructions for the detected model. Follow those instructions for other models; their support is described in [Supported hardware](support.md).

To share between Omarchy machines, install FleetPods on both and keep them nearby. Select **Add to fleet** to invite a nearby computer, or **Join fleet** to join one that already has a fleet. Enter the displayed code on the invited computer. Joining is complete when both computers confirm success. Bluetooth pairing and fleet joining are separate steps.

If you already belong to another fleet, joining asks whether to leave it on this computer. Declining an incoming invitation ends that invitation.

For calls or recording, choose your AirPods as the input device in the application's audio settings. FleetPods supplies the high-resolution input for AirPods Pro 3, Pro 2 A2698 and Max 2 A3454 while keeping the stereo playback profile. See the [microphone validation notes](support.md#microphone-and-case-display) for tested behavior. Other pairs keep the stock Bluetooth input.

## Upgrade

Update all fleet laptops together. Each laptop checks in with every other member over Bluetooth. If a member is out of range for 30 seconds, fleet switching and fleet administration pause. Local AirPods playback and your saved pairing stay available. Wake all the laptops and keep them nearby with Bluetooth on to resume automatically. A one-member fleet only needs its own matching device key and Bluetooth adapter.

Removing a member rotates the encryption keys immediately. A laptop that misses the removal notice can still use the old roster for up to 30 seconds. This limit requires the updated daemon on every laptop. Versions through 0.7.5 do not enforce it. Remove a laptop before taking it permanently offline. If a missing laptop cannot return and confirmation has expired, the remaining laptops can each reset their local fleet and pair again.

From a checkout that follows `master`, run:

```sh
git pull --ff-only
./setup
```

A checkout of a release tag, such as one cloned with `--branch v0.8.0`, has no branch to pull. Check out the newer tag instead:

```sh
git fetch --tags
git checkout v0.8.0
./setup
```

Saved pairing, fleet membership, and preferences are kept. If the bar still shows an old view after an upgrade, reload its cached components:

```sh
omarchy restart shell
```

To install binaries you have already built for the target machine, use `./setup --bin-dir /path/to/binaries`. That directory must contain both `fleetpods` and `fleetpodsd`; the plugin and microphone files still come from the checkout.

## Remove FleetPods

These steps remove the service, plugin, binaries, and microphone hooks:

```sh
systemctl --user disable --now fleetpods.service
omarchy plugin remove io.github.danmacdonald.fleetpods --yes

rm -f "$HOME/.local/bin/fleetpods" "$HOME/.local/bin/fleetpodsd" \
  "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/fleetpods.service" \
  "${XDG_CONFIG_HOME:-$HOME/.config}/wireplumber/wireplumber.conf.d/90-fleetpods-microphone.conf" \
  "${XDG_DATA_HOME:-$HOME/.local/share}/wireplumber/scripts/fleetpods-microphone.lua"

systemctl --user daemon-reload
systemctl --user restart wireplumber
```

Omarchy backs up the plugin folder installed by `./setup`. Saved FleetPods data, keyring records, and Bluetooth pairing remain available for a later reinstall. The last command briefly interrupts audio while removing microphone support.

To leave this computer's fleet before uninstalling, run `fleetpods fleet reset` while its daemon is still running. To revoke this computer from another member's fleet and rotate the fleet's encryption and admin keys, open **Fleet settings** in the plugin or run `fleetpods fleet remove <Bluetooth address>` (which prompts for your fleet passphrase). Removing a member locks it out of all future fleet traffic and updates remaining members automatically when nearby.

For connection problems, see [Support and troubleshooting](support.md).
