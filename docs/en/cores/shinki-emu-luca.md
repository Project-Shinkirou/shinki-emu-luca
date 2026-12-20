---
title: LUCA System
description: Formats, native behavior and limits of LUCA System.
---

# LUCA System

`plugin_id: shinki.emu.luca` · Engine family: `luca`

The core is maintained in the standalone repository
[Project-Shinkirou/shinki-emu-luca](https://github.com/Project-Shinkirou/shinki-emu-luca).
Its Manager-facing package and configuration details are documented in
[Source/Cores/shinki.emu.luca/README.md](../../../Source/Cores/shinki.emu.luca/README.md),
and the repository overview is in the [README](../../../README.md).

## Formats

Packages use a 36-byte header of nine 32-bit little-endian words. The low
three flag bits select the number of pre-data words; optional bits mark a
12-byte unknown block and an entry name table. Entries are indexed with fixed
stride records, payload ranges are read on demand rather than loading the
whole package, and names are decoded as UTF-8. Zero-length entries stay in the
index but are rejected on read. The subdirectory name table is located between
the index and the first pre-data word; the 12-byte block position varies by
package. Format classification uses magic numbers first; scripts are detected
by validating the full instruction-length chain.

The executable is read only as data: PE32/PE32+ headers, sections, the
three-level resource tree, version resources, strings, RTTI/vtable task
references and embedded `PAK` resources are parsed without mapping or
executing game code. Embedded packages join the disk packages and loose
movies in one resource index, and language/resolution variants are selected
through an explicit variant catalog rather than guessed suffixes. Engine
profile facts supply the opcode name table, task categories, resource
templates and boot/title/menu references for the running executable.

Images are stored as five header variants with 64, 28, 18, 28 and 36-byte
headers, plus a longer 512-byte header variant for uncompressed images.
Indexed variants carry a palette and LZW-compressed blocks; the truecolor
variants use block compression, palette plus block compression, or a direct
pixel array. Decoding produces RGBA8 images with per-image validation of
dimensions, depth and block totals.

Audio entries are Ogg Vorbis streams. The source layer exposes sample rate,
channel count, total frames and a decoded PCM iterator without requiring a
seekable stream. The mixer produces 48 kHz stereo `f32` blocks with loop
points, crossfades, a finite effect bus, voice interruption policies and
half-float volume values.

Scripts are instruction streams of a little-endian `u16` length, an opcode
byte, a flag byte and parameter bytes, padded to even length. Decoding and
re-encoding preserve every byte, including padding and trailing alignment.
Jump and call targets are 32-bit byte offsets into the same package script
table; the VM keeps a shared return stack for subroutines and far calls.
Host tasks are dispatched through the executable's task table; implemented
engine tasks run on the shared 60 Hz tick and unknown tasks are reported and
completed in bounded time instead of stalling the VM.

Fonts use a metrics table of per-size tables covering the Basic Multilingual
Plane, plus glyph atlases stored as indexed `CZ2` images. Metrics tables and
atlases are discovered from the resource packages and selected by size and
family hint. Glyph lookup is bounds checked and unmapped codepoints are
counted. WebM movies decode through the shared CoreKit video decoder. `MVT`
containers are parsed from their 34-byte header and decoded as embedded WebM
streams, with clock-sampled frame selection and one-shot or looping playback.

## Native behavior and limits

The VM owns integer, string and flag state, evaluates conditions and
expressions, and advances only through host-clock `step` calls. Waits and
frame-based pauses suspend at the current instruction and resume once the
injected clock passes the deadline; no wall-clock sleep or busy wait is used
inside the VM. Events remain in one ordered queue so messages, audio commands,
controls and flag changes preserve script order. Unknown or unimplemented
opcodes advance by their recorded length, increment a counter and emit a
diagnostic instead of failing the script. Fields whose binary layout is not
established are preserved raw or counted as unrecorded forms. The script
profile is derived from the executable's opcode table when one is available,
with a recorded fallback table otherwise.

Scene instructions map to layers keyed by a two-byte handle, with priority,
visibility, position, scale, rotation, opacity, blend mode and mask state.
Tweens evaluate deterministically at a supplied time for move, fade, scale,
rotation, shake, quake, scroll and custom moves, with fast-forward stopping at
the terminal value. Transitions use a 60 Hz tick timeline; unknown wipe, fade
or delay parameters degrade to an instant switch with a diagnostic. The CPU
canvas composites layers in priority order into RGBA8 pixels; missing images
stay transparent and are counted.

Text layout parses inline speaker, pause, line break, ruby, weight and colour
markers and wraps greedily using metric widths. Message reveal and pauses are
driven by a text feed clock. Message windows, advance cursors, speaker tabs,
HUD controls, choice sheets, history overlays, option screens, save/load
screens, galleries, voice/music lists and system menus are selected from the
configured resource entries, the executable's task facts and each asset's own
pixel structure; layout defaults come from the global configuration rather
than per-work constants. Missing resources keep a deterministic fallback and
increment diagnostics. Selection menus lay out their `$d` segments and
normalise keyboard, pointer and touch input into one action model.

In-game message windows prefer the paired frames that match the configured
base resolution over legacy variant masks, anchor text, speaker and advance
markers inside the visible alpha band, and expose the engine's ten-element
state/progress alpha curve. Reading-mode control strips and animated
indicator sheets are display-only; they never become fake clickable buttons.
Icon-grid system menus place their cells with relative margins and center
shorter second rows, while sheet-free legacy menu lists keep their own
layout.

Global configuration defaults derive the base resolution and language from
the executable and resources, then read `key=value` text overrides; unknown
keys and opaque configuration containers are preserved. The base frame is
mapped to the host frame by an explicit display mapping and nearest-neighbour
scaling. Language, font, text speed, volume, window layout and title layout
changes reload the live UI and re-select localized text slots. Saves and cache
files are written only below resolved declared roots. An explicit absolute
`save_root` is used directly; a relative one is bounded to the game root, and
an empty one selects the host data directory under `luca/<game_id>`, falling
back to `<game>/savedata`. The Manager-facing configuration also declares
`script_root`, `font_fallback`, `skip_movie` and `headless_audio_device`; see
the core package README for their current effect.

Saves support the core's own container and the native on-disk shapes. New
slots are written by default as the original native triple
`data<NNN>.dat/.info/.thm`, following the container variant, metadata record
width and thumbnail size selected for the runtime: the executable profile's
hash implementation features select the newer XXH64/extended/320×180 or older
MD5/compact/328×184 generation, then loaded slots and explicit read-only
samples provide fallbacks, and the MD5/compact variant remains the default
when no evidence exists; the core `LUCASV01` container is only used as an
explicit legacy/internal/test fallback. The native body encodes the verified
script entry/offset position inside the recorded main, history and queue
record structure and leaves unestablished fields as deterministic zeros; the
version-1 (MD5) body follows the original record prefix order: empty count
list, four-entry UTF-16 string table, script slot with 24-bit offset, frame and
task fields, scene/layer slot tables, packed fields and flag byte, with the
history record repeating the same prefix and the main record padded to the
recorded length. Per-object state tails and unestablished packed fields stay
deterministic zero entries instead of guessed values. Overwriting an earlier
version-1 core layout (the old minimal skeleton or the previous misaligned
record layout) upgrades it to the selected variant's full structure, while a
legal original slot of that variant keeps its unknown bytes and metadata
verbatim and updates only the verified fields. Early minimal skeletons and
slots of another container generation are recognised and replaced on
confirmed overwrite. The core snapshot that restores variable and
scene state on load is kept in a sidecar block beside the native system
progress record. Structured extended bodies are parsed past their block and
string prefix: string groups map to variable ids from `0x65` with three text
variants, and active scene layer slots restore their image word, position,
scale and opacity with image classes composed from resource metadata; blocks,
pair tables, frame stacks and the remaining state bytes stay opaque. Minimal
bodies without the structured prefix keep the earlier script-only decode.
Native slots
are read from `data<NNN>.dat/.info/.thm` sets: the container header carries an
integrity digest and a raw or single-block LZW payload, the `.info` record
holds fixed text slots and trailing words, and the `.thm` thumbnail is a PNG
decoded to RGBA8. Native configuration files are tag/block containers whose
unknown blocks and trailing bytes round-trip verbatim; the core settings block
is updated only when present. System data has a native system slot and a core
sidecar for progress, gallery unlocks, voice/music favorites, slot index and
core snapshot state. Unknown or unestablished payload fields are preserved as
opaque bytes, and corrupted or unrecognised inputs are rejected and counted
before any state is applied. Slot writes reject unconfirmed overwrites, keep
backups when requested and never leave the declared save directory.

Native save root discovery is generic and ordered by priority: the
`SHINKI_LUCA_NATIVE_SAVEDATA` environment override (one or more absolute
paths), then the global configuration `save_root` key (validated, persisted in
`key=value` settings and counted when invalid), then the declared default save
directory, then the original engine's generic local roots (the `savedata`
directory next to the executable, then the per-user application data
`<engine>/<title>/savedata` derived at runtime from the executable's storage
namespace and the configured or version-resource title), then the game root's
`savedata` directory, and finally redirected save directories found by a
bounded content scan of the per-user application data base (`appdata_scan`).
The scan runs only when no explicit `SHINKI_LUCA_NATIVE_SAVEDATA` value is
set and never inspects directory, vendor or account names: it walks up to
three directory levels below the application data base in sorted breadth-first
order without following symbolic links, stops at fixed directory and candidate
budgets, and accepts a directory only when it directly holds a native slot
whose metadata parses under a recorded layout, whose title matches the runtime
title after whitespace/case normalisation, and whose container passes its
recorded digest. Duplicate paths are removed, invalid derived components are
counted without panicking, and only the writable configured or declared root
accepts writes. An explicit external root and every scanned root are listed by
the save/load UI with its slots, thumbnails and decoded verified body fields,
but stay read-only until that directory is also configured as the writable
root: new saves, deletes, clears and sidecar writes go only to the configured
or declared writable directory and never modify a read-only external source.
Invalid path values are counted without panicking, and relative configured
roots stay bounded to the game root. The root/source and slot summaries are
deterministic and report source labels, access, invalid counts and digests
without paths.

