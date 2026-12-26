#!/usr/bin/env python3
"""Build the LUCA System core cdylib and produce the CoreKit Cargo receipt."""
import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
WINDOWS = "x86_64-pc-windows-msvc"
LINUX = "x86_64-unknown-linux-gnu"
MACOS = ("aarch64-apple-darwin", "x86_64-apple-darwin")
ANDROID = ("aarch64-linux-android", "x86_64-linux-android")
SIGNED = ("aarch64-apple-ios", "aarch64-unknown-linux-ohos")
TARGETS = (WINDOWS, LINUX, *MACOS, *ANDROID, *SIGNED)
PRODUCER = "shinki-emu-luca"
LIBRARY = "shinki-emu-core-shinki-emu-luca"


def command_output(env, *command):
    return subprocess.check_output(command, cwd=ROOT, env=env, text=True).strip()


def export_for_closure(env, name, value):
    if path := env.get("GITHUB_ENV"):
        with Path(path).open("a", encoding="utf-8") as stream:
            print(f"{name}={value}", file=stream)


def add_link_flag(env, flag):
    flags = env.get("CARGO_ENCODED_RUSTFLAGS", "\x1f".join(env.get("RUSTFLAGS", "").split()))
    env["CARGO_ENCODED_RUSTFLAGS"] = (
        f"{flags}\x1f-C\x1flink-arg={flag}" if flags else f"-C\x1flink-arg={flag}"
    )


def windows_environment(env):
    if env.get("VSCMD_ARG_TGT_ARCH") != "x64":
        vswhere = Path(env["PROGRAMFILES(X86)"]) / "Microsoft Visual Studio/Installer/vswhere.exe"
        install = subprocess.check_output(
            [
                str(vswhere),
                "-latest",
                "-products",
                "*",
                "-requires",
                "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                "-property",
                "installationPath",
            ],
            text=True,
        ).strip()
        if not install:
            raise RuntimeError("Visual Studio with x64 C++ build tools is required")
        vcvars = Path(install) / "VC/Auxiliary/Build/vcvars64.bat"
        shell = env["COMSPEC"]
        settings = subprocess.check_output(
            f'"{shell}" /d /s /c ""{vcvars}" >nul && set"',
            executable=shell,
            text=True,
        )
        for line in settings.splitlines():
            if "=" in line and not line.startswith("="):
                key, value = line.split("=", 1)
                env[key.upper()] = value
    redist = env.get("VCTOOLSREDISTDIR")
    if not redist or not Path(redist, "x64").is_dir():
        raise RuntimeError("MSVC x64 redistributables are required for the native closure")
    export_for_closure(env, "VCToolsRedistDir", redist)
    return env


def host_environment(env, target):
    # Shared CoreKit setup supplies the Rust targets, SDKs and cross linkers.
    env["SHINKI_LUCA_AUDIO_DEVICE"] = "nullaudiodevice"
    if target == WINDOWS and os.name == "nt":
        return windows_environment(env)
    if target == LINUX:
        add_link_flag(env, "-Wl,-rpath,$ORIGIN")
    if target in MACOS:
        env.setdefault("MACOSX_DEPLOYMENT_TARGET", "13.0")
        export_for_closure(env, "MACOSX_DEPLOYMENT_TARGET", env["MACOSX_DEPLOYMENT_TARGET"])
    return env


def cargo_messages(messages):
    with messages.open(encoding="utf-8") as stream:
        for line in stream:
            yield json.loads(line)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=TARGETS)
    parser.add_argument("--mode", required=True, choices=["standalone", "signed-input"])
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    target = args.target
    env = os.environ.copy()
    host = command_output(env, "rustc", "--print", "host-tuple")
    expected = "signed-input" if target in SIGNED else "standalone"
    if args.mode != expected:
        parser.error(f"{target} requires {expected} mode")

    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    env = host_environment(env, target)
    messages = out / "cargo.jsonl"
    partial = out / "cargo.jsonl.partial"
    messages.unlink(missing_ok=True)
    partial.unlink(missing_ok=True)

    flags = ["--locked", "--release", "--lib", "--target", target]
    with partial.open("wb") as stream:
        build = subprocess.run(
            ["cargo", "build", "-p", LIBRARY, *flags, "--message-format=json"],
            cwd=ROOT,
            env=env,
            stdout=stream,
            check=False,
        )
    if build.returncode:
        for message in cargo_messages(partial):
            if text := message.get("message", {}).get("rendered"):
                print(text, file=sys.stderr, end="")
        build.check_returncode()

    if host == target:
        subprocess.run(
            ["cargo", "test", "-p", PRODUCER, *flags], cwd=ROOT, env=env, check=True
        )
    partial.replace(messages)


if __name__ == "__main__":
    main()
