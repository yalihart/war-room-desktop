# War Room

A fast, native desktop app for live Israel rocket and emergency alerts, built in Rust and Slint for **Windows, macOS, and Linux**.

War Room watches the Tzofar (Tzeva Adom) alert feed, maps active alerts in real time, and lets you set custom rules for the places you care about—controlling alert priority, pop-up cards, sounds, and window focus. It supports **English and full right-to-left Hebrew**, runs with **no accounts, no AI, and no telemetry**, and includes every feature with no paywalls or licensing.

> **Disclaimer:** War Room is an independent desktop client for the Tzofar feed. It is **not affiliated with the Home Front Command (Pikud HaOref)** or Tzofar. Do not rely on it as your sole life-safety alert channel.

![Live view, English](docs/screenshots/live-en.png)

*Live view with test alerts (southern Negev and the Upper Galilee). Alerts shown in all screenshots are simulated or sample data, not real events.*

## Install

Download the latest build from the [Releases page](https://github.com/yalihart/war-room-desktop/releases): `warroom-windows-x64.exe` for **Windows**, `warroom-macos-universal.dmg` for **macOS (universal)**, or `warroom-linux-x64.AppImage` for **Linux** (make it executable with `chmod +x`, then run it).

### First-launch security warning

Builds are not currently signed with a paid Windows or Apple developer certificate, so your operating system may show a warning the first time you open the app:

- **Windows (SmartScreen):** Click **More info**, then **Run anyway**.
- **macOS (Gatekeeper):** Right-click the app and choose **Open** (or allow it in **System Settings → Privacy & Security**).

In-app updates *are* cryptographically signed with an Ed25519 key (see [Automatic updates](#automatic-updates)).

## Features

- **Live alerts and offline map:** Connects to the Tzofar WebSocket feed with automatic reconnect. Active alerts appear on a bundled vector map of Israel (built from [Natural Earth](https://www.naturalearthdata.com) data—no external map servers required), alongside an active-alerts list and an alert card with shelter countdown and an Acknowledge button.
- **Priority rules:** Create ordered rules matching specific places, whole areas, alert types, and drills. Each rule sets a priority (low to critical), whether to show an alert card, whether to bring the window to the front, and which sound to play. The first matching rule from the top wins, and a locked nationwide-alert rule stays at the top.
- **English and first-class Hebrew (RTL):** Switch to Hebrew in Settings to mirror the entire interface right-to-left—tabs, lists, alert cards, and map controls—using Hebrew catalog place names.
- **Searchable history & CSV export:** Stores alert history locally on your computer. Search by place, filter by alert type, and export to CSV.
- **Built-in simulator:** Send test alerts, early warnings, event-over messages, sequences, and load tests through the real alert path. Test alerts are tagged as tests in History.
- **Flexible audio:** Separate sounds for matched alerts, unmatched alerts, and event-over notices, with volume controls, a mute switch (silences audio while keeping alert cards and window focus active), and an option to stay silent when an event ends.
- **Wall mode:** Full-screen map-only view on any monitor you choose.
- **Desktop integration:** Start with your computer, start minimized, remember window position, keep a single instance running, and save settings/rules safely with an automatic backup copy. Includes a system tray icon on Windows.
- **Optional News window (off by default):** Disabled out of the box so alerts stay noise-free. If you turn it on in Settings, you can view public Telegram web previews and RSS/Atom feeds you configure in a separate window (see [Privacy](#privacy)).

## More screenshots

*All alerts shown below are from the built-in simulator or sample test data.*

![Live view, Hebrew](docs/screenshots/live-he.png)

*Hebrew interface: the entire window lays out right-to-left.*

![Rules](docs/screenshots/rules.png)

*Rules: first match from the top wins (example rules shown).*

![History](docs/screenshots/history.png)

*History: search by place, filter by alert type, and export to CSV (sample data).*

![Simulator](docs/screenshots/simulator.png)

*Simulator: trigger test alerts, early warnings, and event-over messages.*

![Settings](docs/screenshots/settings.png)

*Settings: sounds, volume, alert cards, language, and appearance.*

## Platform status

- **Linux (X11):** Tested.
- **Windows and macOS:** Supported by the code, but not yet fully verified on hardware. The system tray icon and registry-based start-with-computer option are Windows-only.
- **Linux (Wayland):** Not yet verified.

## Privacy

- **No telemetry, no analytics, no accounts, and no AI.**
- **Local data only:** Alert history, rules, and settings stay on your computer.
- **Network connections:** War Room makes only two connections by default:
  1. The live alert feed (`wss://ws.tzevaadom.co.il/socket`).
  2. An anonymous GitHub API check for the latest release of `yalihart/war-room-desktop` shortly after startup and roughly every six hours. It sends no identifying information.
- **Optional News window:** Off by default. If you enable it, the app fetches only the public Telegram web previews and RSS/Atom feeds you configure and displays them in a separate window. No AI is used, nothing is sent anywhere, and alerts never wait on news.

## Automatic updates

War Room checks for updates in the background and can install them automatically (on by default; can be turned off in Settings). Every release manifest is signed with an Ed25519 key, and the app verifies each download against its built-in public key before installing.

---

## Build from source

Requires [Rust](https://rustup.rs). The repository pins Rust `1.95.0` in `rust-toolchain.toml`, so `rustup` selects it automatically.

```sh
cargo build -p warroom --bin warroom
cargo build --release -p warroom --bin warroom
```

The compiled binary is written to `target/debug/warroom` or `target/release/warroom`.

### Linux build dependencies

Install `pkg-config` and the development headers for fontconfig, ALSA, and OpenSSL. On Debian or Ubuntu:

```sh
sudo apt install pkg-config libfontconfig1-dev libasound2-dev libssl-dev
```

Standard X11 or Wayland desktop libraries are loaded at runtime.

## Releasing (maintainers)

Every push to `main` (including a merged pull request) publishes the next GitHub Release. No manual tag is required.

1. Optionally add a `## [X.Y.Z]` entry to `CHANGELOG.md` for the notes. If that section is missing, the release uses GitHub's generated notes.
2. Push or merge to `main`. The `release` workflow chooses the version, stamps it into the build (the committed `Cargo.toml` is left unchanged), builds Windows, macOS (universal), and Linux packages, signs the update manifests with `WARROOM_UPDATE_SIGNING_KEY_PEM`, verifies the signatures using the app's own verifier, and publishes a GitHub Release tagged `vX.Y.Z` on the commit that was built.
3. The first release is `v0.1.0`. Each later change to `main` gets the next patch (`0.1.1`, `0.1.2`, …). To jump the minor or major number, raise `version` under `[workspace.package]` in `Cargo.toml` above the latest release; that version is used instead.

The version compiled into the binaries equals the release tag and the signed manifests, so the in-app updater sees each new release as newer. Pull requests and forks do not run this workflow and never receive the signing key. A manual run from the Actions tab is a dry run: it builds, signs, and verifies, and does not publish.

Required secrets, optional OS code-signing secrets, asset names, and the dry-run option are documented in [`crates/warroom-update/UPDATER-KEYS.md`](crates/warroom-update/UPDATER-KEYS.md) (section 4).

## Third-party data & fonts

Bundled map data (Natural Earth, public domain), alert place outlines, and bundled fonts (IBM Plex Sans Hebrew, SIL OFL 1.1) are documented in [NOTICE](NOTICE).

## License

War Room is free software, licensed under the **GNU General Public License v3.0** ([LICENSE](LICENSE)). Third-party data, fonts, libraries and audio are listed in [NOTICE](NOTICE).
