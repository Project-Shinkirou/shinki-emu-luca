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

Images are stored as five header variants with 64, 28, 18, 28 and 36-byte
headers. Indexed variants carry a palette and LZW-compressed blocks; the
truecolor variants use block compression, palette plus block compression, or a
direct pixel array. Decoding produces RGBA8 images with per-image validation
of dimensions, depth and block totals.

Audio entries are Ogg Vorbis streams. The source layer exposes sample rate,
channel count, total frames and a decoded PCM iterator without requiring a
seekable stream. The mixer produces 48 kHz stereo `f32` blocks with loop
points, crossfades, a finite effect bus, voice interruption and half-float
volume values.

Scripts are instruction streams of a little-endian `u16` length, an opcode
byte, a flag byte and parameter bytes, padded to even length. Decoding and
re-encoding preserve every byte, including padding and trailing alignment.
Jump and call targets are 32-bit byte offsets into the same package script
table; the VM keeps a shared return stack for subroutines and far calls.

Fonts use a metrics table of per-size tables covering the Basic Multilingual
Plane, plus glyph atlases stored as indexed `CZ2` images. Glyph lookup is
bounds checked and unmapped codepoints are counted. WebM movies decode through
the shared CoreKit video decoder. `MVT` containers are recognised but rejected
with an unsupported diagnostic.

## Native behavior and limits

The VM owns integer, string and flag state, evaluates conditions and
expressions, and advances only through host-clock `step` calls. Waits and
frame-based pauses suspend at the current instruction and resume once the
injected clock passes the deadline; no wall-clock sleep or busy wait is used
inside the VM. Events remain in one ordered queue so messages, audio commands,
controls and flag changes preserve script order. Unknown or unimplemented
opcodes advance by their recorded length, increment a counter and emit a
diagnostic instead of failing the script. Fields whose binary layout is not
established are preserved raw or counted as unrecorded forms.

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
driven by a text feed clock. Selection menus lay out their `$d` segments and
normalise keyboard, pointer and touch input into one action model. Save
containers are the core's own format: a fixed header, a UTF-8 JSON metadata
block holding variable and scene snapshots, a PNG thumbnail and an FNV-1a
checksum. Damaged or foreign files are rejected before any state is applied.

Saves and cache files are written only below resolved declared roots. An
explicit absolute `save_root` is used directly; a relative one is bounded to
the game root, and an empty one selects the host data directory under
`luca/<game_id>`, falling back to `<game>/savedata`. The Manager-facing
configuration also declares `script_root`, `font_fallback`, `skip_movie` and
`headless_audio_device`; see the core package README for their current effect.

The ABI session publishes 1920×1080 RGBA8 top-down CPU frames at 60 Hz from
the scene and tween timeline, queues input events in order and leases frame
buffers that remain valid until released. Session audio starts a lazy worker
on the first playback command, honours pause/resume and drains on close. The
current session leaves unresolved image layers transparent: entry-script
execution, image-word-to-texture resolution and text/select presentation are
not yet connected to the ABI session.

## Unsupported items

- The original save format is not parsed or written; saves use the core's own
  container only.
- GPU compositing is not used; all frame output goes through the CPU RGBA8
  canvas.
- `MVT` movies are unsupported and report a diagnostic.
- Image depths and `CZ` header variants outside the five recorded versions are
  rejected with an error.
- Expression forms with indexed variables or string comparison and several
  run-time control forms are parsed but not evaluated; conditions fall through
  and are counted.
- Unknown opcodes, unrecorded instruction parameter forms, unsupported text
  markers and unknown transition parameters are counted and reported, not
  silently treated as success.
- Glyphs missing from the package font are counted; the bundled CJK fallback
  is not yet included, and `font_fallback` currently has no effect.
- iOS frameworks are not produced.

See the [core directory](https://project-shinkirou.github.io/en/shinkiemu/cores/)
for build and release status and the
[Core ABI guide](https://github.com/Project-Shinkirou/ShinkiEMU/blob/main/docs/en/core-abi.md)
for the session contract.
