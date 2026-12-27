# LUCA System on Manager Web

This local candidate targets wasm32-unknown-emscripten. It uses the existing
LUCA VM and the Manager Web v4 CPU frame bridge. The package has no network
dependency for game files. Select the directory containing the game executable
and files/SCRIPT.PAK and files/PARAM.PAK.

## Build and run

Use sibling ShinkiEMU, CoreKit and shinki-emu-luca checkouts. The Rust SDK
revision is locked in Cargo.lock. The browser bridge was tested with CoreKit
f107fa1 with the local WebM/range extension and the focused-window change in Source/SDK/shinki-emu-browser/session.cpp.
Manager maps input to raster coordinates. The bridge must mark these events
focused for LUCA to accept pointer clicks. Run the CoreKit session.cpp test too.

Install the Rust target, Emscripten 6.0.6, Node with npm, Python and the Manager Web
prerequisites in Platforms/Web/README.md. From the producer root run

    python web/build.py
    node --test web/adapter.test.mjs
    cd ../ShinkiEMU
    python Platforms/Web/web.py build --producer ../shinki-emu-luca/web/web.json
    python Platforms/Web/web.py serve

The development build optimizes LUCA and its audio codecs. The optional
--profile release uses the release profile. Use the local Web source at
http://127.0.0.1:8092/ and install the LUCA package from Cores.

Run the local browser regression from the producer root with Python Playwright
and Edge. Supply the RB folder and the pkg directory from the Manager build.

    python web/smoke.py GAME_DIRECTORY --pkg ../ShinkiEMU/target/web/pkg

The check runs a loopback server, packages through Manager, loads the catalog,
verifies the ZIP, runs the real probe and runtime Workers, selects simplified
Chinese with the RB language menu and reopens the game in a second page load.
It uses read-only browser File objects and a temporary browser profile. Inspect
both sets of screenshots in target/browser-check. The check looks for nonzero
PCM on a clocked 48 kHz stereo null sink and checks that story frames change.
A normal Manager launch may sync grants under luca/ into the selected folder.

## Scope

* The Worker supplies a monotonic clock. Catch-up is capped at 100 ms per tick.
  The core publishes RGBA CPU frames at its own resolution. Canvas scaling
  preserves pointer mapping. No GPU scene submission, asset upscaling or
  requested internal resolution is declared.
* PAK reads are synchronous slices of granted files. Writes under /user/luca
  go to the per-game journal periodically and on orderly shutdown.
* The existing mixer supplies 48 kHz stereo PCM. Pausing silences browser
  requests without consuming mixed audio. No system audio endpoint is opened
  by the test.
* The browser decoder reads loose WebM files and disk PAK entries. LUCA checks
  the MVT header and selects the embedded WebM payload. CoreKit uses a bounded
  Worker queue and MediaBunny with WebCodecs. Each instance supports one active
  movie. Frames use the LUCA compositor. PCM uses the existing movie clock,
  timeline and mixer. Title animation loops without the native prefetch thread.
* This path requires browser support for the clip codecs. No added software
  codec fallback, seeking or executable-embedded movies. The entire OP/ED,
  scripted transitions, title idle trigger, subtitles, text replacement,
  manual save slots and full routes remain unverified.
* This is a local candidate. No release workflow, shared catalog, native target
  matrix or Manager registration was changed.

## Local acceptance

On Windows with Edge and the Manager Web 0.8.1 distribution (5400fe90),
the local 0.1.1-web.1 package was accepted by the catalog and ZIP loader.
Manager probe identified luca-system from the selected Summer Pockets
REFLECTION BLUE directory. The title menu, simplified Chinese selection,
story text and progression were visible. The second launch recovered
system.luca and continued in Chinese. The regression exercised pause/resume,
nonzero null-sink PCM, worker close and a new browser document. A separate
direct Worker run exercised pointer selection of START. This test uses
Manager modules directly without automating the complete Slint interface.


## WebM verification (0.1.1-web.2)

The producer bundles Mediabunny and its resampler in the generated ES module
using pinned dependencies in web/package-lock.json. Build with a CoreKit
checkout containing movie.cpp and the MP4/WebM range resolver in movie.js.
The game directory and browser profile are never part of the package.

For a focused movie check, install FFmpeg and run from the producer root

    python web/build.py --movie-test
    python web/movie_check.py GAME_DIRECTORY/files/movie

The test build in target/movie-probe exports a test entry point. The regular
producer uses target/luca-web and excludes that entry point. The check drives
MovieStage from an Edge Worker with a clocked null audio sink. It opens and
cancels a pending decoder, advances OP00.webm with nonzero PCM and the
video-only RB_ED02_zc.webm, then tests the first indexed MVT inside
files/image/BGMOVIE.PAK. A generated one-second 24 fps MVT checks full drain
and reopen. A separate test exercises the title player loop. These checks
do not rely on reaching a particular scene in a save file.
