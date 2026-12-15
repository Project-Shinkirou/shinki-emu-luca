# shinki-emu-luca

First-party LUCA System engine family for ShinkiEMU. The crate implements the
Core ABI v3 plugin `shinki.emu.luca` (family `luca`, format `luca.pak`) and the
`Source/Cores/shinki.emu.luca` package exports its `shinki_emu_query` entry
point as a dynamic library.

See the repository [README](../../../README.md) for targets and licensing,
[Source/Cores/shinki.emu.luca/README.md](../../Cores/shinki.emu.luca/README.md)
for packaging, installation and configuration, and
[docs/en/cores/shinki-emu-luca.md](../../../docs/en/cores/shinki-emu-luca.md)
for format and behavior notes.

## Layout

- `Cargo.toml` — workspace root with the family crate and the dynamic core
  wrapper crate.
- `Source/Families/shinki-emu-luca` — descriptor, probing, PAK/CZ/font/script
  parsing, VM, scene, text, audio, save and ABI session code, plus the
  `luca_probe` observation tool.
- `Source/Cores/shinki.emu.luca` — `cdylib` package that re-exports
  `shinki_emu_query`.
- `.shinki/core.toml` and `.shinki/runtime.json` — plugin metadata consumed by
  packaging and the Manager.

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
development; run it with `--help` for the list.
