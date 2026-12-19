# opendeck-pipewire

[![CI](https://github.com/sjourdois/opendeck-pipewire/actions/workflows/ci.yml/badge.svg)](https://github.com/sjourdois/opendeck-pipewire/actions/workflows/ci.yml)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/License-GPL--3.0--or--later-blue.svg)](LICENSE)

Native **Rust** PipeWire / WirePlumber audio control plugin for
[OpenDeck](https://github.com/nekename/OpenDeck) — **no Node.js**.

It is a plain Rust binary launched directly by OpenDeck, speaking the OpenAction /
Elgato Stream Deck WebSocket protocol through the
[`openaction`](https://crates.io/crates/openaction) crate, and driving audio
through the native [`pipewire`](https://crates.io/crates/pipewire) bindings.

Inspired by the Node.js plugin
[CronusAK/Pulse-Audio-Stream-Deck-Plugin](https://github.com/CronusAK/Pulse-Audio-Stream-Deck-Plugin),
reimplemented natively in Rust.

> This repository is the **source**. The installable plugin id is
> `fr.jourdois.pipewire.sdPlugin`, and the `.sdPlugin` bundle is a
> build artifact assembled from `assets/` + the compiled binaries.

## Features

| Action | Controllers | What it does |
|--------|-------------|--------------|
| **Output Volume** | Keypad · Encoder | Adjust the default output (sink) volume; live %-bar key image |
| **Output Device Volume** | Keypad · Encoder | Adjust the volume of a specific named output device |
| **Output App Volume** | Keypad · Encoder | Adjust the volume of a specific application (Firefox, Spotify, …), or of whichever game Steam is running |
| **Output Device** | Keypad · Encoder | Switch the system default output; pick several devices to cycle through them, with a per-device icon and name, or one key per device, dimmed while another device is active; can retarget a single stream instead of the default |
| **Input Volume** | Keypad · Encoder | Adjust the default input (mic/source) volume |
| **Input Device Volume** | Keypad · Encoder | Adjust the volume of a specific named input device |
| **Input Device** | Keypad · Encoder | Switch the system default input; pick several devices to cycle through them, with a per-device icon and name |
| **Push to Talk** | Keypad | Hold to talk (unmute the mic while held); optional push-to-mute |

Each **volume action** has an *On press* mode — **Volume up**, **Volume down**, or
**Toggle mute** — so a single action covers raising, lowering, and muting its target
(the default sink/source, a specific device, or an application). There is no separate
mute action: a mute button is just a volume action set to *Toggle mute*. On an
encoder the dial always rotates for volume and presses to mute, regardless of mode.

The **App Volume** key/dial shows a live level bar for the chosen application,
aggregated across its streams.

Its application list starts with **Running Steam game**: the key then follows
whichever game Steam is running, native or through Proton, from one game to the
next, without being set up again. A stream belongs to a game when its process,
or one of that process's parents, carries the `SteamGameId` (or `SteamAppId`)
Steam sets for the games it launches; the key is labelled with the game's name,
read from its Steam manifest. A non-Steam shortcut started from Steam counts
too, under its application name. With no game playing, the key reads
**"No game"** over the n/a bar, even with a custom label. Manifests are looked
up in a native Steam installation (`~/.steam/steam` or `~/.local/share/Steam`)
and the libraries it lists; the Flatpak build of Steam is not supported.

Every volume action **labels** itself: Output and Input Volume with the current
default device, the Device Volume and App Volume actions with their own target.
Each takes a custom label from the property inspector instead. On a Stream Deck+
the touchstrip always carries that label; the dial's preview in the OpenDeck
window only gets it if the label is one you typed, since that preview's title is
the field OpenDeck's own dial editor writes to and the plugin leaves it to you
otherwise.

The Device Volume and App Volume keys draw that label above their level bar,
**fitted to the key** by default: a long device or app name shrinks until it
fits, down to a legible minimum, and is cut with an ellipsis past that. The
property inspector's *Label size* slider sets a fixed size instead. A custom
label can span several lines (press Enter in the *Label* field); they are
centred above the bar, the last one shown ends in an ellipsis when the rest
don't fit, and on a dial's touchstrip they are joined into one line.

**Device names** are your own: in the device list of an Output Device or Input
Device key's property inspector, type a name over a device's to rename it. The
name belongs to the device, not to the key, so every key that shows that device
takes it at once — Output and Input Device, Output and Input Volume, and the
Device Volume actions — as do the property inspectors' device lists. Clear it to
get the device's own name back. A key's custom title or label still wins.

They leave their image to OpenDeck — the action's icon, or one you picked in
OpenDeck's own key editor — until the property inspector asks for an icon only the
plugin can pick: a per-device icon, or on the Output Device key an icon for when
the key is inactive, or the greyed-out look of *Disable*. From that point the plugin
draws the key, and OpenDeck's image for it is lost: the volume actions, which draw a
live level bar, own their key image the same way.

Every volume action's **bar colours** (unmuted and muted) are configurable in the
property inspector, along with a **custom icon** — fitted to a transparent 128×128
square when you pick it, so nothing is stretched — and an optional **limit to 100%**
(otherwise volume can boost to 150%). When muted, a keypad key gets a bold diagonal
slash in the mute colour; on a Stream Deck+ touchstrip (which can't draw the slash)
the value and bar turn the mute colour instead.

The bar is full at 100%. Past that it compresses to span 0–150%: green up to
100%, orange up to 130%, magenta beyond. A touchstrip bar takes one colour, so
there it turns orange, then magenta.

When the target stream is **unavailable** — no default device, a configured device
that's gone, an app that isn't playing — the key and the encoder touchstrip show
**"n/a" over a full bar** in a colour of its own (yellow by default).

On a **Stream Deck+**, the volume actions render a live percentage and a level bar
on the touchstrip (via `setFeedback`), beside whatever icon the dial carries, and
every encoder action responds to dial rotation, dial press and touch. The dials
switch to a shipped layout (`layouts/volume.json`, `$B1`-based with a larger title
font) at runtime, so dials already on a profile pick it up without being re-added.

A dial's **icon** is the plugin's from the moment the property inspector sets one:
as with the Output Device key, OpenDeck's own image for it is then lost. Leaving it
unset leaves your picture alone — the plugin only ever sets that image, never
clears it.

Keys re-render **live** when a device's volume or mute changes outside the plugin
(wpctl, pavucontrol, media keys, another app…), reflected through a PipeWire watch
channel.

**Output Device** and **Input Device** set the *configured* default, as
`wpctl set-default` does, so WirePlumber keeps the choice instead of falling back
to a device picked earlier in another tool. Virtual devices
(`Audio/Sink/Virtual`, `Audio/Source/Virtual`), such as a filter chain's
noise-cancelled mic, are listed with the others; WirePlumber's hidden
`Internal` nodes are not. Picking the microphone of a **Bluetooth headset** that is in a
playback-only profile (A2DP) switches the headset to a profile with a microphone
(headset / hands-free) first, as desktop sound settings do; the switch is not
saved, so the headset keeps the profile you chose for it.

Volume changes are applied on the **device Route** for sinks with a hardware
mixer (such as USB headsets) and on the **node Props** for software
sinks — chosen automatically, including across live hardware-profile switches.

> **Linux only.** This plugin talks to PipeWire directly; there is no PulseAudio
> or Windows/macOS backend.

## Requirements

- A running **PipeWire** + **WirePlumber** session.
- **OpenDeck ≥ 2.13.1** — for the Stream Deck+ encoder touchstrip feedback. Earlier
  releases still run the keypad actions, but not the dial feedback.

## Install

Install **PipeWire Audio (Native)** from OpenDeck's plugin store; OpenDeck then
offers each new release as an update.

**Manual install:** unzip a release's `fr.jourdois.pipewire.sdPlugin.zip` into
`~/.config/opendeck/plugins/` and restart OpenDeck, or build it yourself:

1. Build the binary (see below).
2. Assemble the plugin directory `fr.jourdois.pipewire.sdPlugin/`:
   ```
   fr.jourdois.pipewire.sdPlugin/
   ├── manifest.json            (from assets/)
   ├── icons/                   (from assets/)
   ├── layouts/                 (from assets/)
   ├── propertyInspector/       (from assets/)
   └── <target-triple>/bin/opendeck-pipewire
   ```
   Everything but the binary is the contents of `assets/`, copied as-is; the
   binary goes at `<target-triple>/bin/opendeck-pipewire`, e.g.
   `x86_64-unknown-linux-gnu/bin/opendeck-pipewire`.
3. Copy that directory into `~/.config/opendeck/plugins/` and restart OpenDeck.

> **Updating an installed plugin:** OpenDeck snapshots each action's definition
> into your profile when you place it, and re-reads it only when the plugin
> **version** changes. After updating the plugin, bump the version (this repo does
> so per release) and **re-create (delete and re-add) any already-placed buttons**
> so they pick up the new icons, states, and settings — a restart alone won't
> refresh existing buttons.

## Build from source

The `pipewire` crate generates bindings with `bindgen`, so it needs the system
headers **and** libclang. On Debian/Ubuntu:

```bash
sudo apt install libpipewire-0.3-dev libspa-0.2-dev clang libclang-dev pkg-config
```

Then:

```bash
# Quick dev/release build for the host target:
cargo build --release      # -> target/release/opendeck-pipewire

# Multi-target packaging (mirrors OpenDeck's built-in plugins) — needs deno:
deno run -A build.ts <outDir> x86_64-unknown-linux-gnu
```

The binary is meant to be launched by OpenDeck; run by hand, it only prints a
usage note.

CI builds the release `.sdPlugin` bundle (x86_64 + aarch64 Linux) automatically —
see `.github/workflows/release.yml`. Pushing a `v*` tag attaches the zipped bundle
to the GitHub release; `.github/workflows/ci.yml` runs fmt + clippy + build + tests on every
push.

Runtime PipeWire tools (`wpctl`, `pw-dump`, `pactl`) are **not** used by the
plugin — audio control is fully native — but are handy for debugging.

## License

GPL-3.0-or-later — see [`LICENSE`](LICENSE). (OpenDeck is GPL-3.0-or-later; the
`openaction` SDK crate is MIT, so this choice is by convention, not obligation.)

## Credits

- Plugin SDK: [`openaction`](https://crates.io/crates/openaction) / the
  [OpenAction API](https://openaction.amankhanna.me/) and
  [OpenDeck](https://github.com/nekename/OpenDeck) by Aman Khanna (nekename).
- Inspiration: [CronusAK/Pulse-Audio-Stream-Deck-Plugin](https://github.com/CronusAK/Pulse-Audio-Stream-Deck-Plugin).

## Contributors

- [Maximilian Hildebrand (m10x)](https://github.com/m10x) — volume appearance
  options, the unavailable state and dial previews
  ([#1](https://github.com/sjourdois/opendeck-pipewire/pull/1)).
- [Matthew Quinton (MJQ7)](https://github.com/MJQ7) — resizable and multiline key
  labels, and the boost on the level bar
  ([#4](https://github.com/sjourdois/opendeck-pipewire/pull/4)).
