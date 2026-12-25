#!/usr/bin/env python3
"""LUCA dynamic parity oracle harness.

All original-game runs use isolated copies below LUCA_ORACLE_ROOT and
per-run profile directories. The repository contains no game paths, titles,
text, screenshots, or sample bytes.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

try:
    import trace_compare
except ImportError:  # pragma: no cover - script-dir import fallback
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import trace_compare


HERE = Path(__file__).resolve().parent
CORE_REPO = HERE.parents[1]
WORKSPACE_ROOT = CORE_REPO.parent
AGENT_PATH = HERE / "frida_agent.js"
DEFAULT_CORE_STEM = "shinki_emu_core_luca"

if os.name == "nt":
    try:
        import ctypes

        ctypes.windll.shcore.SetProcessDpiAwareness(2)
    except Exception:
        pass


def oracle_root() -> Path:
    configured = os.environ.get("LUCA_ORACLE_ROOT")
    if configured:
        return Path(configured).resolve()
    return (WORKSPACE_ROOT / ".luca-oracle").resolve()


def load_variants(root: Path) -> dict[str, dict[str, Any]]:
    path = root / "variants.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    variants = data.get("variants")
    if not isinstance(variants, dict):
        raise RuntimeError("variants.json has no variants object")
    return variants


def load_scenario(path: Path) -> dict[str, Any]:
    scenario = json.loads(path.read_text(encoding="utf-8"))
    if scenario.get("schema") != "luca.oracle.scenario.v1":
        raise RuntimeError("unsupported scenario schema")
    if not isinstance(scenario.get("steps"), list):
        raise RuntimeError("scenario has no steps list")
    return scenario


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def file_manifest(roots: list[str]) -> dict[str, str]:
    result: dict[str, str] = {}
    for index, raw_root in enumerate(roots):
        root = Path(raw_root)
        if not root.exists():
            result[f"{index}:!missing"] = "missing"
            continue
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames.sort()
            filenames.sort()
            base = Path(dirpath)
            for name in filenames:
                path = base / name
                if path.is_symlink():
                    raise RuntimeError("symlink rejected in source manifest")
                rel = path.relative_to(root).as_posix()
                lower_rel = rel.lower()
                lower_name = name.lower()
                parts = lower_rel.split('/')
                if (
                    any(part in {"savedata", "savedata1"} for part in parts)
                    or lower_name.endswith(".log")
                    or lower_name in {"config.dat", "config2.dat"}
                ):
                    continue
                result[f"{index}:{rel}"] = sha256_file(path)
    return result


def mutable_manifest_key(key: str) -> bool:
    rel = key.split(":", 1)[-1].lower()
    name = rel.rsplit("/", 1)[-1]
    parts = rel.split("/")
    return (
        any(part in {"savedata", "savedata1"} for part in parts)
        or name.endswith(".log")
        or name in {"config.dat", "config2.dat"}
    )


def filter_manifest_entries(entries: dict[str, str]) -> dict[str, str]:
    return {key: value for key, value in entries.items() if not mutable_manifest_key(key)}


def manifest_digest(manifest: dict[str, str]) -> str:
    digest = hashlib.sha256()
    for key in sorted(manifest):
        digest.update(key.encode("utf-8"))
        digest.update(b"\0")
        digest.update(manifest[key].encode("ascii"))
        digest.update(b"\n")
    return digest.hexdigest()


def manifest_path(root: Path, variant: str) -> Path:
    return root / "manifests" / f"{variant}-source.json"


def load_or_compute_manifest(root: Path, variant: str, cfg: dict[str, Any]) -> tuple[dict[str, str], str]:
    path = manifest_path(root, variant)
    if path.is_file():
        cached = json.loads(path.read_text(encoding="utf-8"))
        if (
            isinstance(cached, dict)
            and cached.get("entries")
            and cached.get("roots") == len(cfg["source_manifest_roots"])
        ):
            entries = cached["entries"]
            if isinstance(entries, dict):
                entries = filter_manifest_entries(entries)
                return entries, manifest_digest(entries)
    entries = file_manifest(cfg["source_manifest_roots"])
    digest = manifest_digest(entries)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps(
            {
                "variant": variant,
                "roots": len(cfg["source_manifest_roots"]),
                "entries": entries,
                "digest": digest,
            },
            ensure_ascii=True,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )
    return entries, digest


def manifest_stat_entries(
    roots: list[str],
    known_entries: dict[str, str],
    cache_path: Path,
) -> dict[str, str]:
    cache: dict[str, dict[str, Any]] = {}
    if cache_path.is_file():
        try:
            loaded = json.loads(cache_path.read_text(encoding="utf-8"))
            if isinstance(loaded, dict):
                cache = loaded
        except json.JSONDecodeError:
            cache = {}
    result: dict[str, str] = {}
    for index, raw_root in enumerate(roots):
        root = Path(raw_root)
        if not root.exists():
            result[f"{index}:!missing"] = "missing"
            continue
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames.sort()
            filenames.sort()
            base = Path(dirpath)
            for name in filenames:
                path = base / name
                if path.is_symlink():
                    raise RuntimeError("symlink rejected in source manifest")
                rel = path.relative_to(root).as_posix()
                lower_rel = rel.lower()
                lower_name = name.lower()
                parts = lower_rel.split("/")
                if (
                    any(part in {"savedata", "savedata1"} for part in parts)
                    or lower_name.endswith(".log")
                    or lower_name in {"config.dat", "config2.dat"}
                ):
                    continue
                key = f"{index}:{rel}"
                stat = path.stat()
                metadata = [stat.st_size, stat.st_mtime_ns]
                cached = cache.get(key)
                if (
                    isinstance(cached, dict)
                    and cached.get("metadata") == metadata
                    and isinstance(cached.get("hash"), str)
                ):
                    digest = cached["hash"]
                elif key in known_entries:
                    digest = known_entries[key]
                else:
                    digest = sha256_file(path)
                cache[key] = {"metadata": metadata, "hash": digest}
                result[key] = digest
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    cache_path.write_text(json.dumps(cache, ensure_ascii=True, sort_keys=True) + "\n", encoding="utf-8")
    return result


def verify_source_unchanged(root: Path, variant: str, cfg: dict[str, Any]) -> tuple[str, str]:
    before_path = manifest_path(root, variant)
    if not before_path.is_file():
        before_entries, before_digest = load_or_compute_manifest(root, variant, cfg)
    else:
        cached = json.loads(before_path.read_text(encoding="utf-8"))
        if cached.get("roots") != len(cfg["source_manifest_roots"]):
            before_entries, before_digest = load_or_compute_manifest(root, variant, cfg)
        else:
            before_entries = filter_manifest_entries(cached.get("entries", {}))
            before_digest = manifest_digest(before_entries)
    cache_path = root / "manifests" / f"{variant}-stats.json"
    after_entries = manifest_stat_entries(
        cfg["source_manifest_roots"], before_entries, cache_path
    )
    after_digest = manifest_digest(after_entries)
    if after_entries != before_entries:
        raise RuntimeError(
            f"source tree changed during run for variant {variant}: {before_digest} -> {after_digest}"
        )
    before_path.parent.mkdir(parents=True, exist_ok=True)
    before_path.write_text(
        json.dumps(
            {
                "variant": variant,
                "roots": len(cfg["source_manifest_roots"]),
                "entries": after_entries,
                "digest": after_digest,
            },
            ensure_ascii=True,
            sort_keys=True,
        )
        + "\n",
        encoding="utf-8",
    )
    return before_digest, after_digest


def sync_tree(source: Path, destination: Path, mirror: bool = True) -> None:
    if not source.exists():
        raise RuntimeError(f"copy source does not exist: {source}")
    destination.parent.mkdir(parents=True, exist_ok=True)
    robocopy = shutil.which("robocopy")
    if robocopy:
        arguments = [
            robocopy,
            str(source),
            str(destination),
            "/MIR" if mirror else "/E",
            "/COPY:DAT",
            "/DCOPY:DAT",
            "/R:1",
            "/W:1",
            "/NFL",
            "/NDL",
            "/NJH",
            "/NJS",
            "/NP",
        ]
        completed = subprocess.run(
            arguments,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        if completed.returncode >= 8:
            raise RuntimeError(
                f"robocopy failed ({completed.returncode}): {completed.stdout[-500:]} {completed.stderr[-500:]}"
            )
        return
    if mirror and destination.exists():
        shutil.rmtree(destination)
    shutil.copytree(source, destination, dirs_exist_ok=True)


def prepare_original_work(root: Path, variant: str, cfg: dict[str, Any]) -> Path:
    work = root / "work" / variant
    for directory in ["profile", "saves"]:
        (work / directory).mkdir(parents=True, exist_ok=True)
    for sub in cfg.get("profile_subdirs", []):
        sync_tree(Path(sub["source"]), work / "profile" / Path(sub["target_rel"]), mirror=True)
    for save_dir in cfg.get("save_dirs", []):
        sync_tree(Path(save_dir["path"]), work / "saves" / Path(save_dir["target_rel"]), mirror=True)
    return work


def core_seed_rel(target_rel: str) -> Path:
    parts = Path(target_rel).parts
    lower = [part.lower() for part in parts]
    if len(parts) >= 3 and lower[0] == "appdata" and lower[1] == "roaming":
        return Path("APPDATA", *parts[2:])
    if len(parts) >= 3 and lower[0] == "appdata" and lower[1] == "local":
        return Path("LOCALAPPDATA", *parts[2:])
    return Path(target_rel)


def prepare_core_work(root: Path, variant: str, cfg: dict[str, Any]) -> Path:
    work = root / "work" / variant
    work.mkdir(parents=True, exist_ok=True)
    seed = work / "profile-seed"
    if seed.exists():
        shutil.rmtree(seed)
    seed.mkdir(parents=True)
    for sub in cfg.get("profile_subdirs", []):
        source = Path(sub["source"])
        if source.is_dir():
            sync_tree(source, seed / core_seed_rel(sub["target_rel"]), mirror=True)
    for save_dir in cfg.get("save_dirs", []):
        source = Path(save_dir["path"])
        if source.is_dir():
            sync_tree(source, seed / core_seed_rel(save_dir["target_rel"]), mirror=True)
    return work


class TraceWriter:
    def __init__(self, path: Path):
        path.parent.mkdir(parents=True, exist_ok=True)
        self.path = path
        self.handle = path.open("w", encoding="utf-8")
        self.lock = threading.Lock()
        self.sequence = 0
        self.started = time.monotonic()

    def emit(
        self,
        kind: str,
        hook: str | None = None,
        checkpoint: str | None = None,
        fields: dict[str, Any] | None = None,
        call_id: int | None = None,
        thread_id: int | None = None,
        call_depth: int | None = None,
    ) -> dict[str, Any]:
        with self.lock:
            self.sequence += 1
            record = {
                "seq": self.sequence,
                "ms": int((time.monotonic() - self.started) * 1000),
                "kind": str(kind),
                "hook": hook,
                "call_id": call_id,
                "checkpoint": checkpoint,
                "fields": fields if isinstance(fields, dict) else {},
                "data_ref": None,
            }
            if thread_id is not None:
                record["thread_id"] = int(thread_id)
            if call_depth is not None:
                record["call_depth"] = int(call_depth)
            self.handle.write(json.dumps(record, ensure_ascii=True, sort_keys=True) + "\n")
            self.handle.flush()
            return record

    def close(self) -> None:
        with self.lock:
            try:
                self.handle.close()
            except OSError:
                pass


def resolve_headless(explicit: str | None) -> Path:
    if explicit:
        path = Path(explicit).resolve()
        if path.is_file():
            return path
        raise RuntimeError(f"headless executable not found: {path}")
    candidates = [
        WORKSPACE_ROOT / "ShinkiEMU" / "target" / "release" / "shinki-emu-headless.exe",
        WORKSPACE_ROOT / "ShinkiEMU" / "target" / "debug" / "shinki-emu-headless.exe",
    ]
    for path in candidates:
        if path.is_file():
            return path
    raise RuntimeError("shinki-emu-headless executable not found; pass --headless")


def resolve_core_dir(explicit: str | None) -> Path:
    if explicit:
        path = Path(explicit).resolve()
        if not path.exists():
            raise RuntimeError(f"core directory not found: {path}")
        return path
    appdata = os.environ.get("APPDATA")
    if not appdata:
        raise RuntimeError("APPDATA is unavailable; pass --core-dir")
    path = Path(appdata) / "Shinkirou" / "ShinkiEMU" / "data" / "cores" / DEFAULT_CORE_STEM
    if not path.exists():
        raise RuntimeError(f"installed core package not found: {path}")
    return path


def fresh_output(path: Path) -> Path:
    output = path.resolve()
    if output.exists():
        shutil.rmtree(output)
    output.mkdir(parents=True, exist_ok=True)
    return output


def find_profile(root: Path, cfg: dict[str, Any]) -> dict[str, Any]:
    path = root / "profiles" / f"{cfg['exe_sha256']}.json"
    if path.is_file():
        value = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(value, dict):
            return value
    return {}


def build_agent_profile(root: Path, variant: str, cfg: dict[str, Any], extra: dict[str, Any]) -> dict[str, Any]:
    work = root / "work" / variant
    profile_dir = work / "profile"
    for relative in ["AppData/Roaming", "AppData/Local", "Temp"]:
        (profile_dir / relative).mkdir(parents=True, exist_ok=True)
    real_profile = os.environ.get("USERPROFILE")
    real_appdata = os.environ.get("APPDATA")
    real_local = os.environ.get("LOCALAPPDATA")
    real_temp = os.environ.get("TEMP") or os.environ.get("TMP")
    env_redirects: dict[str, str] = {
        "APPDATA": str(profile_dir / "AppData" / "Roaming"),
        "LOCALAPPDATA": str(profile_dir / "AppData" / "Local"),
        "USERPROFILE": str(profile_dir),
        "TEMP": str(profile_dir / "Temp"),
        "TMP": str(profile_dir / "Temp"),
        "HOME": str(profile_dir),
    }
    redirects: list[dict[str, str]] = []
    for source, target in [
        (real_profile, str(profile_dir)),
        (real_appdata, str(profile_dir / "AppData" / "Roaming")),
        (real_local, str(profile_dir / "AppData" / "Local")),
        (real_temp, str(profile_dir / "Temp")),
    ]:
        if source and target:
            redirects.append({"from": str(Path(source)), "to": target})
    redirects.sort(key=lambda item: len(item["from"]), reverse=True)
    source_roots = list(cfg.get("source_manifest_roots", []))
    for save_dir in cfg.get("save_dirs", []):
        source_roots.append(str(save_dir.get("path", "")))
    payload = dict(extra)
    payload.setdefault("functions", {})
    payload.update(
        {
            "exe_sha256": cfg["exe_sha256"],
            "module_name": cfg["executable"],
            "env_redirects": env_redirects,
            "path_redirects": redirects,
            "source_roots": [item for item in source_roots if item],
        }
    )
    return payload


def format_trace_message(message: dict[str, Any], writer: TraceWriter) -> None:
    if message.get("type") == "error":
        writer.emit(
            "error",
            hook="frida",
            fields={"description": str(message.get("description", ""))[:200]},
        )
        return
    if message.get("type") != "send":
        return
    payload = message.get("payload")
    if not isinstance(payload, dict):
        return
    if payload.get("type") == "trace":
        inner = payload.get("payload")
        if isinstance(inner, dict):
            writer.emit(
                str(inner.get("kind", "state")),
                hook=inner.get("hook"),
                checkpoint=inner.get("checkpoint"),
                fields=inner.get("fields"),
                call_id=inner.get("call_id"),
                thread_id=inner.get("thread_id"),
                call_depth=inner.get("call_depth"),
            )
        else:
            writer.emit(
                str(payload.get("kind", "state")),
                hook=payload.get("hook"),
                checkpoint=payload.get("checkpoint"),
                fields=payload.get("fields"),
                call_id=payload.get("call_id"),
                thread_id=payload.get("thread_id"),
                call_depth=payload.get("call_depth"),
            )
    else:
        writer.emit(
            str(payload.get("kind", "state")),
            hook=payload.get("hook"),
            checkpoint=payload.get("checkpoint"),
            fields=payload.get("fields"),
        )


def find_window(pid: int, timeout_ms: int) -> tuple[int, int, int]:
    import win32gui
    import win32process

    deadline = time.time() + timeout_ms / 1000.0
    while time.time() < deadline:
        found: list[tuple[int, int, int]] = []

        def callback(hwnd: int, _: Any) -> None:
            if not win32gui.IsWindowVisible(hwnd):
                return
            _, owner = win32process.GetWindowThreadProcessId(hwnd)
            if owner != pid:
                return
            left, top, right, bottom = win32gui.GetClientRect(hwnd)
            width = right - left
            height = bottom - top
            if width >= 64 and height >= 64:
                found.append((width * height, hwnd, width, height))

        try:
            win32gui.EnumWindows(callback, None)
        except Exception:
            pass
        if found:
            found.sort(reverse=True)
            _, hwnd, width, height = found[0]
            return hwnd, width, height
        time.sleep(0.2)
    raise TimeoutError("original window did not appear")


def foreground_window(hwnd: int) -> None:
    import win32con
    import win32gui

    try:
        if win32gui.IsIconic(hwnd):
            win32gui.ShowWindow(hwnd, win32con.SW_RESTORE)
        flags = (
            win32con.SWP_NOMOVE
            | win32con.SWP_NOSIZE
            | win32con.SWP_SHOWWINDOW
        )
        win32gui.SetWindowPos(
            hwnd,
            win32con.HWND_TOPMOST,
            0,
            0,
            0,
            0,
            flags,
        )
        win32gui.SetForegroundWindow(hwnd)
        win32gui.BringWindowToTop(hwnd)
    except Exception:
        pass


def grab_client(hwnd: int):
    import mss
    import win32gui
    from PIL import Image

    left, top, right, bottom = win32gui.GetClientRect(hwnd)
    width = max(1, right - left)
    height = max(1, bottom - top)
    origin_x, origin_y = win32gui.ClientToScreen(hwnd, (0, 0))
    with mss.mss() as screen:
        shot = screen.grab(
            {"left": origin_x, "top": origin_y, "width": width, "height": height}
        )
    image = Image.frombytes("RGB", (width, height), shot.rgb)
    return image, image.convert("RGBA")


def grab_printwindow(hwnd: int):
    import ctypes
    import win32gui
    import win32ui
    from PIL import Image

    left, top, right, bottom = win32gui.GetClientRect(hwnd)
    width = max(1, right - left)
    height = max(1, bottom - top)
    hwnd_dc = win32gui.GetWindowDC(hwnd)
    mfc_dc = win32ui.CreateDCFromHandle(hwnd_dc)
    save_dc = mfc_dc.CreateCompatibleDC()
    bitmap = win32ui.CreateBitmap()
    bitmap.CreateCompatibleBitmap(mfc_dc, width, height)
    save_dc.SelectObject(bitmap)
    ctypes.windll.user32.PrintWindow(hwnd, save_dc.GetSafeHdc(), 2)
    bits = bitmap.GetBitmapBits(True)
    image = Image.frombuffer("RGB", (width, height), bits, "raw", "BGRX", 0, 1)
    win32gui.DeleteObject(bitmap.GetHandle())
    save_dc.DeleteDC()
    mfc_dc.DeleteDC()
    win32gui.ReleaseDC(hwnd, hwnd_dc)
    return image, image.convert("RGBA")


def image_nonblank(rgba) -> bool:
    try:
        return rgba.getbbox() is not None and rgba.getextrema()[0][1] > 4
    except Exception:
        return False


def capture_raw(hwnd: int):
    image, rgba = grab_client(hwnd)
    if not image_nonblank(rgba):
        try:
            fallback_image, fallback_rgba = grab_printwindow(hwnd)
            if image_nonblank(fallback_rgba):
                return fallback_image, fallback_rgba
        except Exception:
            pass
    return image, rgba


def dismiss_process_dialogs(hwnd: int) -> int:
    try:
        import win32gui
        import win32process
        _, pid = win32process.GetWindowThreadProcessId(hwnd)
    except Exception:
        return 0
    if not pid:
        return 0
    clicked = []

    def callback(dialog: int, _: Any) -> None:
        try:
            if not win32gui.IsWindowVisible(dialog):
                return
            _, owner = win32process.GetWindowThreadProcessId(dialog)
            if owner != pid or win32gui.GetClassName(dialog) != "#32770":
                return
            buttons: list[int] = []
            win32gui.EnumChildWindows(
                dialog,
                lambda child, _: buttons.append(child)
                if win32gui.GetClassName(child) == "Button"
                else None,
                None,
            )
            if buttons:
                win32gui.SendMessage(buttons[0], 0x00F5, 0, 0)
                clicked.append(dialog)
        except Exception:
            pass

    try:
        win32gui.EnumWindows(callback, None)
    except Exception:
        pass
    return len(clicked)


def wait_stable(hwnd: int, stable_ms: int, timeout_ms: int):
    deadline = time.time() + timeout_ms / 1000.0
    last_bytes: bytes | None = None
    stable_since: float | None = None
    latest_image = None
    latest_rgba = None
    while time.time() < deadline:
        foreground_window(hwnd)
        dismiss_process_dialogs(hwnd)
        image, rgba = capture_raw(hwnd)
        current = rgba.tobytes()
        if not image_nonblank(rgba):
            last_bytes = None
            stable_since = None
            time.sleep(0.1)
            continue
        latest_image, latest_rgba = image, rgba
        if last_bytes == current:
            if stable_since is None:
                stable_since = time.time()
            if (time.time() - stable_since) * 1000.0 >= stable_ms:
                return image, rgba
        else:
            last_bytes = current
            stable_since = None
        time.sleep(0.1)
    if latest_image is not None:
        return latest_image, latest_rgba
    raise TimeoutError("original screen did not become stable")


def wait_fixed(hwnd: int, delay_ms: int):
    deadline = time.time() + delay_ms / 1000.0
    latest_image = None
    latest_rgba = None
    while True:
        foreground_window(hwnd)
        dismiss_process_dialogs(hwnd)
        latest_image, latest_rgba = capture_raw(hwnd)
        remaining = deadline - time.time()
        if remaining <= 0:
            return latest_image, latest_rgba
        time.sleep(min(0.1, remaining))


def scenario_steps(scenario: dict[str, Any], variant: str) -> list[dict[str, Any]]:
    per_variant = scenario.get("steps_by_variant")
    if isinstance(per_variant, dict) and variant in per_variant:
        return list(per_variant[variant])
    return list(scenario["steps"])


def save_original_capture(image, rgba, output: Path, capture_id: str, sample: int, writer: TraceWriter) -> dict[str, Any]:
    path = output / f"{capture_id}.png"
    image.save(path, format="PNG")
    canonical = rgba.tobytes()
    pixel_hash = "sha256:" + sha256_bytes(canonical)
    png_hash = "sha256:" + sha256_file(path)
    sidecar = {
        "id": capture_id,
        "sample": sample,
        "path": path.name,
        "width": image.width,
        "height": image.height,
        "pixel_hash": pixel_hash,
        "png_hash": png_hash,
    }
    (output / f"{capture_id}.json").write_text(
        json.dumps(sidecar, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )
    writer.emit(
        "checkpoint",
        checkpoint=capture_id,
        fields={"pixel_hash": pixel_hash, "width": image.width, "height": image.height},
    )
    return sidecar


KEYS = {
    "Escape": 0x1B,
    "Enter": 0x0D,
    "Space": 0x20,
    "Tab": 0x09,
    "Backspace": 0x08,
    "ArrowLeft": 0x25,
    "ArrowUp": 0x26,
    "ArrowRight": 0x27,
    "ArrowDown": 0x28,
    "KeyA": 0x41,
    "KeyS": 0x53,
    "KeyW": 0x57,
    "KeyD": 0x44,
}


def send_key(hwnd: int, name: str) -> None:
    import win32api
    import win32con

    foreground_window(hwnd)
    vk = KEYS.get(name)
    if vk is None:
        raise RuntimeError(f"unsupported scenario key: {name}")
    scan = win32api.MapVirtualKey(vk, 0)
    win32api.keybd_event(vk, scan, 0, 0)
    time.sleep(0.06)
    win32api.keybd_event(vk, scan, win32con.KEYEVENTF_KEYUP, 0)
    time.sleep(0.08)


def click_pointer(hwnd: int, point: list[int], viewport: list[int], button: str = "primary") -> None:
    import win32api
    import win32con
    import win32gui

    foreground_window(hwnd)
    left, top, right, bottom = win32gui.GetClientRect(hwnd)
    client_x, client_y = win32gui.ClientToScreen(hwnd, (0, 0))
    width = max(1, right - left)
    height = max(1, bottom - top)
    viewport_w = max(1, int(viewport[0]))
    viewport_h = max(1, int(viewport[1]))
    x = client_x + int(round(float(point[0]) * width / viewport_w))
    y = client_y + int(round(float(point[1]) * height / viewport_h))
    win32api.SetCursorPos((x, y))
    time.sleep(0.05)
    down = win32con.MOUSEEVENTF_LEFTDOWN if button == "primary" else win32con.MOUSEEVENTF_RIGHTDOWN
    up = win32con.MOUSEEVENTF_LEFTUP if button == "primary" else win32con.MOUSEEVENTF_RIGHTUP
    win32api.mouse_event(down, 0, 0, 0, 0)
    time.sleep(0.05)
    win32api.mouse_event(up, 0, 0, 0, 0)
    time.sleep(0.08)


def launch_original(exe: Path, game_dir: Path, profile_payload: dict[str, Any], writer: TraceWriter):
    import frida

    device = frida.get_local_device()
    env = dict(os.environ)
    env.update(profile_payload.get("env_redirects", {}))
    pid = device.spawn(str(exe), env=env, cwd=str(game_dir), stdio="inherit")
    session = device.attach(pid)
    source = AGENT_PATH.read_text(encoding="utf-8")
    script = session.create_script(source)
    agent_errors: list[str] = []

    def on_message(message, _data):
        if message.get("type") == "error":
            agent_errors.append(str(message.get("description", "frida error")))
        format_trace_message(message, writer)

    script.on("message", on_message)
    script.load()
    try:
        script.exports_sync.init(profile_payload)
    except Exception as error:
        try:
            script.post({"type": "init", "payload": profile_payload})
        except Exception:
            agent_errors.append(str(error))
    device.resume(pid)
    return {"device": device, "session": session, "script": script, "pid": pid, "errors": agent_errors}


def terminate_process(application: dict[str, Any] | None, hwnd: int | None) -> None:
    import psutil

    pid = application.get("pid") if application else None
    if hwnd:
        try:
            import win32con
            import win32gui

            win32gui.PostMessage(hwnd, win32con.WM_CLOSE, 0, 0)
        except Exception:
            pass
    deadline = time.time() + 3.0
    while pid and time.time() < deadline:
        if not psutil.pid_exists(pid):
            break
        time.sleep(0.1)
    if pid and psutil.pid_exists(pid):
        subprocess.run(
            ["taskkill", "/PID", str(pid), "/T", "/F"],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    if application:
        try:
            application["device"].kill(pid) if hasattr(application["device"], "kill") else None
        except Exception:
            pass
        try:
            application["session"].detach()
        except Exception:
            pass


def capture_original(args: argparse.Namespace) -> dict[str, Any]:
    root = oracle_root()
    variants = load_variants(root)
    cfg = variants[args.variant]
    scenario = load_scenario(Path(args.scenario))
    output = fresh_output(Path(args.out))
    prepare_original_work(root, args.variant, cfg)
    if getattr(args, "profile_seed", None):
        seed = Path(args.profile_seed).resolve()
        if not seed.is_dir():
            raise RuntimeError(f"profile seed directory not found: {seed}")
        shutil.copytree(seed, root / "work" / args.variant / "profile", dirs_exist_ok=True)
    if getattr(args, "game_seed", None):
        seed = Path(args.game_seed).resolve()
        if not seed.is_dir():
            raise RuntimeError(f"game seed directory not found: {seed}")
        game_dir = seed
    else:
        game_dir = Path(cfg["source_game_root"]).resolve()
    _, before_digest = load_or_compute_manifest(root, args.variant, cfg)
    writer = TraceWriter(output / "original-trace.jsonl")
    started = time.time()
    application = None
    hwnd = None
    captures: list[dict[str, Any]] = []
    status = "ok"
    error_message = None
    try:
        extra = find_profile(root, cfg)
        if args.profile:
            extra = json.loads(Path(args.profile).read_text(encoding="utf-8"))
        payload = build_agent_profile(root, args.variant, cfg, extra)
        exe = game_dir / cfg["executable"]
        application = launch_original(exe, game_dir, payload, writer)
        hwnd, width, height = find_window(application["pid"], 30000)
        writer.emit(
            "session_start",
            hook="harness",
            fields={
                "variant": args.variant,
                "exe_sha256": cfg["exe_sha256"],
                "client_width": width,
                "client_height": height,
                "scenario_id": scenario["id"],
            },
        )
        viewport = scenario.get("viewport") or cfg.get("viewport") or [1920, 1080]
        sample = 0
        latest_image = None
        latest_rgba = None
        for step in scenario_steps(scenario, args.variant):
            acted = False
            wait = step.get("wait")
            if isinstance(wait, dict):
                latest_image, latest_rgba = wait_stable(
                    hwnd,
                    int(wait.get("stable_ms", 500)),
                    int(wait.get("timeout_ms", 30000)),
                )
            delay_ms = step.get("delay_ms")
            if isinstance(delay_ms, (int, float)) and delay_ms > 0:
                latest_image, latest_rgba = wait_fixed(hwnd, int(delay_ms))
            if "key" in step:
                send_key(hwnd, str(step["key"]))
                acted = True
            if "pointer" in step:
                click_pointer(
                    hwnd,
                    list(step["pointer"]),
                    viewport,
                    str(step.get("button", "primary")),
                )
                acted = True
            if step.get("capture"):
                if acted or latest_image is None:
                    latest_image, latest_rgba = wait_stable(hwnd, 200, 5000)
                sample += 1
                captures.append(
                    save_original_capture(
                        latest_image,
                        latest_rgba,
                        output,
                        str(step["id"]),
                        sample,
                        writer,
                    )
                )
        status = "ok"
    except Exception as error:
        status = "failed"
        error_message = str(error)
        writer.emit("error", hook="harness", fields={"description": error_message[:200]})
    finally:
        terminate_process(application, hwnd)
        writer.close()
    try:
        _, after_digest = verify_source_unchanged(root, args.variant, cfg)
    except Exception as error:
        status = "failed"
        error_message = (error_message or "") + str(error)
        after_digest = ""
    report = {
        "schema": "luca.oracle.original_run.v1",
        "status": status,
        "variant": args.variant,
        "exe_sha256": cfg["exe_sha256"],
        "scenario_id": scenario["id"],
        "source_manifest_before": before_digest,
        "source_manifest_after": after_digest,
        "captures": captures,
        "trace": "original-trace.jsonl",
        "trace_sha256": "sha256:" + sha256_file(output / "original-trace.jsonl") if (output / "original-trace.jsonl").is_file() else None,
        "started": started,
        "ended": time.time(),
        "error": error_message,
    }
    (output / "run.json").write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if status != "ok":
        (output / "failure.json").write_text(json.dumps({"error": error_message}, indent=2) + "\n", encoding="utf-8")
        raise RuntimeError(error_message or "original capture failed")
    return report


def scenario_to_core_script(scenario: dict[str, Any], cfg: dict[str, Any], variant: str | None = None) -> tuple[list[dict[str, Any]], int, list[str]]:
    viewport = scenario.get("viewport") or cfg.get("viewport") or [1920, 1080]
    width = max(1, int(viewport[0]))
    height = max(1, int(viewport[1]))
    messages: list[dict[str, Any]] = []
    sequence = 0
    tick = 0
    captures: list[str] = []

    def emit(event: dict[str, Any], at: int | None = None) -> None:
        nonlocal sequence
        sequence += 1
        messages.append(
            {
                "schema": "roukaku.user_input_sequence.v1",
                "session": "game",
                "sequence": sequence,
                "tick": tick if at is None else at,
                "event": event,
            }
        )

    steps = scenario_steps(scenario, variant) if variant else list(scenario["steps"])
    for index, step in enumerate(steps):
        wait = step.get("wait")
        if isinstance(wait, dict):
            stable_ms = int(wait.get("stable_ms", 500))
            if index == 0:
                stable_ms = max(stable_ms, 2000)
            ticks = max(1, int(math.ceil(stable_ms * 60.0 / 1000.0)))
            emit({"type": "advance_ticks", "count": ticks})
            tick += ticks
        delay_ms = step.get("delay_ms")
        if isinstance(delay_ms, (int, float)) and delay_ms > 0:
            ticks = max(1, int(math.ceil(float(delay_ms) * 60.0 / 1000.0)))
            emit({"type": "advance_ticks", "count": ticks})
            tick += ticks
        if "key" in step:
            name = str(step["key"])
            emit(
                {
                    "type": "keyboard",
                    "physical_key": name,
                    "logical_key": name,
                    "state": "pressed",
                    "repeat": False,
                },
                tick,
            )
            emit(
                {
                    "type": "keyboard",
                    "physical_key": name,
                    "logical_key": name,
                    "state": "released",
                    "repeat": False,
                },
                tick + 1,
            )
            tick += 2
        if "pointer" in step:
            point = step["pointer"]
            nx = max(0, min(65535, int(round(float(point[0]) * 65535.0 / max(1, width - 1)))))
            ny = max(0, min(65535, int(round(float(point[1]) * 65535.0 / max(1, height - 1)))))
            button = str(step.get("button", "primary"))
            emit({"type": "pointer_move", "x": nx, "y": ny}, tick)
            emit(
                {"type": "pointer_button", "button": button, "state": "pressed"},
                tick,
            )
            emit(
                {"type": "pointer_button", "button": button, "state": "released"},
                tick + 1,
            )
            tick += 2
        if step.get("capture"):
            capture_id = str(step["id"])
            captures.append(capture_id)
            emit({"type": "checkpoint", "id": capture_id}, tick)
    total = max(60, tick + 30)
    return messages, total, captures


def append_core_checkpoints(output: Path, capture_ids: list[str]) -> None:
    path = output / "core-trace.jsonl"
    if not path.is_file():
        return
    lines = [line for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]
    records: list[dict[str, Any]] = []
    for line in lines:
        try:
            value = json.loads(line)
            if isinstance(value, dict):
                records.append(value)
        except json.JSONDecodeError:
            pass
    next_seq = max((int(record.get("seq", 0)) for record in records), default=0) + 1
    next_ms = max((int(record.get("ms", 0)) for record in records), default=0) + 1
    with path.open("a", encoding="utf-8") as handle:
        for capture_id in capture_ids:
            sidecar_path = output / f"{capture_id}.json"
            if not sidecar_path.is_file():
                continue
            sidecar = json.loads(sidecar_path.read_text(encoding="utf-8"))
            record = {
                "seq": next_seq,
                "ms": next_ms,
                "kind": "checkpoint",
                "hook": None,
                "call_id": None,
                "checkpoint": capture_id,
                "fields": {
                    "pixel_hash": sidecar.get("pixel_hash"),
                    "width": sidecar.get("width"),
                    "height": sidecar.get("height"),
                    "sample": sidecar.get("sample"),
                },
                "data_ref": None,
            }
            handle.write(json.dumps(record, ensure_ascii=True, sort_keys=True) + "\n")
            next_seq += 1
            next_ms += 1


def capture_core(args: argparse.Namespace) -> dict[str, Any]:
    root = oracle_root()
    variants = load_variants(root)
    cfg = variants[args.variant]
    scenario = load_scenario(Path(args.scenario))
    output = fresh_output(Path(args.out))
    headless = resolve_headless(args.headless)
    core_dir = resolve_core_dir(args.core_dir)
    core_work = prepare_core_work(root, args.variant, cfg)
    if getattr(args, "game_seed", None):
        seed = Path(args.game_seed).resolve()
        if not seed.is_dir():
            raise RuntimeError(f"game seed directory not found: {seed}")
        core_game_dir = seed
    else:
        core_game_dir = Path(cfg["source_game_root"]).resolve()
    _, before_digest = load_or_compute_manifest(root, args.variant, cfg)
    messages, total_ticks, capture_ids = scenario_to_core_script(scenario, cfg, args.variant)
    script_path = output / "core-script.json"
    script_path.write_text(json.dumps(messages, indent=2) + "\n", encoding="utf-8")
    trace_path = output / "core-trace.jsonl"
    if trace_path.exists():
        trace_path.unlink()
    environment = dict(os.environ)
    environment["SHINKI_LUCA_TRACE_PATH"] = str(trace_path)
    environment["SHINKI_HEADLESS_DIRECT_GAME"] = "1"
    environment["SHINKI_LUCA_FRAME_CLOCK"] = "1"
    environment["SHINKI_HEADLESS_PROFILE_SEED"] = str(core_work / "profile-seed")
    model_profile = root / "profiles" / f"{cfg['exe_sha256']}.json"
    if model_profile.is_file():
        environment["SHINKI_LUCA_MODEL_PROFILE"] = str(model_profile)
    viewport = scenario.get("viewport") or cfg.get("viewport") or [1920, 1080]
    command = [
        str(headless),
        "run",
        "--core",
        str(core_dir),
        "--game-dir",
        str(core_game_dir),
        "--frames",
        str(total_ticks),
        "--script",
        str(script_path),
        "--output",
        str(output),
        "--core-render-extent",
        f"{max(1, int(viewport[0]))}x{max(1, int(viewport[1]))}",
        "--audio-device",
        "nullaudiodevice",
    ]
    started = time.time()
    completed = subprocess.run(
        command,
        env=environment,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=900,
    )
    (output / "headless-stdout.txt").write_text(completed.stdout, encoding="utf-8")
    (output / "headless-stderr.txt").write_text(completed.stderr, encoding="utf-8")
    if completed.returncode != 0:
        failure = {
            "schema": "luca.oracle.core_run.v1",
            "status": "failed",
            "variant": args.variant,
            "scenario_id": scenario["id"],
            "exit_code": completed.returncode,
            "stderr_tail": completed.stderr[-1000:],
        }
        (output / "failure.json").write_text(json.dumps(failure, indent=2) + "\n", encoding="utf-8")
        raise RuntimeError(f"headless failed with exit {completed.returncode}: {completed.stderr[-500:]}")
    append_core_checkpoints(output, capture_ids)
    if not trace_path.is_file() or trace_path.stat().st_size == 0:
        raise RuntimeError("core trace was not produced (SHINKI_LUCA_TRACE_PATH not inherited?)")
    run_path = output / "run.json"
    run_report: dict[str, Any] = {}
    if run_path.is_file():
        loaded = json.loads(run_path.read_text(encoding="utf-8"))
        if isinstance(loaded, dict):
            run_report = loaded
    _, after_digest = verify_source_unchanged(root, args.variant, cfg)
    run_report.update(
        {
            "schema": "luca.oracle.core_run.v1",
            "status": "ok",
            "variant": args.variant,
            "exe_sha256": cfg["exe_sha256"],
            "scenario_id": scenario["id"],
            "source_manifest_before": before_digest,
            "source_manifest_after": after_digest,
            "trace": "core-trace.jsonl",
            "trace_sha256": "sha256:" + sha256_file(trace_path),
            "started": started,
            "ended": time.time(),
        }
    )
    run_path.write_text(json.dumps(run_report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return run_report


def compare_images(original_dir: Path, core_dir: Path, max_delta: int, ratio_limit: float) -> list[dict[str, Any]]:
    import numpy as np
    from PIL import Image

    results: list[dict[str, Any]] = []
    original_names = sorted(
        path.name for path in original_dir.glob("*.png") if not path.name.startswith("frame-")
    )
    for name in original_names:
        capture_id = name[:-4]
        core_path = core_dir / name
        entry: dict[str, Any] = {"id": capture_id, "original_present": True, "core_present": core_path.is_file()}
        if core_path.is_file():
            first = Image.open(original_dir / name).convert("RGBA")
            second = Image.open(core_path).convert("RGBA")
            entry["original_size"] = [first.width, first.height]
            entry["core_size"] = [second.width, second.height]
            if first.size == second.size:
                left = np.asarray(first, dtype=np.int16)
                right = np.asarray(second, dtype=np.int16)
                diff = np.abs(left - right)
                max_channel = int(diff.max()) if diff.size else 0
                changed = float((diff.max(axis=2) > max_delta).mean()) if diff.size else 0.0
                entry.update(
                    {
                        "max_channel_delta": max_channel,
                        "changed_pixel_ratio": changed,
                        "within_initial_threshold": max_channel <= max_delta and changed <= ratio_limit,
                    }
                )
        results.append(entry)
    return results


def compare(args: argparse.Namespace) -> dict[str, Any]:
    original = Path(args.original).resolve()
    core = Path(args.core).resolve()
    original_trace = trace_compare.find_trace(original, ["original-trace.jsonl", "trace.jsonl", "core-trace.jsonl"])
    core_trace = trace_compare.find_trace(core, ["core-trace.jsonl", "trace.jsonl", "original-trace.jsonl"])
    if original_trace is None:
        raise RuntimeError(f"original trace missing in {original}")
    if core_trace is None:
        raise RuntimeError(f"core trace missing in {core}")
    trace_report = trace_compare.compare_traces(
        trace_compare.read_trace(original_trace), trace_compare.read_trace(core_trace)
    )
    screenshots = compare_images(
        original, core, int(args.max_channel_delta), float(args.changed_pixel_ratio)
    )
    report = {
        "schema": "luca.oracle.compare.v1",
        "original_dir": original.name,
        "core_dir": core.name,
        "trace": trace_report,
        "screenshots": screenshots,
        "thresholds": {
            "max_channel_delta": int(args.max_channel_delta),
            "changed_pixel_ratio": float(args.changed_pixel_ratio),
        },
        # T20.2 is a baseline audit: differences are recorded, not gated.
        "status": "baseline_recorded",
    }
    if args.out:
        target = Path(args.out)
        target.parent.mkdir(parents=True, exist_ok=True)
        if target.is_dir() or not target.suffix:
            target = target / "compare.json"
        target.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    else:
        print(json.dumps(report, indent=2, sort_keys=True))
    return report


def matrix(args: argparse.Namespace) -> dict[str, Any]:
    root = oracle_root()
    variants = load_variants(root)
    scenarios_dir = Path(args.scenarios).resolve()
    scenario_files = sorted(scenarios_dir.glob("*.json"))
    out_root = Path(args.out).resolve()
    out_root.mkdir(parents=True, exist_ok=True)
    variant_names = [item.strip() for item in args.variants.split(",") if item.strip()]
    summary: list[dict[str, Any]] = []
    for variant in variant_names:
        if variant not in variants:
            raise RuntimeError(f"unknown variant: {variant}")
        for scenario_path in scenario_files:
            scenario = load_scenario(scenario_path)
            variants_filter = scenario.get("variants")
            if isinstance(variants_filter, list) and variant not in variants_filter:
                continue
            scenario_id = scenario["id"]
            orig_dir = out_root / f"{variant}-{scenario_id}-original"
            core_dir = out_root / f"{variant}-{scenario_id}-core"
            capture_original(
                argparse.Namespace(
                    variant=variant,
                    scenario=str(scenario_path),
                    out=str(orig_dir),
                    profile=None,
                    profile_seed=None,
                    game_seed=None,
                    ttd=False,
                )
            )
            capture_core(
                argparse.Namespace(
                    variant=variant,
                    scenario=str(scenario_path),
                    out=str(core_dir),
                    core_dir=args.core_dir,
                    headless=args.headless,
                    game_seed=args.game_seed,
                )
            )
            report = compare(
                argparse.Namespace(
                    original=str(orig_dir),
                    core=str(core_dir),
                    out=str(out_root / f"{variant}-{scenario_id}-compare.json"),
                    max_channel_delta=args.max_channel_delta,
                    changed_pixel_ratio=args.changed_pixel_ratio,
                )
            )
            summary.append(
                {
                    "variant": variant,
                    "scenario_id": scenario_id,
                    "report": f"{variant}-{scenario_id}-compare.json",
                    "status": report["status"],
                }
            )
    result = {"schema": "luca.oracle.matrix.v1", "runs": summary}
    (out_root / "matrix.json").write_text(json.dumps(result, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return result


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    original = subparsers.add_parser("capture-original")
    original.add_argument("--variant", required=True)
    original.add_argument("--scenario", required=True)
    original.add_argument("--out", required=True)
    original.add_argument("--profile")
    original.add_argument("--profile-seed")
    original.add_argument("--game-seed")
    original.add_argument("--ttd", action="store_true")

    core = subparsers.add_parser("capture-core")
    core.add_argument("--variant", required=True)
    core.add_argument("--scenario", required=True)
    core.add_argument("--out", required=True)
    core.add_argument("--core-dir")
    core.add_argument("--headless")
    core.add_argument("--game-seed")

    compare_command = subparsers.add_parser("compare")
    compare_command.add_argument("--original", required=True)
    compare_command.add_argument("--core", required=True)
    compare_command.add_argument("--out", required=True)
    compare_command.add_argument("--max-channel-delta", type=int, default=8)
    compare_command.add_argument("--changed-pixel-ratio", type=float, default=0.002)

    matrix_command = subparsers.add_parser("matrix")
    matrix_command.add_argument("--variants", default="A,B")
    matrix_command.add_argument("--scenarios", required=True)
    matrix_command.add_argument("--out", required=True)
    matrix_command.add_argument("--core-dir")
    matrix_command.add_argument("--headless")
    matrix_command.add_argument("--game-seed")
    matrix_command.add_argument("--max-channel-delta", type=int, default=8)
    matrix_command.add_argument("--changed-pixel-ratio", type=float, default=0.002)
    return parser


def main() -> int:
    parser = build_parser()
    args = parser.parse_args()
    if args.command == "capture-original":
        report = capture_original(args)
    elif args.command == "capture-core":
        report = capture_core(args)
    elif args.command == "compare":
        report = compare(args)
    elif args.command == "matrix":
        report = matrix(args)
    else:
        parser.error(f"unknown command: {args.command}")
        return 2
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