Redirected locations that cannot be derived from the game's own files or
configuration — for example a save directory managed by an external emulator
whose configuration carries no path — are covered only by the content scan
above or by explicit declaration. To pin an external directory (including a
layout deeper than three levels below the application data base or one
outside it), set `SHINKI_LUCA_NATIVE_SAVEDATA` to the absolute directory list
(separator-delimited; read-only, and it replaces the heuristic scan), or
configure `save_root` to make that directory the writable root. The host's
declared save directory and relative `save_root` paths stay bounded to the
game root. Scan results depend on what currently exists below the per-user
application data base, so deterministic runs compare summaries only over the
same tree.

The ABI session publishes RGBA8 top-down CPU frames at the configured base
resolution (detected from the running game's resources, falling back to
1920×1080) scaled to the host frame at 60 Hz from the host clock. It targets
Core ABI v4: the exported table uses the v4 header and layout, exposes
diagnostics, probe, session control and CPU frame through standard extension
tables, and reads host directories from the open request service table, so
CoreKit v4 hosts load it without an ABI or layout fallback. It runs the
boot-logo sequence, title screen with animation and audio, scenario VM,
message/choice/backlog presentation, HUD and reading modes, system UI and
host-task dispatch; it queues input events in order and leases frame buffers
that remain valid until released. Session audio starts a lazy worker on the
first playback command, honours pause/resume and drains on close.

