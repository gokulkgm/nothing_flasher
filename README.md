# Nothing Flasher

A native macOS utility for flashing modern Nothing OS fastboot firmware releases, initially optimized for the Nothing Phone (2) / `Pong`.

The app uses Rust and GPUI. Firmware catalog, download, extraction, verification, fastboot detection, and flash execution are isolated in `crates/core`; the native interface lives in `crates/app`.

## Safety model

- Supports modern `.tar.zst` fastboot releases from the Nothing Archive.
- Verifies every extracted `.img` against the upstream SHA-256 manifest before enabling Flash.
- Requires exactly one connected fastboot device.
- Validates the connected device product against the selected device profile.
- Binds the confirmed flash operation to the validated device serial and refuses a replacement device before any write.
- Revalidates the device after rebooting from bootloader fastboot into userspace fastbootd.
- Uses strict mode only: any checksum mismatch, missing image, product mismatch, unexpected device state, timeout, or failed fastboot command aborts immediately.
- Runs partition writes in an isolated helper process so quitting the UI does not terminate an active flash midway.
- Disables cancellation once writing starts because stopping midway can leave the phone partially written.
- Writes a persistent `flash-checkpoint.json` beside the extracted firmware for recovery diagnostics.
- Rehashes all images immediately before writing, so the Flash action is tied to the bytes present on disk.

## Flash behavior

The generated plan mirrors the upstream Pong script:

1. Select slot A.
2. Optionally erase `userdata` and `metadata`.
3. Flash boot images.
4. Flash `vbmeta`, optionally with verification disabled.
5. Reboot to userspace fastbootd.
6. Flash firmware images.
7. Rebuild the `super` partition using the pinned `super_empty_pong.img` template.
8. Flash logical images.
9. Flash `vbmeta_system` and `vbmeta_vendor`.

When **both slots** is selected, boot, firmware, and primary vbmeta images are flashed to A and B. Logical images are still flashed only to slot A, matching upstream behavior; the UI states this explicitly.

## Building on macOS

Install Rust with rustup, then:

```sh
cargo build --release
./scripts/build-macos-app.sh
```

This creates `target/release/Nothing Flasher.app`. For a universal Intel/Apple Silicon bundle:

```sh
./scripts/build-macos-app.sh --universal
```

The bundle is unsigned and unnotarized. Sign and notarize it before public distribution.

## Runtime layout

Firmware downloads, extracted images, the release-catalog cache, downloaded platform-tools, and verification reports are stored under the platform application data directory. On macOS this is normally:

```text
~/Library/Application Support/nothing-flasher/
```

## Data warning

`Wipe userdata and metadata` is enabled by default because that is the upstream fastboot-image flow. Disable it only if you understand the compatibility risk. Always back up the phone before flashing.

## Hardware validation status

The command planner, extraction, multipart concatenation, and checksum-verification logic have automated tests. Real fastboot transitions and actual partition writes still require validation on a Nothing Phone (2) connected to macOS.
