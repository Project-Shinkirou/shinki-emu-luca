#!/usr/bin/env python3
"""Build the LUCA System core cdylib and produce the CoreKit Cargo receipt."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
WINDOWS = "x86_64-pc-windows-msvc"
LINUX = "x86_64-unknown-linux-gnu"
MACOS = ("aarch64-apple-darwin", "x86_64-apple-darwin")
ANDROID = {"aarch64-linux-android": "arm64-v8a", "x86_64-linux-android": "x86_64"}
TARGETS = (WINDOWS, LINUX, *MACOS, *ANDROID)
NDK_REVISION = "30.0.16248370"
ANDROID_API = 28
PRODUCER = "shinki-emu-luca"
LIBRARY = "shinki-emu-core-shinki-emu-luca"


def command_output(env, *command):
    return subprocess.check_output(command, cwd=ROOT, env=env, text=True).strip()


def require_tools(env, *names):
    for name in names:
        if not shutil.which(name, path=env["PATH"]):
            raise RuntimeError(f"{name} is required on the native build PATH")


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


def android_environment(env, target):
    sdk = env.get("ANDROID_HOME") or env.get("ANDROID_SDK_ROOT")
    configured = env.get("ANDROID_NDK_HOME") or env.get("ANDROID_NDK_ROOT")
    if env.get("RUNNER_ENVIRONMENT") == "github-hosted":
        if not sdk:
            raise RuntimeError("the Android SDK is required on the hosted runner")
        ndk = Path(sdk) / "ndk" / NDK_REVISION
        if not (ndk / "source.properties").is_file():
            sdkmanager = Path(sdk) / "cmdline-tools/latest/bin/sdkmanager"
            command = [str(sdkmanager), f"--sdk_root={sdk}"]
            subprocess.run(
                [*command, "--licenses"], input="y\n" * 100, text=True, env=env, check=True
            )
            subprocess.run(
                [*command, "--channel=0", f"ndk;{NDK_REVISION}"], env=env, check=True
            )
    elif configured:
        ndk = Path(configured)
    elif sdk:
        ndk = Path(sdk) / "ndk" / NDK_REVISION
    else:
        raise RuntimeError(f"set ANDROID_NDK_HOME to NDK {NDK_REVISION}")
    ndk = ndk.resolve()
    properties = ndk / "source.properties"
    if not properties.is_file() or not any(
        key.strip() == "Pkg.Revision" and value.strip() == NDK_REVISION
        for key, _, value in (line.partition("=") for line in properties.read_text().splitlines())
    ):
        raise RuntimeError(f"expected Android NDK {NDK_REVISION} at {ndk}")
    llvm = ndk / "toolchains/llvm/prebuilt/linux-x86_64"
    tools = llvm / "bin"
    clang = tools / f"{target}{ANDROID_API}-clang"
    clangxx = tools / f"{target}{ANDROID_API}-clang++"
    ar = tools / "llvm-ar"
    if not all(path.is_file() for path in (clang, clangxx, ar)) or not (
        llvm / "sysroot/usr/lib" / target / str(ANDROID_API)
    ).is_dir():
        raise RuntimeError(f"NDK toolchain missing API {ANDROID_API} inputs for {target}")
    key = target.replace("-", "_")
    env.update(
        {
            "ANDROID_NDK_HOME": str(ndk),
            "ANDROID_NDK_ROOT": str(ndk),
            f"CARGO_TARGET_{key.upper()}_LINKER": str(clang),
            f"CC_{key}": str(clang),
            f"CXX_{key}": str(clangxx),
            f"AR_{key}": str(ar),
        }
    )
    export_for_closure(env, "ANDROID_NDK_HOME", ndk)
    add_link_flag(env, "-Wl,--no-undefined,-z,max-page-size=16384,--enable-new-dtags,-rpath,$ORIGIN")
    return env


def host_environment(env, target):
    if target == WINDOWS:
        return windows_environment(env)
    if target in MACOS:
        if target == "x86_64-apple-darwin" and not shutil.which("nasm", path=env["PATH"]):
            if env.get("RUNNER_ENVIRONMENT") == "github-hosted":
                subprocess.run(["brew", "install", "nasm"], env=env, check=True)
        require_tools(env, "xcrun", "cmake", "git", "make", "ninja", "pkg-config")
        if target == "x86_64-apple-darwin":
            require_tools(env, "nasm")
        env["SDKROOT"] = command_output(env, "xcrun", "--sdk", "macosx", "--show-sdk-path")
        env["MACOSX_DEPLOYMENT_TARGET"] = "13.0"
        export_for_closure(env, "SDKROOT", env["SDKROOT"])
        export_for_closure(env, "MACOSX_DEPLOYMENT_TARGET", env["MACOSX_DEPLOYMENT_TARGET"])
        return env

    packages = ["build-essential", "clang", "libclang-dev", "ninja-build", "pkg-config", "cmake"]
    if target == LINUX:
        packages += ["libasound2-dev", "patchelf"]
    if target.startswith("x86_64-"):
        packages.append("nasm")
    if env.get("RUNNER_ENVIRONMENT") == "github-hosted":
        subprocess.run(["sudo", "apt-get", "update"], env=env, check=True)
        subprocess.run(["sudo", "apt-get", "install", "-y", *packages], env=env, check=True)
    require_tools(env, "cc", "c++", "clang", "cmake", "git", "make", "ninja", "pkg-config")
    if target.startswith("x86_64-"):
        require_tools(env, "nasm")
    if target == LINUX:
        require_tools(env, "nm", "patchelf")
        add_link_flag(env, "-Wl,-rpath,$ORIGIN")
        return env
    return android_environment(env, target)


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
    host = command_output(env, "rustc", "--print", "host-tuple")
    expected = LINUX if target in ANDROID else target
    if host != expected:
        parser.error(f"{target} requires a {expected} runner, found {host}")

    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    env = host_environment(env, target)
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
