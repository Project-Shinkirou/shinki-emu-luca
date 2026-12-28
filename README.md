# shinki-emu-luca

First-party ShinkiEMU core for the LUCA System engine family. The plugin
identifier is `shinki.emu.luca`, the family identifier is `luca-system`, and the core
implements Core ABI v4 with CPU frame and 48 kHz stereo PCM capabilities. It
is loaded by CoreKit v4 hosts (Manager and the headless runner) through the v4
`CoreApi` layout, standard extension tables and host directory service. It
recognises structurally valid `.pak` packages as `luca-system.pak`.

The optional `shinki.emu.vfs` v1 extension opens a read-only browser without
starting the VM. Native paths use the default resource index, including
embedded PAKs and loose WebM files. Granted file trees read PAKs directly,
with locale patches mounted last. Both return the original entry bytes,
convert CZ images to PNG and Ogg audio to PCM WAV, and expose common text
formats through CoreKit. Unnamed slots retain their numeric IDs. MVT and
loose movies are available as raw bytes only.

Run `cargo test --locked -p shinki-emu-luca --lib profile::vfs` for the
synthetic archive test. To check a local installation, set
`SHINKI_TEST_LUCA_ROOT` to its game directory and append
`-- --include-ignored --nocapture`. These tests use a browser session only.

The implementation is split between the engine crate
`Source/Families/shinki-emu-luca` and the dynamic library wrapper
`Source/Cores/shinki.emu.luca`. See
[Source/Families/shinki-emu-luca/README.md](Source/Families/shinki-emu-luca/README.md)
for crate-level build and test notes and
[docs/en/cores/shinki-emu-luca.md](docs/en/cores/shinki-emu-luca.md) for
format, behavior and limitation details.

The [story audit](docs/coverage/story.md) describes the tested builds,
route coverage, provisional effects and isolated headless checks. The
audit uses a separate save root and an explicit clocked null audio device.
No game data is included.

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
host paths. Two opt-in fixtures require external files. The CZ2 test
reads an encoded block and its plain counterpart. The movie test exercises
the decoder and the paced mixer until EOF. It accepts only null audio.

```sh
SHINKI_LUCA_CZ2_PAIR="$PAIR_DIR" cargo test --locked --release -p shinki-emu-luca --features fixtures --lib external_cz2_block_matches_original_bytes -- --ignored
SHINKI_LUCA_AUDIO_DEVICE=nullaudiodevice SHINKI_LUCA_MOVIE_SAMPLE="$MOVIE_FILE" cargo test --locked --release -p shinki-emu-luca --features fixtures --lib external_movie_plays_to_eof_on_clocked_null_audio -- --ignored --nocapture
```

For the interactive tests use a copy of the game, an empty test save
directory and a fresh output directory. The [story audit](docs/coverage/story.md)
covers input plans, different editions and known limitations.

```sh
cargo run --release --locked -p shinki-emu-luca --example story_controls -- --audio-device nullaudiodevice "$GAME_COPY" "$EMPTY_SAVE_ROOT" "$OUTPUT"
```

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

iOS and OpenHarmony arm64 builds are inputs for signed host assembly. They
require a matching host build. The release archives alone do not establish
device compatibility. OpenHarmony uses CoreKit's OHAudio sink for native
playback. Only an explicit null-device request starts the clocked PCM test
queue. Web hosts are outside this native build matrix.

## License

This repository is licensed under `MIT OR Apache-2.0`; see `LICENSE-MIT` and
`LICENSE-APACHE`. Third-party crates include CoreKit (`MIT OR Apache-2.0`),
`symphonia` (`MPL-2.0`), `serde`/`serde_json` (`MIT OR Apache-2.0`) and
`image` (`MIT OR Apache-2.0`). Notice and origin documents are maintained
alongside the packaged release.
