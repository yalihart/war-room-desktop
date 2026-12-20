# Changelog

Each release gets a section headed `## [X.Y.Z]`; the release workflow uses it as the release notes (see
`crates/warroom-update/UPDATER-KEYS.md`, section 4).

## [Unreleased]

- Release workflow (`.github/workflows/release.yml`): builds Windows, macOS (universal) and Linux packages, signs the update manifests and publishes a GitHub Release in this repository.
- The in-app updater now reads this repository's Releases.
