# Changelog

Each release gets a section headed `## [X.Y.Z]`; the release workflow uses it as the release notes (see
`crates/warroom-update/UPDATER-KEYS.md`, section 4).

## [Unreleased]

- Release workflow (`.github/workflows/release.yml`): builds Windows, macOS (universal) and Linux packages, signs the update manifests and publishes a GitHub Release in this repository.
- A push to `main` publishes the next release automatically (`v0.1.0` first, then the next patch). The workflow stamps that version into the build so the binary, the signed manifests and the tag match.
- The in-app updater now reads this repository's Releases.
