# Shinki LUCA Third-Party Notices

This file is distributed with the LUCA System core package. This repository's
own source is licensed under `MIT OR Apache-2.0`; the complete texts are in
`LICENSE-MIT` and `LICENSE-APACHE`. The package also carries
`licenses/rust-licenses.html` generated with `cargo-about 0.9.3`,
`licenses/pinned-sources.txt` for locked Git sources, and
`licenses/shinki.emu.luca/SOURCE.md` for MPL-2.0 crate source links.

## ShinkiEMU CoreKit

The core links crates from
<https://github.com/Project-Shinkirou/ShinkiEMU-CoreKit> pinned at revision
`d6606c3ba475ada1dc6947c883eb70a29b8c57e4`:

- `shinki-emu-abi` — Apache-2.0.
- `shinki-emu-build` — Apache-2.0 (build-time only).
- `shinki-emu-sdk` — GPL-3.0-only. The SDK provides the video decoder,
  shared runtime types and native audio output used by the core. Its exact
  source is the pinned CoreKit revision above; binary distribution of a core
  that includes the SDK must comply with GPL-3.0-only. License text is
  included in the generated Rust license report when the crate is resolved
  for the target.

## Roukaku platform audio

The OpenHarmony target uses the Roukaku platform queue and clocked null
device from the same revision as CoreKit. The source for both platform
crates is available at
<https://github.com/Project-Shinkirou/RoukakuEngine/tree/ff990a944414a4a518163dea42ac31315f1ade55>.
Their licenses are recorded in the per-target Rust license report.

## Noto Sans JP and Noto Sans SC font licenses

`Assets/Fonts/OFL-NotoSansJP.txt` and `Assets/Fonts/OFL-NotoSansSC.txt`
contain the SIL Open Font License, Version 1.1 texts for Noto Sans JP and
Noto Sans SC (Copyright 2014-2021 Adobe, with Reserved Font Name 'Source').
They are staged into the core package as
`licenses/shinki.emu.luca/OFL-NotoSansJP.txt` and
`licenses/shinki.emu.luca/OFL-NotoSansSC.txt`. Font binaries are not
distributed with the current core because CJK fallback rasterisation is not
yet connected; if a later package bundles them they remain under SIL OFL 1.1.

## AWS-LC / aws-lc-sys 0.48.0

The resolved dependency closure contains `aws-lc-sys 0.48.0`, licensed under
Apache-2.0 OR ISC and retaining the BoringSSL and OpenSSL notices in its
upstream license file. The unmodified upstream text is kept at
`docs/licenses/shinki-emu-luca/aws-lc-sys-0.48.0-LICENSE.txt` and staged as
`licenses/shinki.emu.luca/aws-lc-sys-0.48.0-LICENSE.txt`.

## Rust dependencies and MPL-2.0 sources

Rust dependency licenses and attributions are generated per target into
`licenses/rust-licenses.html`. Crates licensed under MPL-2.0 that are linked
into the core — including `option-ext` and the `symphonia` 0.5.5 and 0.6.1
families — have exact source archive links in
`docs/licenses/shinki-emu-luca/SOURCE.md`, staged as
`licenses/shinki.emu.luca/SOURCE.md`. Other third-party libraries keep their
upstream licenses and are recorded in the generated report.

## Opcode name table declaration

The 140-entry opcode name table in
`Source/Families/shinki-emu-luca/src/script/opcode.rs` is derived from names
and branch properties recorded from the reference engine's own opcode name
table and observed instruction stream, as recorded in the external format
fact base. It is not copied from any third-party source code. Public format
notes from `LuckSystem` (MIT) and `GARbro` (MIT) were used only for black-box
cross-checks, and `lbee-utils` (GPL-3.0) was not copied or line-by-line
rewritten. The table ships under this repository's MIT OR Apache-2.0 source
license; no game data, scripts or proprietary tables are included.
