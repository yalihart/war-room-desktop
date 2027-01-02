# Updater: keys, release layout, and maintainer tasks

The client (`warroom-update`) reads **GitHub Releases of `yalihart/war-room-desktop`** (the app's own repository) with one anonymous `GET`, verifies an
**ed25519 signature** with a public key compiled into the app, and only then downloads. There is no token and no private URL
in any client build.

The channel is this repository's own Releases page. Until the first release is published, or when the latest release
cannot be read, the anonymous check answers 404 and the app stays quiet. The real key pair exists
(section 2) and its public half is in the code. No release has been published yet.

## 1. What is in the code today

| Constant (`src/config.rs`) | Value now | Meaning |
|---|---|---|
| `UPDATE_OWNER` / `UPDATE_REPO` | `yalihart` / `war-room-desktop` | The only two things to change if the channel moves. |
| `UPDATE_PUBKEY` | `[11, 19, 128, 85, 182, 25, 196, 4, 144, 157, 80, 53, 179, 63, 247, 255, 125, 2, 95, 121, 13, 2, 213, 89, 0, 55, 127, 86, 59, 217, 163, 80]` | The real release key. All zeros would mean "updates are not configured" (no network request at all). |

Until the first release is published, `releases/latest` answers 404. The client treats 404, and 403 without rate-limit
headers, as "no update information": it logs one line, shows nothing, and the alert path is unaffected. Updating is
also off whenever the operator turns off Automatic updates.

## 2. The update key (made offline, once)

The key pair was generated with the recipe below on 30 Nov 2026. The private half (`war-room-update-key.pem`) is kept
offline by the maintainer; to use the release workflow its PEM is also stored as the Actions secret `WARROOM_UPDATE_SIGNING_KEY_PEM`. If it is lost or its custody is in
doubt before the first release, generate a new pair with this recipe and replace `UPDATE_PUBKEY` **before** any build
ships; after a release, see the rotation note below.

On a trusted machine that is **not** a CI runner. OpenSSL 3 (macOS: `brew install openssl@3`, then use its `openssl`).

```sh
umask 077
openssl genpkey -algorithm ed25519 -out war-room-update-key.pem        # THE SECRET. Never in git, never in CI logs.
openssl pkey -in war-room-update-key.pem -pubout -outform DER -out war-room-update-pub.der
# the public key is the last 32 bytes of the DER file, as 32 numbers for the Rust constant:
python3 - <<'PY'
d = open("war-room-update-pub.der", "rb").read()[-32:]
print("pub const UPDATE_PUBKEY: [u8; 32] = [" + ", ".join(str(b) for b in d) + "];")
PY
```

* Paste that line over `UPDATE_PUBKEY` in `crates/warroom-update/src/config.rs` (a test there checks it is a valid
  ed25519 point).
* Keep `war-room-update-key.pem` offline: a password manager attachment or an encrypted USB key, two copies. The
  repository's `.gitignore` already refuses `*.pem` and `war-room-update-key*`.
* Losing the key means no more updates for installed apps: they would have to be re-installed once with a new public key.
  A leaked key means anyone can ship code to every installed app: rotate by shipping an app with a new public key
  *signed by the old one* before revoking, so keep it offline and rarely used.

## 3. Release layout (one GitHub Release per version, tag `vX.Y.Z`, not a draft, not a pre-release)

Since the release after v0.1.0 there is **one** manifest for every platform:

| Asset | What |
|---|---|
| `warroom-windows-x64.exe` | The bare executable (not an installer). The updater copies it as is. |
| `warroom-macos-universal.dmg` | `War Room.app` and an `Applications` symlink. The updater mounts it read-only (`hdiutil attach`), copies the `.app` out and detaches it. |
| `warroom-linux-x64.AppImage` | `warroom` and `sounds/` in an AppImage. The updater stages the file as the executable. |
| `manifest.json` | `{"version":"X.Y.Z","platforms":{"<os>-<arch>":{"os":"…","arch":"…","asset":"<package>","url":"https://github.com/yalihart/war-room-desktop/releases/download/vX.Y.Z/<package>","size":<bytes>,"sha256":"<64 hex>"}, …}}` |
| `manifest.json.sig` | The ed25519 signature of the **exact bytes** of `manifest.json`: 64 raw bytes (or 128 hex characters). |

**Legacy (v0.1.0) layout.** v0.1.0 clients look only for `manifest-<os>-<arch>.json` and `manifest-<os>-<arch>.json.sig`, whose body is
`{"version","os","arch","url","size","sha256"}`, and they can install only the bare `.exe` (Windows), a `.zip` holding `War Room.app`
(macOS) or a `.tar.gz` holding `warroom` (Linux). Newer clients read `manifest.json` when the release has it and fall back to the
legacy manifest only when there is no `manifest.json` at all. The transition release publishes both (see section 4).

Sign (OpenSSL 3, raw/"pure" ed25519, no pre-hash):

```sh
openssl pkeyutl -sign -inkey war-room-update-key.pem -rawin -in manifest.json -out manifest.json.sig
```

`url` must be `https` and point at the package asset. `size` and `sha256` are of the package; they are inside the signed
manifest, so a swapped package is refused even if the release is edited. The tag must equal `version`. A version that is
not newer than the running one is ignored (no downgrades). The client verifies the signature **before** reading the
manifest and before any download; an unsigned or invalidly signed release is refused and never downloaded.

`tests/openssl.rs` runs this exact recipe against the client's verifier, so a change that breaks the documented signing
fails the build.

## 4. Releasing (GitHub Actions, `.github/workflows/release.yml`)

A push to `main` of this repository (including a merged pull request) publishes the next GitHub Release. The workflow does not
run on pull requests, forks, or tag pushes. A manual run is a dry run that never publishes. Steps:

1. Optionally add a `## [X.Y.Z]` section to `CHANGELOG.md`. Push or merge to `main`. Raising `version` under
   `[workspace.package]` in `Cargo.toml` above the latest release selects that version; otherwise the first release is the
   crate version (`v0.1.0`) and each later `main` push takes the next patch (`0.1.1`, `0.1.2`, …).
2. `preflight` runs `tool/release/test_next_version.py`, chooses the version with `tool/release/next_version.py`, and stamps
   that version into `Cargo.toml` and `Cargo.lock` in the working tree only (nothing is committed). The compiled
   `CARGO_PKG_VERSION`, the signed manifest `version`, and the tag `vX.Y.Z` are therefore the same. The client offers a
   release only when that version is strictly newer than the running app (`Version::is_newer_than`).
3. The workflow then: checks `ci-no-token.sh` and runs the tests of the crates that need no window; builds
   `cargo build --release -p warroom --bin warroom` on Windows (x86_64-pc-windows-msvc), macOS (aarch64 and x86_64 joined with `lipo`
   into one universal binary, because the client names every Mac `macos-universal`) and Ubuntu 22.04 (x86_64); optionally signs the OS
   binaries; packages them; computes size and sha256 **after** any OS signing; writes the three manifests; signs each manifest;
   verifies them with the client's own verifier (`examples/verify_release.rs`); and creates the Release `vX.Y.Z` on the commit
   that was built, with the built-in `GITHUB_TOKEN` (only the publish job has `contents: write`). It fails if that tag or
   Release already exists, or if the version is not strictly newer than every published release, and it never overwrites one.
   Runs are serialized (`cancel-in-progress: false`) so two pushes cannot take the same version and an older build cannot
   publish after a newer one. GitHub keeps at most one pending run, so a burst of pushes may skip an intermediate commit; the
   next publish still takes a new, higher version. Creating the tag with `GITHUB_TOKEN` does not start another workflow run,
   and the version stamp is not committed, so a release cannot loop.
4. To rehearse: Actions, "release", Run workflow (dry run on). It builds, signs and verifies, and keeps the assets as a run artifact.
   Publishing never happens from a manual run.

| Asset (steady state, 6) | What |
|---|---|
| `warroom-windows-x64.exe` | The Windows download and updater package: the bare executable. |
| `warroom-macos-universal.dmg` | The macOS download and updater package: `War Room.app`. |
| `warroom-linux-x64.AppImage` | The Linux download and updater package: `warroom` and `sounds/`. Needs FUSE 2 (`libfuse2`) to run, like any type 2 AppImage. |
| `manifest.json` | The signed merged manifest (section 3). |
| `manifest.json.sig` | 64 raw bytes. |
| `SHA256SUMS.txt` | For people. |

**Transition release (the first release after v0.1.0), 14 assets.** `WARROOM_LEGACY_TRANSITION: 'true'` in the workflow also publishes
the three legacy `manifest-<platform>.json` files and their `.sig`, plus `warroom-macos-universal.zip` and `warroom-linux-x64.tar.gz`,
which the legacy macOS and Linux manifests point at. The legacy Windows manifest points at `warroom-windows-x64.exe`, the same file as
before. Without these, v0.1.0 clients would find no manifest for their platform and never update. After the transition release is
published, set `WARROOM_LEGACY_TRANSITION` to `'false'` (steady state, 6 assets). TODO: remove the legacy paths after that.
`tool/release/check_assets.py` fails the run if the asset set is not exactly the expected one. Clients that update through the
transition release get the new updater, which reads `manifest.json`.

**Secrets** (repository settings, Actions): `WARROOM_UPDATE_SIGNING_KEY_PEM` is required: the PKCS#8 PEM of the update key, whose public
half must equal `UPDATE_PUBKEY`; the signing step refuses any other key and fails the run. Optional, each group skipped when absent:
Windows `WINDOWS_CERT_PFX_BASE64` + `WINDOWS_CERT_PASSWORD`; macOS `APPLE_DEVELOPER_ID_P12_BASE64` + `APPLE_P12_PASSWORD` +
`APPLE_TEAM_ID`, and for notarisation `APPLE_NOTARY_USER` + `APPLE_NOTARY_PASSWORD` (an app-specific password). Nothing else is needed:
publishing uses the built-in token.

**Without OS signing** (today) Windows SmartScreen and macOS Gatekeeper warn on first run; the update signature protects updates, not
the first download. Adding the optional secrets turns on Authenticode / Developer ID signing and notarisation before the hashes are
computed, with no workflow change. Note: after an in-app update the client re-signs a Mac bundle ad hoc (section 5), which replaces a
Developer ID signature on that machine.

Moving the key into CI means the key is as safe as the repository's Actions secrets: anyone who can push to main, or edit the workflow
on main, can sign a release. Pull requests and forks do not receive the key. Keep branch protection on, and keep an offline copy of the key (section 2).

## 5. Things the maintainer must decide or do

* The channel is this repository's Releases. There is deliberately no token path in the client.
* The first push to `main` after this workflow is on `main` publishes `v0.1.0`. Later pushes publish the next patch.
* `integrity.wr` is checked only when the package ships one: the SHA-256 of the whole binary (the same check the app makes at start).
* **Master-only "Publish update (fallback)" row** is not built: there is no master build and no
  `keyring` in the tree.
* **CI checks** (`ci-no-token.sh`): no `ghp_`, `github_pat_`, `UPDATE_TOKEN` or private release URL in client source; and no
  `update-mock` in a release build's feature set.
* The Windows build should be Authenticode-signed and the macOS app notarised if distributed beyond ad-hoc use; the
  updater keeps a macOS bundle whose signature verifies (`codesign --verify --deep --strict`) and ad-hoc signs
  (`codesign --force --deep -s -`) only a bundle that does not verify.

## 6. Test seam (never in a release)

`--features update-mock` (on `warroom-update`, passed through by `warroom`) adds exactly two things: a loopback `http://127.0.0.1`
base URL from `WARROOM_UPDATE_URL`, and a TEST public key derived from the seed in `tests/support/mod.rs`. A short
first-check delay can be set with `WARROOM_UPDATE_FIRST_CHECK_S`. A normal build has none of these; `config.rs` has a test
for that. `examples/mock_release.rs` serves a signed release for the end-to-end run.
