# shinki.emu.luca

Dynamic core package for the LUCA System engine family. This crate compiles
to the library `shinki_emu_core_luca` and re-exports
`shinki_emu_luca::shinki_emu_query` as its Core ABI v3 entry point. The plugin
identifier is `shinki.emu.luca` and the engine family is `luca`.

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
closure and staging tools; a package contains `core.json`, the core library
and the declared license files. The metadata in `.shinki/core.toml` and
`.shinki/runtime.json` supplies the plugin id, OpenHarmony producer/library
name, display name and implementation mapping used by the Manager.

## Installing

Manager installs the packaged core ZIP from the core catalog, or through
**Install from file** for a locally built ZIP. Manager validates the package
manifest and file hashes before loading the library; desktop builds stage
installed cores and Android requires a Manager restart after installing,
updating or removing a core. The OpenHarmony library is bundled inside the
Manager HAP.

Detection matches a game directory that contains a structurally valid `.pak`
package, either directly or below `files/`. Recognition does not guarantee
that a package's scripts or resources are fully supported.

## Configuration

The core descriptor exposes these startup fields to the Manager:

| Field | Type | Default | Behavior |
| --- | --- | --- | --- |
| `script_root` | string, directory path | empty | Accepted and validated; an empty value selects automatic package discovery. No manual override is applied yet. |
| `save_root` | string, directory path | empty | Explicit save directory. An absolute path is used as-is; a relative path must stay inside the game root. Empty selects the host data directory namespaced by `luca/<game_id>`, then `<game>/savedata`. |
| `font_fallback` | bool | `true` | Reserved for bundled CJK fallback selection; accepted but not applied by the current text pipeline. |
| `skip_movie` | bool | `false` | Reserved for replacing movie playback with a placeholder; accepted but not applied by the current movie path. |
| `headless_audio_device` | enum `native` or `nullaudiodevice` | `native` | Audio endpoint. `nullaudiodevice` uses the paced null output for headless runs; `native` opens the system default output lazily on the first playback command. |

Both directory fields are marked as directory paths relative to the game
root. Invalid values, unknown field ids and type mismatches cause `open` to
fail with an invalid-argument status; a failed open does not leave a session
handle behind.

## ABI lifecycle

The exported table implements `initialize`, `describe`, `probe`, `open`,
`cancel`, `close`, `input`, `control`, `state`, `frame`, `release_frame` and
`release` for Core ABI v3. `describe` reports the `luca`/`shinki.emu.luca`
identity, the `luca.pak` format, CPU frame and PCM audio capabilities, and the
configuration fields above. Session frames are 1920×1080 RGBA8 top-down CPU
surfaces published at 60 Hz from the host clock; input events are copied into
an ordered session queue, and CPU leases stay readable and releasable after
release or close.

The current session renders the scene and tween timeline with unresolved
image layers left transparent; entry-script execution, image-word-to-texture
resolution and text/select presentation are not yet connected to the ABI
session. See
[docs/en/cores/shinki-emu-luca.md](../../../docs/en/cores/shinki-emu-luca.md)
for the implemented engine behavior and known limitations.
