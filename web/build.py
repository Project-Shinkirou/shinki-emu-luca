"""Build the LUCA browser producer for Platforms/Web/web.py --producer."""
import argparse
import os
from pathlib import Path
import subprocess

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
TARGET = "wasm32-unknown-emscripten"


def build(kit, target, profile):
    bridge = kit / "Source/SDK/shinki-emu-browser"
    include = kit / "Source/FamilyApi/shinki-emu-abi/include"
    out = ROOT / "target/luca-web"
    out.mkdir(parents=True, exist_ok=True)
    command = ["cargo"]
    if profile == "dev":
        for name in ("shinki-emu-luca", "miniz_oxide", "symphonia-core", "symphonia-codec-vorbis"):
            command.extend(["--config", f"profile.dev.package.{name}.opt-level=2"])
    subprocess.run([*command, "rustc", "--locked", "--target", TARGET,
                    "--target-dir", str(target), "--profile", profile,
                    "-p", "shinki-emu-core-shinki-emu-luca", "--lib", "--crate-type", "staticlib"],
                   cwd=ROOT, check=True, env={**os.environ, "CARGO_PROFILE_DEV_DEBUG": "0"})
    lib = target / TARGET / ("debug" if profile == "dev" else profile) / "libshinki_emu_core_luca.a"
    js = out / "core_bg.js"
    subprocess.run(["em++", str(bridge / "session.cpp"), "-I" + str(include), str(lib),
                    "-std=c++20", "-fwasm-exceptions", "--no-entry", "-sMODULARIZE=1",
                    "-sEXPORT_NAME=createCore", "-sENVIRONMENT=worker", "-sALLOW_MEMORY_GROWTH=1",
                    "-sSTACK_SIZE=16777216", "-sINITIAL_MEMORY=67108864",
                    "-sEXPORTED_FUNCTIONS=_shinki_emu_query,_malloc,_free,_luca_pcm",
                    "-sEXPORTED_RUNTIME_METHODS=HEAPU8,UTF8ToString,FS",
                    "-O2" if profile == "release" else "-sASSERTIONS=1", "-o", str(js)], check=True)
    (out / "core.js").write_bytes(b"\n".join(file.read_bytes() for file in
                                 (js, bridge / "bindings.js", HERE / "audio.js")))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--corekit", type=Path, default=ROOT.parent / "CoreKit")
    parser.add_argument("--target-dir", type=Path, default=os.getenv("CARGO_TARGET_DIR", ROOT / "target"))
    parser.add_argument("--profile", choices=["dev", "release"], default="dev")
    args = parser.parse_args()
    build(args.corekit.resolve(), args.target_dir.resolve(), args.profile)
