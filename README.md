# FleetPods

**Switch your AirPods between your iPhone and Omarchy as you would with a MacBook.**

[![plugins.omarchy.org: listed](https://img.shields.io/badge/plugins.omarchy.org-listed-8957e5)](https://plugins.omarchy.org/plugin.html?id=io.github.danmacdonald.fleetpods)
[![version](https://img.shields.io/github/v/release/DanMacDonald/fleetpods?include_prereleases&label=version&color=0a7bbb)](https://github.com/DanMacDonald/fleetpods/releases)

![FleetPods showing AirPods Pro 3 connected to iPhone and omarchy-xps alongside Mac, MacBook Pro, omarchy-mbp, lg-gram, and AirPods Max 2](preview.png)

Watch a video on your laptop, then start a podcast on your iPhone. Your AirPods switch to the podcast, and FleetPods pauses the video in supported apps.

Open the panel to **see both connections**, check which device is playing, and see **how much battery is left**.

You only need FleetPods on your laptop. If you use more than one Omarchy computer, [fleet mode](#switching-between-omarchy-computers) lets your AirPods follow you between them.

**FleetPods is in beta.** [Check your AirPods model](#supported-airpods) or [get started](#install).

## Switching between your iPhone and laptop

Your AirPods can stay connected to both devices at once. FleetPods uses Apple's accessory protocol to talk directly to your AirPods over Bluetooth. You can leave the Bluetooth menu closed.

- **Press play on your laptop.** FleetPods pauses supported apps while your AirPods connect, then resumes playback on your AirPods. If the connection times out, audio can play through your speakers.
- **Press play on your iPhone.** Your AirPods switch back to your phone. FleetPods pauses supported apps on your laptop so you can pick up where you left off.
- **Keep listening on your phone.** A notification sound, a muted video, or moving the mouse on your laptop won't interrupt you.

FleetPods can pause and resume apps that support MPRIS, the Linux protocol for controlling media players. Even without MPRIS, a game or browser tab that plays sustained audio can trigger a switch. The app keeps playing, but FleetPods tries to mute its audio while your AirPods connect so it doesn't play through your speakers.

| | |
| :---: | :---: |
| <img src="docs/images/fleetpods-toast-connecting.gif" width="380" alt="Animated FleetPods notification for AirPods Pro 3 stepping through Connecting, Preparing audio, Routing audio, and Playing"><br>*Switching to your laptop* | <img src="docs/images/fleetpods-toast-volume.gif" width="380" alt="Animated FleetPods volume notification for AirPods Max 2 quickly turning down and dialing slightly back up to settle"><br>*Adjusting the volume with the Digital Crown* |

## Use the AirPods microphone and keep stereo sound

Join a call or record a voice note while your music stays in stereo. FleetPods supports **high-resolution microphone recording at 64 kHz** on AirPods Pro 3, AirPods Pro 2 with a Lightning case, and AirPods Max 2.

Choose your AirPods as the microphone in your app's audio settings.

## Switching between Omarchy computers

Say you're listening to music on your iPhone with your laptop nearby. You sit down at your desktop. Your AirPods already have two connections, one to your phone and one to your laptop.

With **fleet mode**, your laptop can give its connection to your desktop while the music keeps playing on your phone. Press play on the desktop when you're ready to switch.

Your computers exchange encrypted messages over Bluetooth. You don't need a cloud account.

## FleetPods vs. OmaPods

[OmaPods](https://github.com/thisisgm/omarchy-pods), its [maintained fork](https://github.com/cempack/omapods), and the [LibrePods](https://github.com/librepods-org/librepods) project behind them showed me what AirPods could do on Omarchy. I'm grateful to their authors for inspiring me to explore automatic switching. I wrote FleetPods independently, from scratch.

| Feature | FleetPods | OmaPods |
| --- | :---: | :---: |
| Automatic switching between iPhone and Omarchy | Yes | No |
| Automatic switching between Omarchy computers | Yes | No |
| Pause supported apps when your iPhone takes over | Yes | No |
| High-resolution microphone with stereo playback | [Yes, on supported models](#use-the-airpods-microphone-and-keep-stereo-sound) | No |
| See both AirPods connections in the panel | Yes | No |
| Track multiple pairs of AirPods | Yes | No |
| Battery levels | Yes | Yes |
| Pause when you take an AirPod out | Yes | Yes |
| Change noise control modes | Right-click bar icon | Panel and shortcuts |
| Dedicated listening settings in the panel | No | Yes |

## What the panel shows

![FleetPods showing omarchy-mbp playing alongside omarchy-xps in the Omarchy seat, Reconnect in the Apple seat, one bud docked in the open case, and live battery levels](docs/images/fleetpods-omarchy-playback.png)

See which devices are connected, which one is playing, and which computers are nearby. Check the battery for each earbud and the case, or for your AirPods Max.

To switch manually, click your Omarchy computer in the panel. To make room for your Apple device, click **Reconnect**.

> [!NOTE]
> After you pause on a Mac, the panel may show it as playing for another 5 to 10 seconds. An iPhone usually reports the pause right away.

## Setting up a fleet

![FleetPods Fleet settings modal showing omarchy-xps, omarchy-mbp, and lg-gram with member removal, Change password, and Sign out controls](docs/images/fleetpods-fleet-settings.png)

1. [Install FleetPods](#install) and pair your AirPods separately on each Omarchy computer.
2. Keep the computers nearby. Choose **Add to fleet** on one and **Join fleet** on the other.
3. Enter the six-digit code on the invited computer. Wait for both computers to confirm.

Use your fleet password to add or remove computers in **Fleet settings**. Remove a computer before you retire it.

Keep all fleet computers awake and nearby. If one goes out of range for 30 seconds, fleet switching pauses until it returns. You can still use your AirPods on each computer.

## Supported AirPods

![FleetPods showing AirPods Max 2 connected to iPhone and omarchy-xps alongside nearby AirPods Pro 3 in their closed case](docs/images/fleetpods-airpods-max.png)

If you own more than one pair, FleetPods follows the pair you put on or start using. Each pair keeps its own listening settings.

| AirPods | Status | Panel&nbsp;artwork |
| --- | --- | --- |
| AirPods&nbsp;Pro&nbsp;3 | Tested for switching, battery levels, listening controls, and microphone recording | Dot&#8209;mesh&nbsp;earbuds&nbsp;and&nbsp;case |
| AirPods&nbsp;Max&nbsp;2 | Tested for switching, detecting when you lift either ear cup, and microphone recording | Dot&#8209;mesh&nbsp;headset |
| AirPods&nbsp;Pro&nbsp;2 | Limited testing. Microphone checked on the Lightning model only. | Dot&#8209;mesh&nbsp;earbuds&nbsp;and&nbsp;case |
| Other&nbsp;AirPods | Untested. FleetPods may detect your AirPods and offer some controls. | Outline&nbsp;icon |

See [support and known limitations](docs/support.md) for the details of what was tested.

## Everyday controls

- **Pause and resume.** Take out an earbud or lift an AirPods Max ear cup to pause. Put it back to resume. FleetPods only resumes playback it paused.
- **Switch to speakers.** Take your AirPods off completely to use your speakers. Put them back on to switch back, even if you chose the speakers manually.
- **Change noise control.** Right-click the bar icon to cycle through the modes your AirPods support. The `fleetpods` command also lets you adjust settings such as Conversation Awareness.

Connection and volume notifications follow your Omarchy theme and stay hidden during Do Not Disturb and in full-screen apps.

## Road to 1.0

The goal is to test every AirPods model on real hardware, give each model its own artwork, and make connection animations smoother.

For now, pair your AirPods with each computer separately. Sharing a single pairing across the fleet is on hold because it would require changes to the system Bluetooth service.

## Install

FleetPods runs on Omarchy PCs and Apple Silicon Macs running Omarchy. Check the [installation requirements](docs/installation.md#requirements) before you start.

If you're switching from OmaPods, remove its bar widget and run the following command to stop its background service. Your AirPods stay paired.

```sh
systemctl --user disable --now librepods.service
```

To install FleetPods from source, open a terminal and run these commands.

```sh
git clone https://github.com/DanMacDonald/fleetpods.git
cd fleetpods
./setup
```

The installer adds FleetPods to your bar and sets up the microphone. It asks before changing system Bluetooth settings and backs them up first. If it offers to enable media controls, accept to use the stem or Digital Crown to pause and resume playback.

Open FleetPods in the bar. If you haven't paired your AirPods with this computer yet, follow the [first connection instructions](docs/installation.md#first-connection).

See the [upgrade guide](docs/installation.md#upgrade) or [troubleshooting tips](docs/support.md#troubleshooting) for help.

## Remove

Follow the [removal instructions](docs/installation.md#remove-fleetpods) to uninstall the plugin, background service, and microphone support. Your Bluetooth pairing stays intact.

## License

FleetPods is dual-licensed under the [MIT License](LICENSE-MIT) or the [Apache License 2.0](LICENSE-APACHE), at your option.

FleetPods uses permissive licenses to make it easy for others to use, improve, and build on the project, including in commercial products. I believe the lasting value of open source comes from the community, shared knowledge, and ecosystem around it. Making the code easy to reuse invites scrutiny and collaboration, helping that community grow and the software improve.