Release packages use the `shinki.emu.core_package.v2` manifest with the Core
ABI v4 fingerprint `shinki.emu.native.c.v4`, a runtime descriptor for the
build target and the exact payload digests; the install receipt binds the
manifest SHA-256, and the local install helper updates the library digest,
receipt and package manifest before re-verifying the installed package.

## Oracle parity checks

The core exposes strict resource parity checks through `luca_probe`. The
`parity` subcommand runs the requested main flows under strict trace recording
and reports request and violation counts by category plus a deterministic
digest. The `parity-diff` subcommand aligns an external read-only startup log
with the strict trace and reports matched, not-requested, unexpected,
missing-in-index and wrong-variant counts plus a deterministic digest. Both
probes classify only normalized logical resource names; absolute paths,
resource contents and sample bytes are never printed or stored.

The committed per-commit flow set is `boot`, `title`, `menu`, `start`,
`message`, `select`, `backlog`, `options`, `save_load`, `gallery`,
`voice_music` and `system_menu`. Discovery flows exercise the data-driven UI
plans, and the scenario flows drive a bounded session with an injected clock.
Strict mode is explicitly enabled by the probes and the regression gate: any
missing, empty-slot or derived-fallback resource request counts as a violation
and exits non-zero. Outside strict mode the core keeps its deterministic
diagnosed fallback behavior, so default session semantics do not change.

