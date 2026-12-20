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
cargo test --locked -p shinki-emu-luca --features fixtures --test script_exec
cargo test --locked -p shinki-emu-luca --features fixtures --test fixture_matrix
cargo clippy --locked --workspace --all-targets --features shinki-emu-luca/fixtures -- -D warnings
```

The library test run includes a repository generality check that rejects
legacy discovery heuristics, fixed presentation colour literals and absolute
host paths. The `fixture_matrix` test target drives synthetic multi-profile
archives through boot logos, title menus, routes, choices, system menus and
system data with recorded deterministic frame hashes and interaction traces.
Tests that need a real game directory stay in
`tests/luca_asset_gated.rs` and are ignored by default. Point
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

## Oracle parity gate

`luca_probe parity <game-root> --flow <flow,...> --strict` runs the selected
main flows under strict trace recording and prints a deterministic
`parity_report` summary with request count, violation count, violation
categories and a digest. Strict mode treats missing, empty-slot and
derived-fallback resource requests as gate violations; normal core operation
keeps its deterministic diagnosed fallback behavior unless strict mode is
explicitly requested.

`luca_probe parity-diff <startup-log> <game-root> --flow <flow,...>
[--expect-digest <hex>]` compares an external read-only startup log with the
strict core trace. It aligns normalized logical resource requests and prints a
deterministic `parity_diff_summary` plus per-category counts and digest.

`.shinki/regression.py` runs both probes as a per-commit gate against the
matched baseline. It checks the strict summary and digest of every committed
flow plus the combined digest, and checks the parity-diff summary, digest and
category counts. The committed flow set covers `boot`, `title`, `menu`,
`start`, `message`, `select`, `backlog`, `options`, `save_load`, `gallery`,
`voice_music` and `system_menu`. Nonzero residual `not_requested` and
`unexpected` counts require a recorded rationale in the gate, while
index-missing, wrong-variant and fallback-violation categories must remain
zero. Baselines store only flows, summaries, category counts and digests. The
reference resources and startup log are read-only external inputs and are
never committed, and the gate fails when a required log or baseline field is
missing.

## Regression baseline

`.shinki/regression.py --self-test` runs offline checks for the strict parity
and parity-diff gates plus the headless report gate.

The headless step runs a 60-frame headless session through the built core
library and always requires exit code 0, Core ABI `shinki.emu.native.c.v4`,
`presented_samples == 60`, a bounded `acquired_frames` count (60 to 1200) and
`consumed_input_messages == 0`. By default it also requires
`final_pixel_hash` to equal the baseline's fixed `headless_pixel_hash`. A
baseline may instead set `headless_pixel_policy` to `observed` together with a
`headless_pixel_policy_note` and `headless_pixel_hash_observed`; the measured
`final_pixel_hash` is then printed as an observation only and does not fail
the gate. The observed policy is used where the real host clock drives boot
fade and title movie animation and slow headless sampling lands on different
frames; it does not relax the ABI, sample count, frame bounds, consumed input,
exit code or any other A/B gate.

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
