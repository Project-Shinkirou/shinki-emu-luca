# Origins

`shinki-emu-luca` starts a clean Git history on 2026-12-13. Its source is an
original, clean-room Rust implementation of the LUCA System core ABI v4
plugin. No code from `lbee-utils` (GPL-3.0) was copied or rewritten line by
line; its output was used only for black-box comparison of format facts.
Public format notes from `LuckSystem` (MIT) and `GARbro` (MIT) were consulted
for cross-checking; no source code from either project is included. The
format fact base lives outside this repository and the code implements only
the behavior recorded there.

## Opcode name table

`Source/Families/shinki-emu-luca/src/script/opcode.rs` records instruction
names and branch layouts observed in the reference engine's own opcode name
table and instruction stream. Names and numbers come from that table and a
histogram comparison; no instruction boundary is moved by a name assignment,
because records are skipped by their own length. No third-party opcode table
code is copied or transcribed. The declaration and its licensing status are
covered in `THIRD_PARTY_NOTICES.md`.

## Assets

`Assets/Fonts` contains only the SIL Open Font License 1.1 texts for Noto Sans
JP and Noto Sans SC, reserved for the optional CJK glyph fallback. Font binary
files, game scripts, artwork, sound recordings, fonts from games, executables
and player saves are excluded. `Assets/Profiles.json` contains identifiers,
format facts and numeric configuration for supported builds. Unit tests
use generated data. Opt-in sample checks use locally supplied files and
separate save directories.

## Dependencies

ShinkiEMU CoreKit crates (`shinki-emu-abi`, `shinki-emu-sdk`,
`shinki-emu-build`) are pinned by revision in `Cargo.toml` and `Cargo.lock`,
matching the hosting project's lockfile. Other Rust dependencies resolve from
crates.io under `Cargo.lock`. License texts and attributions are recorded in
`THIRD_PARTY_NOTICES.md` and copied into the core package by the build
manifest.