The regression gate checks every flow's strict summary and the combined digest
against the matched baseline. For `parity-diff`, the external startup log is a
read-only evidence input discovered in the reference root; the committed
baseline stores only flows, summaries, category counts and digests. Nonzero
residual `oracle_requested_core_not_requested` and
`core_requested_oracle_not_requested` counts are accepted only with a
recorded rationale, reflecting startup-only oracle scope versus runtime/UI
resource requests, while index-missing, wrong-variant and fallback-violation
categories must stay at zero. A missing required reference log, baseline
record or required flow fails the gate instead of being skipped. Reference
resources and startup logs are never copied into the repository.

## Regression baseline

`.shinki/regression.py --self-test` verifies the offline parity, parity-diff
and headless gate checks. The 60-frame headless session step requires exit
code 0, Core ABI `shinki.emu.native.c.v4`, `presented_samples == 60`, a
bounded `acquired_frames` count (60 to 1200) and zero consumed input messages.
A baseline with a fixed `headless_pixel_hash` additionally requires the final
pixel hash to match. A baseline may set `headless_pixel_policy` to `observed`
with a `headless_pixel_policy_note` and `headless_pixel_hash_observed`, in
which case the measured `final_pixel_hash` is printed as an observation only:
real host-clock boot fade and title movie animation land on different frames
under slow headless sampling. This human-approved criterion change affects
only the observed pixel hash and does not relax any other regression gate or
strict parity requirement.

## Unsupported items

- GPU compositing is not used; all frame output goes through the CPU RGBA8
  canvas.
- Image depths and `CZ` header variants outside the recorded versions are
  rejected with an error.
- `MVT` containers that do not match the recorded header or WebM payload
  layout, and WebM streams rejected by the shared decoder, are counted as
  diagnostics instead of breaking the session.
- Expression forms with indexed variables or string comparison and several
  run-time control forms are parsed but not evaluated; conditions fall through
  and are counted.
- Unknown opcodes, unrecorded instruction parameter forms, unsupported text
  markers and unknown transition parameters are counted and reported, not
  silently treated as success.
- Glyphs missing from the package font are counted; the bundled CJK fallback
  is not yet included, and `font_fallback` currently has no effect.
- Extended native body restoration covers the verified script position,
  string variables and active scene layers (image word, position, scale and
  opacity with metadata-driven composition); integer/flag variables, layer
  priority/visibility bits beyond the recorded fields, pair tables, frame
  stacks and remaining state bytes stay opaque and keep zero placeholders on
  write. Version-1 per-object state tails, packed flag meanings and queue
  record contents stay opaque; new version-1 bodies emit empty object entries
  in the verified prefix layout. New native bodies leave those unknown
  sections zeroed, and the original executable round-trip of core-written
  slots remains a pending human acceptance item. Automatic/quick slot
  numbering choices and some system-data semantics remain provisional.
- `Exit` has no host quit request in Core ABI v4; the system menu records the
  exit action and closes without terminating the host process.
- Interactive confirmation shortcuts and fallback chrome without matching
  resources are deterministic provisional layouts and are counted in
  diagnostics.
- iOS frameworks are not produced.

See the [core directory](https://project-shinkirou.github.io/en/shinkiemu/cores/)
for build and release status and the
[Core ABI guide](https://github.com/Project-Shinkirou/ShinkiEMU/blob/main/docs/en/core-abi.md)
for the session contract.
