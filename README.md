# Task Manager

A Windows-style Task Manager for macOS, written in Rust with [egui](https://github.com/emilk/egui)/eframe. It shows what is running on your Mac, lets you end misbehaving processes, and graphs system resource usage live.

## Features

**Processes tab**
- Lists running processes with their CPU, memory and other resource usage
- Sort by any column
- Search/filter by name
- End Task (graceful quit) or Force Quit a selected process

**Performance tab**
- Live graphs for CPU, memory, disk and network activity

## Install

1. Download `TaskManager-v<version>-macos-universal.zip` from the [Releases](https://github.com/JosiahHands/taskManager/releases) page.
2. Unzip it and move `TaskManager.app` to `/Applications`.
3. Open it. The app runs natively on both Apple Silicon and Intel Macs (macOS 11 or later).

**Gatekeeper note:** the app is ad-hoc signed, not signed with an Apple Developer ID or notarized, so macOS blocks a plain double-click the first time. Right-click the app, choose **Open**, then confirm. On macOS 15 and later, if no Open button appears, go to **System Settings → Privacy & Security** and click **Open Anyway**. Alternatively, remove the quarantine flag from a terminal:

```sh
xattr -dr com.apple.quarantine /Applications/TaskManager.app
```

Each release also includes a raw universal binary (`task-manager-v<version>-macos-universal.tar.gz`) and `SHA256SUMS.txt` for verifying downloads:

```sh
shasum -a 256 -c SHA256SUMS.txt
```

## Build from source

Requires a [Rust toolchain](https://rustup.rs) (stable).

```sh
git clone https://github.com/JosiahHands/taskManager.git
cd taskManager/app
cargo run --release -p frontend
```

To build the universal `.app` bundle and release archives locally (both `aarch64-apple-darwin` and `x86_64-apple-darwin` targets required):

```sh
rustup target add aarch64-apple-darwin x86_64-apple-darwin
app/scripts/bundle-macos.sh        # output in app/dist/
```

Pass `--skip-build` to bundle binaries you have already built, or set `VERSION=x.y.z` to override the version.

## Project layout

```
.github/workflows/   CI (fmt, clippy, tests) and release builds
app/
  Cargo.toml         Cargo workspace
  frontEnd/          GUI crate (package `frontend`, binary `task-manager`): egui windows, tabs, tables and graphs
  backEnd/           System data crate (package `backend`): collects process and resource stats and performs end task / force quit
  shared/            Types shared by the frontend and backend (process info, resource samples, etc.)
  scripts/           bundle-macos.sh (builds the .app and archives) and make-icon.swift (draws the app icon at build time)
  LICENSE
```

## Releases

Releases are built by GitHub Actions. To cut one:

1. Bump `version` under `[workspace.package]` in `app/Cargo.toml`.
2. Commit, then tag and push:

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

The release workflow checks that the tag matches the Cargo version, builds both architectures, combines them into a universal binary, bundles and ad-hoc signs `TaskManager.app`, and publishes a GitHub Release with the zip, the tarball and checksums.

## License

MIT. See [app/LICENSE](app/LICENSE).
