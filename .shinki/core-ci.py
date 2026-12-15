#!/usr/bin/env python3
"""Build the LUCA System core cdylib and produce the CoreKit Cargo receipt."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
WINDOWS = "x86_64-pc-windows-msvc"
LINUX = "x86_64-unknown-linux-gnu"
MACOS = ("aarch64-apple-darwin", "x86_64-apple-darwin")
ANDROID = ("aarch64-linux-android", "x86_64-linux-android")
TARGETS = (WINDOWS, LINUX, *MACOS, *ANDROID)
PRODUCER = "shinki-emu-luca"
LIBRARY = "shinki-emu-core-shinki-emu-luca"


def cargo_messages(messages):
    with messages.open(encoding="utf-8") as stream:
        for line in stream:
            yield json.loads(line)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=TARGETS)
    parser.add_argument("--mode", required=True, choices=["standalone"])
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    target = args.target
    env = os.environ.copy()
    host = subprocess.check_output(
        ["rustc", "--print", "host-tuple"], cwd=ROOT, env=env, text=True
    ).strip()
    expected = LINUX if target in ANDROID else target
    if host != expected:
        parser.error(f"{target} requires a {expected} runner, found {host}")

    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    messages = out / "cargo.jsonl"
    partial = out / "cargo.jsonl.partial"
    messages.unlink(missing_ok=True)
    partial.unlink(missing_ok=True)
    if target in ANDROID:
        subprocess.run(
            ["rustup", "target", "add", target], cwd=ROOT, env=env, check=True
        )

    flags = ["--locked", "--release", "--lib", "--target", target]
    with partial.open("wb") as stream:
        build = subprocess.run(
            ["cargo", "build", "-p", LIBRARY, *flags, "--message-format=json"],
            cwd=ROOT,
            env=env,
            stdout=stream,
        )
    if build.returncode:
        for message in cargo_messages(partial):
            if text := message.get("message", {}).get("rendered"):
                print(text, file=sys.stderr, end="")
        build.check_returncode()

    tests = ["cargo", "test", "-p", PRODUCER, *flags]
    if target in ANDROID:
        tests.append("--no-run")
    subprocess.run(tests, cwd=ROOT, env=env, check=True)
    partial.replace(messages)


if __name__ == "__main__":
    main()
