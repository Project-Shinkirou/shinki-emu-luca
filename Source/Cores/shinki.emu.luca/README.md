# shinki.emu.luca

Dynamic core package for the LUCA System engine family. This crate compiles
to the library `shinki_emu_core_luca` and re-exports
`shinki_emu_luca::shinki_emu_query` as its Core ABI v4 entry point. The plugin
identifier is `shinki.emu.luca` and the engine family is `luca-system`. CoreKit v4
hosts load it through the v4 layout, standard extension tables and host
directory service.

See the repository [README](../../../README.md) for the workspace layout and
[../../Families/shinki-emu-luca/README.md](../../Families/shinki-emu-luca/README.md)
for library-level build and test details.

## Building

```sh
cargo build --locked -p shinki-emu-core-shinki-emu-luca
```

The output is `shinki_emu_core_luca.dll` on Windows, `libshinki_emu_core_luca.so`
on Linux and Android, or `libshinki_emu_core_luca.dylib` on macOS. Release
packages are assembled by the repository CI workflow using the CoreKit
closure and staging tools. The v2 package manifest `core.json` declares the
Core ABI v4 fingerprint `shinki.emu.native.c.v4`, the runtime descriptor from
`.shinki/runtime.json` with the build target triple, the core library, the
declared license evidence and `source-commit.txt` binding the producer commit.
The metadata in `.shinki/core.toml` supplies the plugin id and OpenHarmony
producer/library names; `install-receipt.json` records the package slot and
binds `core.json` through its manifest SHA-256.

The iOS framework install name is
`@rpath/shinki.emu.luca.framework/shinki.emu.luca`. The wrapper supplies
this argument only when linking its iOS cdylib. For a checkout of the
0.1.1 tag, set the equivalent target-specific flag before running the
CoreKit signed-input build on a Mac with the iOS SDK.

```sh
export IPHONEOS_DEPLOYMENT_TARGET=16.0
export CARGO_TARGET_AARCH64_APPLE_IOS_RUSTFLAGS="-Clink-arg=-Wl,-install_name,@rpath/shinki.emu.luca.framework/shinki.emu.luca"
```

## Installing

Manager installs the packaged core ZIP from the core catalog, or through
**Install from file** for a locally built ZIP. Manager validates the manifest
schema, ABI fingerprint, runtime descriptor, exact file digests, library
binary header and receipt digest before loading the library; desktop builds
stage installed cores and Android requires a Manager restart after installing,
updating or removing a core. The OpenHarmony library is bundled inside the
Manager HAP.

For local builds, `.shinki/install-local.py [--package <dir>]` mirrors those
checks, replaces only the installed core library, updates the library digest
and receipt `manifest_sha256`, upgrades a legacy ABI fingerprint in `core.json`
to `shinki.emu.native.c.v4`, and re-verifies the package. Run
`.shinki/install-local.py --self-test` for offline manifest, ABI and digest
checks.

Detection matches a game directory that contains a structurally valid `.pak`
package, either directly or below `files/`. Recognition does not guarantee
that a package's scripts or resources are fully supported.

## Configuration

The core descriptor exposes these startup fields to the Manager:

| Field | Type | Default | Behavior |
| --- | --- | --- | --- |
| `script_root` | string, directory path | empty | Resource root. An absolute path is used as-is; a relative path resolves below the game root. Empty selects `<game>/files` when present, otherwise the game root. |
| `save_root` | string, directory path | empty | Explicit save directory, also readable as the global configuration `save_root` key. An absolute path is used as-is; a relative path must stay inside the game root; invalid configured values are counted. Empty selects the host data directory namespaced by `luca/<game_id>`, then `<game>/savedata`. `SHINKI_LUCA_NATIVE_SAVEDATA` has higher discovery priority and stays read-only unless configured as the writable root; without it, a bounded content scan of the per-user application data base accepts redirected save directories whose slots pass the original metadata/container validation and carry the runtime title (read-only, `appdata_scan` source). |
| `font_fallback` | bool | `true` | Allow compatible font families from the game packages to fill missing glyphs. The selected family still has priority. |
| `skip_movie` | bool | `false` | Skip script movie playback and the title attract movie. Layer animations remain enabled. |
| `headless_audio_device` | enum `native` or `nullaudiodevice` | `native` | Audio endpoint. `nullaudiodevice` uses the paced null output for headless runs; `native` opens the system default output lazily on the first playback command. |

Both directory fields are marked as directory paths relative to the game
root. Invalid values, unknown field ids and type mismatches cause `open` to
fail with an invalid-argument status; a failed open does not leave a session
handle behind.

## ABI lifecycle

The exported table implements `describe`, `open`, `input`, `state`, `cancel`,
`close` and `extension` for Core ABI v4, with the v4 header and layout. The
standard extension tables expose diagnostics, probe, session control and CPU
frame operations, and host directories are negotiated through the
`shinki.emu.directories` service. `describe` reports the
`luca-system`/`shinki.emu.luca` identity, the `luca-system.pak` format, CPU frame and PCM
audio capabilities, and the configuration fields above. Queries for other ABI
versions are rejected without initialising a session. Session frames are RGBA8
top-down CPU surfaces at the configured base resolution (detected from the
game's resources, falling back to 1920×1080) scaled to the host frame and
published at 60 Hz from the host clock. Input events are copied into an ordered
session queue, and CPU leases stay readable and releasable after release or
close.

The session runs the executable-profile-driven boot logos, title screen,
scenario VM, message/choice/backlog presentation, HUD and reading modes,
options, save/load, gallery, voice/music lists, system menus and host-task
dispatch. Native save/config shapes are read and written with unknown fields
preserved and writes bounded to declared directories. See
[docs/en/cores/shinki-emu-luca.md](../../../docs/en/cores/shinki-emu-luca.md)
for the implemented engine behavior and known limitations.
