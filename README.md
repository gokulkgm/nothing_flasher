# Nothing Flasher

A native macOS utility for flashing modern Nothing OS fastboot firmware releases, initially optimized for the Nothing Phone (2) / `Pong`.

The app uses Rust and GPUI. Firmware catalog, download, extraction, verification, fastboot detection, and flash execution are isolated in `crates/core`; the native interface lives in `crates/app`.

## Safety model

- Supports modern `.tar.zst` fastboot releases from the Nothing Archive.
- Verifies every extracted `.img` against a freshly downloaded upstream SHA-256 manifest before enabling Flash; manifest entries must match the exact Pong image set with no duplicates or extras.
- Requires exactly one connected fastboot device and binds the flash to the validated device serial. Every non-discovery fastboot command (`getvar`, `reboot`, `erase`, `set_active`, `flash`, `wipe-super`) is scoped with `-s <serial>`, and `getvar` probes re-check the device list afterwards. `ANDROID_SERIAL`, `FASTBOOT_DEVICE`, and `POSIXLY_CORRECT` are scrubbed from the fastboot environment.
- Validates `product` and `unlocked` on every accepted device snapshot, rejects a replacement serial immediately, verifies `set_active a` took effect via `current-slot`, and revalidates device mode/serial/profile before `wipe-super`, logical, and chained-vbmeta writes.
- Uses strict mode only: checksum mismatch, missing or unexpected image, product/unlock/mode mismatch, failed `set_active`, `wipe-super` failure (no resize fallback), or any failed fastboot command aborts immediately.
- Serializes operations across processes with OS file locks (`flock` via `fs2`) in the app data directory:
  - An exclusive `.flash.lock` is held by the flash process itself for the entire flash, so a second app instance cannot flash concurrently or overwrite firmware being flashed — even if the UI crashed or was quit.
  - Preparation takes a shared `.flash.lock` and an exclusive `.prepare.lock`, so preparation never runs during an active flash and two preparations never race. The flash worker also holds `.prepare.lock` exclusively from staging (rehash and copy) until the helper has finished, closing the hand-off window before the helper acquires `.flash.lock` so stale-workdir cleanup can never delete live staging directories.
- Runs partition writes in an isolated helper process (separate process group). The helper holds `caffeinate -dimsu` on macOS so the machine cannot idle-sleep mid-flash and ignores `SIGINT`, `SIGTERM`, `SIGHUP`, and `SIGQUIT` while flashing. Window close is blocked during flashing; quitting or killing the UI does **not** interrupt the helper — it continues to completion under the lock.
- Isolates flash inputs in independent file copies (not hard links) inside a private `0700` staging directory. Rehashes and size-checks all images and verifies `super_empty_pong.img` SHA-256 twice: in the worker before copying, and in the helper on the staged bytes before any fastboot write.
- Binds confirmation to an explicit plan fingerprint (build, profile, options, and verified hashes/sizes). The core worker and helper both verify the confirmed plan and options; a plan is single-use. After completion, abort, failure, or any option change, the UI requires generating and re-acknowledging a fresh plan before `CONFIRM FLASH` becomes available again.
- Helper exits non-zero on failure and must emit an explicit `Finished` message for the parent to report success.
- Writes `flash-checkpoint.json` atomically beside the extracted firmware on every step (status, step counts, last completed step, serial, build, options, error, timestamp). Checkpoint writes are best-effort: once flashing starts a checkpoint I/O failure never aborts the plan, masks the original fastboot error, or turns a successful flash into a reported failure.
- Cache hygiene: `super_empty_pong.img` is reused only if its SHA-256 matches; the small hash manifest is re-downloaded on every preparation; cached archives are deleted if extraction or checksum verification fails; HTTP resumes validate `Content-Range` and restart on mismatch or HTTP 416.
- Platform-tools is taken from `PATH` only if it runs and reports version >= 29.0.0; otherwise official Google platform-tools is downloaded from Google's repository XML with size and SHA-1 verification, and cached with a SHA-256 sidecar check.
- Disables cancellation once writing starts because stopping midway can leave the phone partially written.

## Flash behavior

The generated plan follows the upstream Pong script structure:

1. Select slot A (verified with `getvar current-slot`).
2. Optionally erase `userdata` and `metadata`.
3. Flash boot images (`boot`, `vendor_boot`, `dtbo`, `recovery`).
4. Flash `vbmeta`, optionally with `--disable-verity` and `--disable-verification` (placed as global fastboot options before `flash`).
5. Reboot to userspace fastbootd and wait for the same validated serial with `is-userspace: yes`.
6. Flash firmware images.
7. Rebuild the `super` partition using `wipe-super` with the pinned, hash-verified `super_empty_pong.img` template (strict abort on failure).
8. Flash logical images.
9. Flash `vbmeta_system` and `vbmeta_vendor`.

When **both slots** is selected, the plan writes complete per-slot chains rather than interleaving slots per partition: all boot images for slot A, all boot images for slot B, `vbmeta_a` then `vbmeta_b`, then all firmware images for slot A followed by all firmware images for slot B. Logical images are still flashed only to slot A, matching upstream behavior; the UI states this explicitly. Note that fastboot rewrites AVB flags only into primary `vbmeta*` images, so `--disable-verity`/`--disable-verification` on `vbmeta_system_a`/`vbmeta_vendor_a` are harmless no-ops (matching upstream script behavior).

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

Firmware downloads, extracted images, the release-catalog cache, downloaded platform-tools, flash locks, temporary flash staging directories (`flash-work/`), and `flash-checkpoint.json` are stored under the platform application data directory. On macOS this is normally:

```text
~/Library/Application Support/nothing-flasher/
```

## Data warning

`Wipe userdata and metadata` is enabled by default because that is the upstream fastboot-image flow. Disable it only if you understand the compatibility risk. Always back up the phone before flashing. Interrupting flashing (USB disconnect, power loss) during bootloader writes can permanently brick the device; no software safeguard eliminates physical-layer risk.

## Hardware validation status

Automated tests cover command planning, plan fingerprint binding, extraction, multipart concatenation, SHA-256 manifest/report verification, download resume and cache invalidation against a local HTTP server, exclusive lock behavior, checkpoint-failure resilience, device mode/product/unlock checks, and the real flash-helper binary executed as a subprocess against fake fastboot.

Real fastboot transitions and actual partition writes on Nothing Phone (2) hardware still require validation on macOS (including bootloader and fastbootd `getvar` reporting, `wipe-super` behavior, both-slots fallback behavior, and AVB behavior). Do not treat passing software tests as a substitute for hardware validation.
