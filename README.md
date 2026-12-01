# Polar Station

Polar Station is a native workstation for terminals and coding agents on
macOS and Linux. Organize local and SSH workspaces, work with Codex, and use
voice input alongside your terminal.

## Download and install

Download the [latest macOS release](https://github.com/WhitePolarPanda/polar-station/releases)
for **Apple Silicon Macs**. Open the DMG and drag Polar Station to Applications.
The release page lists supported macOS versions and known limitations.
Linux users can build from source using the instructions below.

## Getting started

Create or select a local or SSH workspace. Use Settings to configure coding
agents and voice input. The selected target's tmux can be installed by Polar
Station. Codex account login and voice-service credentials remain yours to set
up. macOS asks for microphone permission when recording is first requested.

The iPhone Companion is currently unavailable in this public build.

## Build and contribute

Run `python3 build-macos.py --help` or `python3 build-linux.py --help`.
See [macOS](BUILD_MACOS.md) or [Linux](BUILD_LINUX.md) prerequisites and commands.
Both entries compile editable source, including ZIP downloads, using pinned
Ghostty and Godot sources. Export and release tools are maintained separately.

Report problems in [Issues](https://github.com/WhitePolarPanda/polar-station/issues)
with your version, operating system and steps to reproduce.

## Source and release history

This repository starts from a curated source snapshot exported from the Polar
monorepo. The monorepo retains the full development history. Incomplete features
and private security components remain in the monorepo. Standalone SSH key
storage and OAuth libraries may be considered for release after security testing.

## License

First-party code is licensed under [AGPL-3.0-only](LICENSE). Third-party
components retain their own terms; see [third-party notices](THIRD_PARTY_NOTICES.md).
Binary releases include full notices and source/rebuild directions.
