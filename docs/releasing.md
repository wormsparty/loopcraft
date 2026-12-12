# Releasing LoopCraft

Every push to the `release` branch runs [`.github/workflows/release.yml`](../.github/workflows/release.yml).
It builds installers for macOS, Windows, Linux, FreeBSD and the web, signs the macOS and Windows
ones, then creates or updates a **draft** GitHub Release named `LoopCraft v<version>`. Nobody sees
a draft until a maintainer publishes it.

User-facing names say **LoopCraft**. Files, binaries and ids stay lowercase
(`loopcraft-<version>-<platform>-<arch>.<ext>`, `ai.storyteller.loopcraft`).

The recipe is the Crafting Apps' shared one: craftrules
[`release/playbook.md`](https://github.com/storytold/craftrules/blob/main/release/playbook.md)
(why), [`release/cut-a-release.md`](https://github.com/storytold/craftrules/blob/main/release/cut-a-release.md)
(the runbook) and [`release/signing-setup.md`](https://github.com/storytold/craftrules/blob/main/release/signing-setup.md)
(secrets). This file covers what is specific to LoopCraft.

## Before the first release (once, by an org admin)

Nothing below exists until someone with admin rights on `storytold/loopcraft` creates it.
`signing-setup.md` has the commands. Do them in this order: creating the `release` branch is a
push, so it starts a build straight away, and that build is unsigned if the secrets aren't there yet.

1. **The `release` environment**, with deployment branches limited to exactly `release`.
2. **The signing secrets, as secrets of that environment** (never repo or org secrets, which any
   branch could read). The names are the same in every Crafting App:

   | Platform | Secrets |
   |---|---|
   | macOS (Developer ID signing and notarization) | `APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `KEYCHAIN_PASSWORD`, `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` |
   | Windows (Azure Trusted Signing; all six or none) | `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`, `AZURE_SIGNING_ENDPOINT`, `AZURE_SIGNING_ACCOUNT`, `AZURE_CERT_PROFILE` |
   | Windows (a certificate file instead; unused today) | `WINDOWS_CERTIFICATE`, `WINDOWS_CERTIFICATE_PASSWORD` |

3. **A ruleset on `refs/heads/release`**: restrict creations, updates and deletions, block force
   pushes; bypass for organization admins and the `release-managers` team.
4. **The repo in the org's `Default` runner group** (Settings › Actions › Runner groups). The
   macOS job runs on `macos-15-xlarge`; outside that group it waits for a runner forever, with no
   error.
5. **The `release` branch itself**, created from `main`.
6. A test build: `gh workflow run release.yml --ref release -f version=0.1.0-rc.1`, then check the
   macOS log for `status: Accepted` and the Windows logs for `Successfully signed`.

Every secret is optional in the workflow: a missing one produces an unsigned artifact and a
`::warning::`, never a failed build. Don't publish a release whose run shows that warning.

## Cutting a release

1. **Bump the version** on `main`. It lives in one place, `[workspace.package] version` in the
   root `Cargo.toml`; the release name, the file names and the version the apps report all follow it:

   ```sh
   cargo xtask version            # prints the current version, e.g. 0.1.0
   cargo xtask version 0.2.0      # or 0.2.0-rc.1; updates Cargo.toml and Cargo.lock
   ```

   Commit that change (`Cargo.toml` and our crates in `Cargo.lock` only).
2. **Check the gate.** Run `cargo xtask ci` on `main`.
3. **Push `main` to `release`** (a fast-forward): `git push origin origin/main:refs/heads/release`.
   Only admins and release managers can. The workflow starts by itself.
4. **Wait for the draft.** When every job is green (macOS notarization and the FreeBSD VM are the
   slow parts), the Releases page has a draft `LoopCraft v0.2.0`, tagged `v0.2.0` on the pushed
   commit, with every artifact and `SHA256SUMS.txt`. Its notes are generated from the merged PRs.
5. **Check it.** Download an installer or two, check them against `SHA256SUMS.txt`, and run
   `loopcraft --version` / `loopcraft-cli --version`. Read the job summaries for `::warning::`.
6. **Publish** the draft in the GitHub UI (or `gh release edit v0.2.0 --draft=false --latest`).
   Versions with a pre-release suffix (`-rc.1`) are marked as pre-releases.
7. Update the `## Downloads` section of the README once the first release is public.

Pushing to `release` again before you publish rebuilds the same draft and replaces its assets.
Once the draft is published, the workflow refuses to touch that version again, so bump it first.

## Test runs and dry runs

*Actions › Release › Run workflow* (or `gh workflow run release.yml`) runs the pipeline by hand.
The optional `version` input (such as `0.2.0-rc.1`) overrides `Cargo.toml` for that run only: the
jobs apply it with `cargo xtask version <version>` before building, so the binaries report it too.

- **From `release`:** the full pipeline, signed, ending in a draft pre-release. Use an `-rc.N`
  version so it can't collide with a real one.
- **From any other branch** (`gh workflow run release.yml --ref my-branch`): a dry run. Only the
  jobs that read secrets (macOS, Windows, the draft release) are in the `release` environment, so
  the environment refuses those and everything else (Linux, Flatpak, FreeBSD, web) builds
  unsigned; download the results from the run's artifacts. A branch can never create a release.

Locally, each script runs on its own platform without secrets:

```sh
packaging/macos/package.sh --arch universal     # ad-hoc signed, not notarized
pwsh packaging/windows/package.ps1 -Arch x64    # unsigned; needs WiX 5 and its UI and Util extensions (see the script)
packaging/linux/package.sh                      # needs nfpm; appimagetool is downloaded
packaging/linux/flatpak-bundle.sh               # needs flatpak, flatpak-builder
packaging/freebsd/package.sh --dry-run          # tree layout only, on any OS
packaging/web/package.sh                        # needs trunk
```

Output goes to `dist/release/` (override with `DIST`). [`packaging-lint.yml`](../.github/workflows/packaging-lint.yml)
lints the workflows, scripts and Linux metadata on every change to them.

## What gets built

| Platform | Artifacts | Built on |
|---|---|---|
| macOS 11+ (universal: Apple silicon and Intel) | `loopcraft-<v>-macos-universal.dmg`, `loopcraft-cli-<v>-macos-universal.zip` | `macos-15-xlarge` |
| Windows 10+ x64 | `loopcraft-<v>-windows-x64.msi`, `loopcraft-<v>-windows-x64-portable.zip` | `windows-latest` |
| Windows 10+ x86 (32-bit) | `loopcraft-<v>-windows-x86.msi`, `loopcraft-<v>-windows-x86-portable.zip` | `windows-latest` |
| Windows 11 ARM64 | `loopcraft-<v>-windows-arm64.msi`, `loopcraft-<v>-windows-arm64-portable.zip` | cross-compiled on `windows-latest` |
| Linux x86_64 | `loopcraft-<v>-linux-x86_64.{AppImage,AppImage.zsync,deb,rpm,tar.gz,flatpak}` | `ubuntu-22.04` (Flatpak: `ubuntu-24.04`) |
| Linux aarch64 | `loopcraft-<v>-linux-aarch64.{AppImage,AppImage.zsync,deb,rpm,tar.gz,flatpak}` | `ubuntu-22.04-arm` (Flatpak: `ubuntu-24.04-arm`) |
| FreeBSD 14 x86_64 | `loopcraft-<v>-freebsd-x86_64.tar.gz` | a FreeBSD 14.3 VM on `ubuntu-latest` |
| Web | `loopcraft-web-<v>.zip` (a static site; see [web.md](web.md)) | `ubuntu-latest` |

Plus `SHA256SUMS.txt`. The installers contain both `loopcraft` and `loopcraft-cli`, and make
LoopCraft the app for `.loopproj` projects. The ARM64 MSI is also installed and run on ARM64
hardware by [`windows-arm64.yml`](../.github/workflows/windows-arm64.yml), and
[`freebsd.yml`](../.github/workflows/freebsd.yml) builds and tests on FreeBSD on every push to `main`.

Linux binaries need the glibc of the machine that built them or newer, so the release builds on
the oldest GitHub-hosted image, **Ubuntu 22.04 (glibc 2.35)**. They link ALSA (`libasound2`) for
sound; the packages depend on it.

## Where things are

| | |
|---|---|
| Names, ids, file association | `packaging/linux/ai.storyteller.loopcraft.*`, `packaging/macos/Info.plist.in`, `packaging/windows/loopcraft.wxs` |
| Windows upgrade code | `UpgradeCode` in `loopcraft.wxs`. Never change it: Windows uses it to upgrade an installed LoopCraft |
| Signing | `packaging/macos/import-cert.sh`, `packaging/macos/package.sh`, `packaging/windows/sign.ps1` |
| App icon | `assets/app-icon/` (regenerate with `packaging/icons.sh`); embedded in `loopcraft.exe` by `apps/loopcraft/build.rs` |
| Installer look | Windows: the setup wizard in `loopcraft.wxs` and `loopcraft.en-us.wxl`, its banner and backdrop drawn from the app icon by `package.ps1`, icon ids checked by `check-icons.ps1`. macOS: the DMG window in `packaging/macos/dmg/` (see its README) |
| Version | `cargo xtask version` (`xtask/src/main.rs`); `packaging/env.sh` reads the same line |

## Flatpak OCI images

The release run builds and signs the Flatpak OCI images but pushes no registry tag
(`stage-flatpak-oci: true`, storytold/craft-common-actions#536). Publishing the draft starts the
Release workflow's `flatpak-oci` job, which pushes the staged images to
`ghcr.io/storytold/loopcraft` (`<version>-<arch>` and, for a stable version, `stable-<arch>`), so
nothing reaches Flatpak users while the release is a draft. Publish in the GitHub UI or with `gh`
as yourself: a release published with the workflow's `GITHUB_TOKEN` fires no `release` event. If
the job fails, rerun it, or run the Release workflow by hand on `release` with `flatpak-oci-tag`
set to the tag (`v1.2.3`). The staged images expire with the run's artifacts (90 days by default),
so publish before then, or push to `release` again to rebuild the draft.
