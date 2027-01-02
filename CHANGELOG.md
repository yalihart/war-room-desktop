# Changelog

Each release gets a section headed `## [X.Y.Z]`; the release workflow uses it as the release notes (see
`crates/warroom-update/UPDATER-KEYS.md`, section 4).

## [Unreleased]

- Releases publish 6 assets: the Windows `.exe`, a macOS `.dmg`, a Linux `.AppImage`, one merged `manifest.json` with its `manifest.json.sig`, and `SHA256SUMS.txt`. The first release after v0.1.0 also keeps the legacy per-platform manifests and the macOS `.zip` and Linux `.tar.gz`, so installed v0.1.0 clients can update (14 assets, transitional).
- The in-app updater reads the merged `manifest.json`, picks its own platform, and installs `.dmg` and `.AppImage` packages.

- Release workflow (`.github/workflows/release.yml`): builds Windows, macOS (universal) and Linux packages, signs the update manifests and publishes a GitHub Release in this repository.
- A push to `main` publishes the next release automatically (`v0.1.0` first, then the next patch). The workflow stamps that version into the build so the binary, the signed manifests and the tag match.
- The in-app updater now reads this repository's Releases.
