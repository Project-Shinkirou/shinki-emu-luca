# shinki-emu-luca

First-party LUCA System engine family for ShinkiEMU. The crate implements the
Core ABI v4 plugin `shinki.emu.luca` (family `luca`, format `luca.pak`) and the
`Source/Cores/shinki.emu.luca` package exports its `shinki_emu_query` entry
point as a dynamic library compatible with CoreKit v4 hosts.

See the repository [README](../../../README.md) for targets and licensing,
[Source/Cores/shinki.emu.luca/README.md](../../Cores/shinki.emu.luca/README.md)
for packaging, installation and configuration, and
[docs/en/cores/shinki-emu-luca.md](../../../docs/en/cores/shinki-emu-luca.md)
for format and behavior notes.

## Layout

- `Cargo.toml` — workspace root with the family crate and the dynamic core
  wrapper crate.
- `Source/Families/shinki-emu-luca` — descriptor, probing, PE/profile,
  PAK/CZ/font/script parsing, VM, TASK dispatch, scene, text, audio, native
  save/config compatibility, UI modules, ABI session code, plus the
  `luca_probe` observation tool.
- `Source/Cores/shinki.emu.luca` — `cdylib` package that re-exports
  `shinki_emu_query`.
- `.shinki/core.toml` and `.shinki/runtime.json` — plugin metadata consumed by
  packaging and the Manager.

## Behavior and limits

Presentation assets and behavior are derived from the running executable's
profile, its resource packages and the global configuration: boot logos,
title screen, message window, HUD/reading modes, choice menus, backlog,
options, save/load, gallery, voice/music lists and system menus do not embed
per-work names, paths, geometry, colours or durations. Missing resources keep
a deterministic, diagnosed fallback. The session runs boot/title/scenario UI
on the host clock at the configured base resolution and scales frames to the
host surface.

Message windows prefer the configured-resolution frame pair shipped by the
running engine over legacy variant masks, place text, speaker and advance
markers relative to the window's visible alpha band, and expose the recorded
per-element fade state/alpha curve for the window's layered elements. Reading-mode control strips
and animated indicator sheets are drawn as display-only surfaces without
inventing clickable buttons; the system menu's icon grid uses relative cell
margins and centered shorter rows, while legacy grid-free menu sheets keep
their own layout.

Native save root discovery follows the original generic local roots and the
explicit `SHINKI_LUCA_NATIVE_SAVEDATA`/`save_root` overrides: the declared
root stays writable while original local roots and explicit external roots are
read-only sources merged into the save/load list. Without an explicit
environment override, a bounded name-agnostic content scan of the per-user
application data base also accepts redirected save directories whose slots
pass the original metadata/container validation and carry the runtime title;
every scanned root stays read-only. See
[docs/en/cores/shinki-emu-luca.md](../../../docs/en/cores/shinki-emu-luca.md)
for the detailed root priority, scan bounds, read-only rules and diagnostics.

Native save/config containers are read and written without guessing
unestablished field semantics: unknown payloads, blocks and trailing bytes are
preserved verbatim, damaged inputs are rejected and counted, and writes stay
inside declared directories. Save/load UI, quick save and autosave write the
original native slot triple by default; the runtime executable profile selects
the native container generation and matching metadata/thumbnail shape, while
legal original slots keep their bytes on overwrite, and version-1 core bodies
follow the original count/string/script/scene record prefix order (older
version-1 core layouts are upgraded on confirmed overwrite). The core
`LUCASV01` container remains an explicit legacy/internal/test fallback.
Structured
extended bodies restore verified scene layers and string variables on load
(image composition still follows resource metadata); payload fields whose
semantics remain unresolved stay opaque, automatic/quick slot numbering and
some system-data semantics are provisional, and the original executable
round-trip checks are recorded separately during acceptance. GPU compositing
is not used and the bundled CJK fallback font is not applied yet. See
[docs/en/cores/shinki-emu-luca.md](../../../docs/en/cores/shinki-emu-luca.md)
for the detailed format, behavior and unsupported-item list.

## Build

The `rust-toolchain.toml` pins the compiler. CoreKit crates are fetched from
the git revision declared in the workspace manifest, so no sibling checkout is
required.

```sh
cargo check --locked --workspace
cargo build --locked -p shinki-emu-core-shinki-emu-luca
```

The last command writes the dynamic library under `target/debug/` (`.dll`,
`.so` or `.dylib` depending on the host). Build with `--release` for a release
package.

## Tests

```sh
cargo test --locked -p shinki-emu-luca --lib
cargo test --locked -p shinki-emu-luca --tests
cargo test --locked -p shinki-emu-luca --features fixtures --test script_exec
cargo test --locked -p shinki-emu-luca --features fixtures --test fixture_matrix
cargo clippy --locked --workspace --all-targets --features shinki-emu-luca/fixtures -- -D warnings
```

Tests that need a real game directory are kept in
`tests/luca_asset_gated.rs` and are ignored by default. Point
`SHINKI_LUCA_GAME` at the game root and run them explicitly:

```sh
cargo test --locked -p shinki-emu-luca --test luca_asset_gated -- --ignored
```

Without that environment variable the ignored tests remain skipped.

## Probe tool

```sh
cargo run --locked -p shinki-emu-luca --bin luca_probe -- --version
```

`luca_probe` provides read-only inspection and capture subcommands used during
development; run it with `--help` for the list. `luca_probe parity` runs strict
resource parity flows and `luca_probe parity-diff` compares an external
read-only startup log with the strict trace; `.shinki/regression.py` gates
both against the matched baseline with `--self-test` covering the gate schema,
required flow coverage, residual-category rationales and the headless report
gate.

The headless step requires Core ABI `shinki.emu.native.c.v4`,
`presented_samples == 60`, a bounded `acquired_frames` count, zero consumed
input messages and exit code 0. Baselines with a fixed `headless_pixel_hash`
also require the final pixel hash to match; a baseline marked with
`headless_pixel_policy: "observed"` prints the measured `final_pixel_hash` as
an observation only because real host-clock animation landing can drift on
slow headless runs. See the repository README for the full baseline policy.
