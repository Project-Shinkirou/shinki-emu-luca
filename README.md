# shinki-emu-luca

First-party ShinkiEMU core for the LUCA System engine family. The plugin
identifier is `shinki.emu.luca`, the family identifier is `luca`, and the core
implements Core ABI v4 with CPU frame and 48 kHz stereo PCM capabilities. It
is loaded by CoreKit v4 hosts (Manager and the headless runner) through the v4
`CoreApi` layout, standard extension tables and host directory service. It
recognises structurally valid `.pak` packages as `luca.pak`.

The implementation is split between the engine crate
`Source/Families/shinki-emu-luca` and the dynamic library wrapper
`Source/Cores/shinki.emu.luca`. See
[Source/Families/shinki-emu-luca/README.md](Source/Families/shinki-emu-luca/README.md)
for crate-level build and test notes and
[docs/en/cores/shinki-emu-luca.md](docs/en/cores/shinki-emu-luca.md) for
format, behavior and limitation details.

## Layout

- `Cargo.toml` — workspace root with the family crate and the dynamic core
  wrapper crate.
- `Source/Families/shinki-emu-luca` — read-only executable/profile and
  package/image/font/script parsing, the script VM and TASK dispatcher,
  scene, text layout, audio mixing, native/core save and configuration
  compatibility, resource- and data-driven UI modules, ABI session code, and
  the read-only `luca_probe` tool.
- `Source/Cores/shinki.emu.luca` — `cdylib` package that re-exports
  `shinki_emu_query`; see
  [Source/Cores/shinki.emu.luca/README.md](Source/Cores/shinki.emu.luca/README.md)
  for installation and configuration.
- `.shinki/core.toml` and `.shinki/runtime.json` — plugin metadata consumed by
  packaging and the Manager.
- `.shinki/install-local.py` — local install helper that replaces the library
  in an installed v4 core package, updates the manifest and receipt digests
  and re-verifies the package (`--self-test` runs offline checks).
- `docs/en/cores/shinki-emu-luca.md` — engine format, behavior and limitation
  notes.

## Build

`rust-toolchain.toml` pins the compiler. CoreKit crates are fetched from the
git revision declared in the workspace manifest and locked in `Cargo.lock`, so
no sibling checkout is required.

```sh
cargo check --locked --workspace
cargo build --locked -p shinki-emu-core-shinki-emu-luca
```

The second command writes the dynamic library under `target/debug/`
(`shinki_emu_core_luca.dll`, `.so` or `.dylib` depending on the host). Use
`--release` for a release build.

## Tests

```sh
cargo test --locked -p shinki-emu-luca --lib
cargo test --locked -p shinki-emu-luca --tests
cargo clippy --locked --workspace --all-targets --features shinki-emu-luca/fixtures -- -D warnings
```

The library test run includes a repository generality check that rejects
legacy discovery heuristics, fixed presentation colour literals and absolute
host paths. Tests that need a real game directory stay in
`tests/luca_asset_gated.rs` and cover read-only format/sample decoding. Point
`SHINKI_LUCA_GAME` at a game root and run them explicitly:

```sh
cargo test --locked -p shinki-emu-luca --test luca_asset_gated -- --ignored --nocapture
```

Without that environment variable the ignored tests print a skip reason and
pass.

## Probe tool

```sh
cargo run --locked -p shinki-emu-luca --bin luca_probe -- --help
```

`luca_probe` provides read-only inspection, stats, roundtrip, cache and frame
capture subcommands used during development and verification.

## Target platforms

Standalone core builds are produced for:

- Windows x64 (`x86_64-pc-windows-msvc`)
- Linux x64 (`x86_64-unknown-linux-gnu`)
- macOS x64 and Apple Silicon (`x86_64-apple-darwin`,
  `aarch64-apple-darwin`)
- Android arm64 and x64 (`aarch64-linux-android`, `x86_64-linux-android`)

OpenHarmony arm64 is bundled as a library inside a signed Manager HAP rather
than shipped as a standalone core package. iOS frameworks are not built.

## License

This repository is licensed under `MIT OR Apache-2.0`; see `LICENSE-MIT` and
`LICENSE-APACHE`. Third-party crates include CoreKit (`MIT OR Apache-2.0`),
`symphonia` (`MPL-2.0`), `serde`/`serde_json` (`MIT OR Apache-2.0`) and
`image` (`MIT OR Apache-2.0`). Notice and origin documents are maintained
alongside the packaged release.
