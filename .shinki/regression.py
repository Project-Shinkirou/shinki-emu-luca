#!/usr/bin/env python3
"""Run the LUCA System core regression baseline in one command.

The baseline chains fixture unit tests, the synthetic multi-profile fixture
matrix, the script execution integration test, the ignored asset-gated
reference tests, the deterministic frame capture probe, and a headless session
smoke run through the built core library.

`SHINKI_LUCA_GAME` may point at any reference root. The script discovers the
packages, script packages and metric tables from their contents, matches the
recorded baseline with that data signature under `.shinki/baselines/`, derives
the engine script profile from the executable in the root when none is given,
and checks every recorded value from the matched baseline file.

Headless baselines default to a fixed `headless_pixel_hash`. A baseline may
set `headless_pixel_policy` to `observed` with a `headless_pixel_policy_note`
and `headless_pixel_hash_observed`; its 60-frame pixel hash is then printed as
an observation because real host-clock animation landing drifts on slow
headless runs, while ABI, presented samples, acquired frame bounds, consumed
input messages and the exit code remain strict.
"""

import argparse
import copy
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
LIBRARY = "shinki-emu-core-shinki-emu-luca"
FRAMES = 60
BASELINE_DIR = ROOT / ".shinki" / "baselines"
HEADLESS_ABI = "shinki.emu.native.c.v4"
HEADLESS_MIN_ACQUIRED_FRAMES = FRAMES
HEADLESS_MAX_ACQUIRED_FRAMES = FRAMES * 20
HEADLESS_CONSUMED_INPUT_MESSAGES = 0
HEADLESS_PIXEL_POLICY_FIXED = "fixed"
HEADLESS_PIXEL_POLICY_OBSERVED = "observed"
PRE_COUNTS = {0: 1, 1: 2, 2: 4, 3: 5, 4: 7}
FIXED_WORDS = {0: 0, 1: 1, 2: 2, 3: 2}
MAGICS = (
    b"CZ0\0",
    b"CZ1\0",
    b"CZ2\0",
    b"CZ3\0",
    b"CZ4\0",
    b"OggS",
    b"OGGP",
    b"MVT\0",
    b"RIFF",
)
METRICS_TAIL = 2 * 0x10000 * 2
MAX_SAMPLE_ENTRY = 8 * 1024 * 1024
FIXTURE_MATRIX_SUMMARY = "fixture_matrix_summary profiles=6 digest=55b6656f872d7cae"
PARITY_REQUIRED_FLOWS = (
    "boot",
    "title",
    "menu",
    "start",
    "message",
    "select",
    "backlog",
    "options",
    "save_load",
    "gallery",
    "voice_music",
    "system_menu",
)
PARITY_DIFF_CATEGORY_FIELDS = {
    "oracle_requested_core_not_requested": "not_requested",
    "core_requested_oracle_not_requested": "unexpected",
    "oracle_requested_missing_in_index": "missing_in_index",
    "wrong_variant_or_package": "wrong_variant",
    "fallback_violations": "violations",
}
PARITY_DIFF_ZERO_CATEGORIES = (
    "oracle_requested_missing_in_index",
    "wrong_variant_or_package",
    "fallback_violations",
)
PARITY_DIFF_RESIDUAL_REASONS = {
    "oracle_requested_core_not_requested": (
        "startup log auxiliary requests not opened by the committed flow set; "
        "counted residual accepted by the strict parity baseline"
    ),
    "core_requested_oracle_not_requested": (
        "runtime and UI flows request logical resources outside the startup "
        "log image/preload scope; counted residual accepted by the diff baseline"
    ),
}


def run(command, *, cwd, env=None, capture=False):
    print("+", " ".join(str(part) for part in command), flush=True)
    result = subprocess.run(
        command,
        cwd=cwd,
        env=env,
        text=True,
        encoding="utf-8",
        errors="replace",
        capture_output=capture,
        check=False,
    )
    if result.returncode:
        if capture:
            print(result.stdout, file=sys.stderr)
            print(result.stderr, file=sys.stderr)
        raise RuntimeError(f"command failed with exit code {result.returncode}: {' '.join(str(p) for p in command)}")
    return result


def require_cargo():
    if not shutil.which("cargo"):
        raise RuntimeError("cargo is required on PATH")


def resource_root(game):
    nested = game / "files"
    return nested if nested.is_dir() else game


def open_pak(path):
    data = path.read_bytes()
    if len(data) < 36:
        raise ValueError(f"{path} is shorter than a package header")
    doff, count, ids, block, sub, _r5, _r6, _r7, flags = struct.unpack_from(
        "<9I", data, 0
    )
    low = flags & 7
    if low not in PRE_COUNTS:
        raise ValueError(f"{path} has an unrecorded pre-word count {low}")
    pre_count = PRE_COUNTS[low]
    pre = struct.unpack_from("<" + "I" * pre_count, data, 36)
    names = []
    at = pre[-1]
    for _ in range(count):
        end = data.find(b"\0", at)
        if end < 0:
            raise ValueError(f"{path} name table is unterminated")
        names.append(data[at:end].decode("utf-8", "replace"))
        at = end + 1
    entries = []
    pos = 36 + 4 * pre_count
    for _ in range(count):
        if pos + 8 > len(data):
            raise ValueError(f"{path} entry index is truncated")
        offset, length = struct.unpack_from("<2I", data, pos)
        pos += 8
        entries.append((offset * block, length))
    return data, names, entries


def walk_script(data, offset, length):
    if length <= 0 or offset < 0 or offset + length > len(data):
        return None
    out = []
    at = offset
    end = offset + length
    while at < end:
        if end - at < 4:
            return None
        step = struct.unpack_from("<H", data, at)[0]
        if step < 4 or at + step > end:
            return None
        out.append((at - offset, data[at + 2], data[at + 3], data[at + 4 : at + step]))
        at = (at + step + 1) & ~1
        if at > end:
            return None
    return out if at == end else None


def classify_script_package(data, entries):
    limit = min(64, len(entries))
    sampled = 0
    scripts = 0
    for offset, length in entries[:limit]:
        sampled += 1
        if length == 0 or length > MAX_SAMPLE_ENTRY:
            continue
        head = data[offset : offset + 8]
        if any(head.startswith(magic) for magic in MAGICS):
            continue
        if walk_script(data, offset, length) is not None:
            scripts += 1
            if scripts >= 8:
                break
    return scripts > 0 and scripts * 4 >= sampled


def is_metrics_entry(data, offset, length):
    if length < 8 or offset + 8 > len(data):
        return False
    size, line, base, count = struct.unpack_from("<4H", data, offset)
    return (
        size > 0
        and count > 0
        and length == 8 + 3 * count + METRICS_TAIL
    )


def inspect_reference(game):
    root = resource_root(game)
    package_paths = sorted(
        path
        for path in root.rglob("*")
        if path.is_file() and path.suffix.lower() == ".pak"
    )
    script_packages = []
    metrics_tables = 0
    for path in package_paths:
        try:
            data, _names, entries = open_pak(path)
        except (OSError, ValueError) as error:
            raise RuntimeError(f"cannot open package: {error}") from error
        if classify_script_package(data, entries):
            script_packages.append(path)
        for offset, length in entries:
            if is_metrics_entry(data, offset, length):
                metrics_tables += 1
    movies = sum(
        1
        for path in root.rglob("*")
        if path.is_file() and path.suffix.lower() == ".webm"
    )
    return {
        "root": root,
        "packages": len(package_paths),
        "script_packages": script_packages,
        "script_package_count": len(script_packages),
        "metrics_tables": metrics_tables,
        "movies": movies,
    }


def load_baseline(explicit, info):
    signature = {
        "packages": info["packages"],
        "script_packages": info["script_package_count"],
        "metrics_tables": info["metrics_tables"],
    }
    candidates = (
        [Path(explicit)] if explicit else sorted(BASELINE_DIR.glob("*.json"))
    )
    for path in candidates:
        try:
            document = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            raise RuntimeError(f"cannot read baseline {path}: {error}") from error
        if document.get("signature") == signature:
            return path, document
    raise RuntimeError(
        f"no baseline matches reference signature {signature}; "
        "pass --baseline with a matching JSON file"
    )


def opcode_table_from_exe(path):
    try:
        data = path.read_bytes()
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        nsec = struct.unpack_from("<H", data, pe + 6)[0]
        optsz = struct.unpack_from("<H", data, pe + 20)[0]
        opt = pe + 24
        magic = struct.unpack_from("<H", data, opt)[0]
        if magic == 0x20B:
            image_base = struct.unpack_from("<Q", data, opt + 24)[0]
            pointer = 8
            fmt = "<Q"
        elif magic == 0x10B:
            image_base = struct.unpack_from("<I", data, opt + 28)[0]
            pointer = 4
            fmt = "<I"
        else:
            return None
        sections = []
        sec_at = opt + optsz
        for index in range(nsec):
            entry = data[sec_at + index * 40 : sec_at + (index + 1) * 40]
            if len(entry) < 40:
                return None
            name = entry[:8].rstrip(b"\0").decode("latin1")
            vs, va, rs, rp = struct.unpack_from("<4I", entry, 8)
            sections.append((name, va, vs, rp, rs))

        def va_to_offset(va):
            if va >= image_base:
                va -= image_base
            for _name, va0, vs, rp, rs in sections:
                if va0 <= va < va0 + min(vs, rs):
                    return rp + (va - va0)
            return None

        def cstr(va):
            offset = va_to_offset(va)
            if offset is None or offset >= len(data):
                return None
            end = data.find(b"\0", offset, min(len(data), offset + 64))
            if end < 0:
                return None
            raw = data[offset:end]
            if not raw or any(byte < 0x20 or byte > 0x7E for byte in raw):
                return None
            return raw.decode("ascii")

        best = None
        for name, _va0, _vs, rp, rs in sections:
            if name not in (".rdata", ".data"):
                continue
            at = rp
            end = min(len(data), rp + rs)
            while at + pointer <= end:
                values = []
                cursor = at
                while cursor + pointer <= end:
                    va = struct.unpack_from(fmt, data, cursor)[0]
                    text = cstr(va)
                    if not text:
                        break
                    values.append(text)
                    cursor += pointer
                if len(values) >= 20:
                    if (
                        values[0] == "EQU"
                        and "GOTO" in values
                        and "END" in values
                        and "MESSAGE" in values
                    ):
                        if best is None or len(values) > len(best):
                            best = values
                    at = cursor
                else:
                    at += pointer
        if not best:
            return None
        for tail in ("MANPU", "SCENARIO", "UNKNOWN"):
            if tail not in best:
                best.append(tail)
        return best if len(best) <= 256 else None
    except (OSError, struct.error, IndexError):
        return None


def take_text16(bytes_, offset):
    if offset + 2 > len(bytes_):
        return None
    count = struct.unpack_from("<H", bytes_, offset)[0]
    offset += 2
    if count == 0:
        return ("", offset)
    need = count * 2 + 2
    if offset + need > len(bytes_):
        return None
    if bytes_[offset + count * 2 : offset + count * 2 + 2] != b"\0\0":
        return None
    try:
        text = bytes_[offset : offset + count * 2].decode("utf-16le")
    except UnicodeDecodeError:
        return None
    return (text, offset + need)


def take_mixed_text(bytes_, offset):
    if offset + 2 > len(bytes_):
        return None
    if bytes_[offset : offset + 2] == b"\0\0":
        return ("", offset + 2)
    length = struct.unpack_from("<h", bytes_, offset)[0]
    if length >= 0:
        return None
    count = -length
    end = offset + 2 + count
    if end + 1 > len(bytes_) or bytes_[end] != 0:
        return None
    try:
        text = bytes_[offset + 2 : end].decode("utf-8")
    except UnicodeDecodeError:
        return None
    return (text, end + 1)


def message_multilingual(body):
    if len(body) < 2:
        return False
    parsed = take_text16(body, 2)
    if parsed is None:
        return False
    parsed = take_mixed_text(body, parsed[1])
    if parsed is None:
        return False
    return take_text16(body, parsed[1]) is not None


def infer_text_slots(table, script_packages):
    if "MESSAGE" not in table:
        return 3
    message_opcode = table.index("MESSAGE")
    total = 0
    multilingual = 0
    for path in script_packages:
        data, _names, entries = open_pak(path)
        for offset, length in entries:
            if length == 0 or length > MAX_SAMPLE_ENTRY:
                continue
            head = data[offset : offset + 8]
            if any(head.startswith(magic) for magic in MAGICS):
                continue
            instructions = walk_script(data, offset, length)
            if instructions is None:
                continue
            for _pos, opcode, flag, body in instructions:
                if opcode != message_opcode:
                    continue
                fixed = FIXED_WORDS.get(flag)
                if fixed is None:
                    continue
                fixed_bytes = fixed * 2
                if len(body) < fixed_bytes:
                    continue
                params = body[fixed_bytes:]
                if len(params) < 2:
                    continue
                total += 1
                if message_multilingual(params):
                    multilingual += 1
    if total > 0 and multilingual * 2 >= total:
        return 3
    return 1


def derive_profile(game, info):
    existing = os.environ.get("SHINKI_LUCA_PROFILE")
    if existing:
        print(f"profile: using {existing}")
        return existing, None
    exes = sorted(
        path
        for path in game.iterdir()
        if path.is_file()
        and path.suffix.lower() == ".exe"
        and "uninstall" not in path.name.lower()
    ) if game.is_dir() else []
    for exe in exes:
        table = opcode_table_from_exe(exe)
        if not table:
            continue
        slots = infer_text_slots(table, info["script_packages"])
        handle, temp = tempfile.mkstemp(prefix="luca-profile-", suffix=".json")
        with os.fdopen(handle, "w", encoding="utf-8") as stream:
            json.dump({"opcodes": table, "text_slots": slots}, stream)
        print(
            f"profile: derived {len(table)} opcodes, text_slots={slots} from {exe.name}"
        )
        return temp, temp
    print("profile: none derived, using the core default")
    return None, None


def is_pixel_hash(value):
    return (
        isinstance(value, str)
        and value.startswith("sha256:")
        and len(value) == 71
        and all(character in "0123456789abcdef" for character in value[7:])
    )


def headless_pixel_policy(baseline):
    policy = baseline.get("headless_pixel_policy", HEADLESS_PIXEL_POLICY_FIXED)
    if policy not in (HEADLESS_PIXEL_POLICY_FIXED, HEADLESS_PIXEL_POLICY_OBSERVED):
        raise RuntimeError(f"baseline has invalid headless_pixel_policy: {policy!r}")
    if policy == HEADLESS_PIXEL_POLICY_OBSERVED:
        note = baseline.get("headless_pixel_policy_note")
        if not isinstance(note, str) or not note.strip():
            raise RuntimeError(
                "observed headless pixel baseline must document the policy "
                "in headless_pixel_policy_note"
            )
        if "headless_pixel_hash" in baseline:
            raise RuntimeError(
                "observed headless pixel baseline must not keep a fixed headless_pixel_hash"
            )
        if not is_pixel_hash(baseline.get("headless_pixel_hash_observed")):
            raise RuntimeError(
                "observed headless pixel baseline has no valid headless_pixel_hash_observed"
            )
    elif not is_pixel_hash(baseline.get("headless_pixel_hash")):
        raise RuntimeError("fixed headless pixel baseline has no valid headless_pixel_hash")
    return policy


def validate_headless_report(baseline, report, returncode):
    if returncode != 0:
        raise RuntimeError(f"headless exited with code {returncode}")
    if not isinstance(report, dict):
        raise RuntimeError("headless report is not a JSON object")
    if report.get("abi") != HEADLESS_ABI:
        raise RuntimeError(f"headless ABI mismatch: {report.get('abi')}")
    if report.get("presented_samples") != FRAMES:
        raise RuntimeError(
            f"headless presented_samples mismatch: {report.get('presented_samples')}"
        )
    acquired = report.get("acquired_frames")
    if (
        not isinstance(acquired, int)
        or isinstance(acquired, bool)
        or not HEADLESS_MIN_ACQUIRED_FRAMES <= acquired <= HEADLESS_MAX_ACQUIRED_FRAMES
    ):
        raise RuntimeError(
            f"headless acquired_frames out of range "
            f"[{HEADLESS_MIN_ACQUIRED_FRAMES}, {HEADLESS_MAX_ACQUIRED_FRAMES}]: {acquired}"
        )
    consumed = report.get("consumed_input_messages")
    if (
        not isinstance(consumed, int)
        or isinstance(consumed, bool)
        or consumed != HEADLESS_CONSUMED_INPUT_MESSAGES
    ):
        raise RuntimeError(f"headless consumed_input_messages mismatch: {consumed}")
    pixel_hash = report.get("final_pixel_hash")
    if not is_pixel_hash(pixel_hash):
        raise RuntimeError(f"headless final_pixel_hash is missing or invalid: {pixel_hash!r}")
    policy = headless_pixel_policy(baseline)
    if policy == HEADLESS_PIXEL_POLICY_FIXED:
        expected = baseline["headless_pixel_hash"]
        if pixel_hash != expected:
            raise RuntimeError(f"headless pixel hash mismatch: {pixel_hash}")
    return policy, pixel_hash


def build_baseline(game, shinkiemu, info, baseline_path, baseline, profile_env):
    require_cargo()
    run(["cargo", "test", "--locked", "-p", "shinki-emu-luca", "--lib"], cwd=ROOT)
    matrix = run(
        [
            "cargo",
            "test",
            "--locked",
            "--release",
            "-p",
            "shinki-emu-luca",
            "--features",
            "fixtures",
            "--test",
            "fixture_matrix",
            "--",
            "--nocapture",
        ],
        cwd=ROOT,
        capture=True,
    )
    matrix_output = matrix.stdout + matrix.stderr
    print(matrix_output, end="" if matrix_output.endswith("\n") else "\n")
    if FIXTURE_MATRIX_SUMMARY not in matrix_output:
        raise RuntimeError(
            f"fixture matrix summary mismatch, expected {FIXTURE_MATRIX_SUMMARY}"
        )
    print(f"fixture matrix: {FIXTURE_MATRIX_SUMMARY}")
    run(
        [
            "cargo",
            "test",
            "--locked",
            "-p",
            "shinki-emu-luca",
            "--features",
            "fixtures",
            "--test",
            "script_exec",
        ],
        cwd=ROOT,
    )

    if not info["script_packages"]:
        raise RuntimeError("no script package discovered below the reference root")
    script_paths = [str(path) for path in info["script_packages"]]

    gated_env = os.environ.copy()
    gated_env["SHINKI_LUCA_GAME"] = str(game)
    gated_env["SHINKI_LUCA_BASELINE"] = str(baseline_path)
    if profile_env:
        gated_env["SHINKI_LUCA_PROFILE"] = profile_env
    gated = run(
        [
            "cargo",
            "test",
            "--locked",
            "--release",
            "-p",
            "shinki-emu-luca",
            "--test",
            "luca_asset_gated",
            "--",
            "--ignored",
            "--nocapture",
        ],
        cwd=ROOT,
        env=gated_env,
        capture=True,
    )
    gated_output = gated.stdout + gated.stderr
    print(gated_output, end="" if gated_output.endswith("\n") else "\n")
    smoke = f"{baseline['smoke_clean']}/{baseline['smoke_total']} scripts"
    if smoke not in gated_output:
        raise RuntimeError(f"smoke summary mismatch, expected {smoke}")
    if baseline["smoke_stops"] not in gated_output:
        raise RuntimeError(
            f"smoke stop counts mismatch, expected {baseline['smoke_stops']}"
        )
    if f"title_hash={baseline['title_hash']}" not in gated_output:
        raise RuntimeError(
            f"title frame hash mismatch, expected {baseline['title_hash']}"
        )
    print(f"smoke summary: {smoke} {baseline['smoke_stops']}")
    print(f"title frame hash: {baseline['title_hash']}")

    probe_env = os.environ.copy()
    if profile_env:
        probe_env["SHINKI_LUCA_PROFILE"] = profile_env
    parity_status = run_parity_step(game, baseline, probe_env)
    print(f"parity step: {parity_status}")
    parity_status = run_parity_diff_step(game, baseline, probe_env)
    print(f"parity_diff step: {parity_status}")
    capture = run(
        [
            "cargo",
            "run",
            "--locked",
            "--release",
            "-p",
            "shinki-emu-luca",
            "--bin",
            "luca_probe",
            "--",
            "capture",
            "--frames",
            str(FRAMES),
            "--at",
            "30",
            *script_paths,
        ],
        cwd=ROOT,
        env=probe_env,
        capture=True,
    )
    output = capture.stdout + capture.stderr
    expected_capture = baseline["capture_hash"]
    if f"hash={expected_capture}" not in output:
        raise RuntimeError(
            f"frame capture hash mismatch, expected {expected_capture}"
        )
    if "errors=0" not in output:
        raise RuntimeError("frame capture reported errors")
    print(f"frame capture hash: {expected_capture}")

    run(
        [
            "cargo",
            "build",
            "--locked",
            "--release",
            "-p",
            LIBRARY,
        ],
        cwd=ROOT,
    )
    library = ROOT / "target" / "release" / library_filename()
    if not library.is_file():
        raise RuntimeError(f"missing built core library: {library}")

    with tempfile.TemporaryDirectory(prefix="luca-regression-") as scratch:
        output_dir = Path(scratch) / "headless"
        headless = run(
            [
                "cargo",
                "run",
                "--locked",
                "-p",
                "shinki-emu-headless",
                "--no-default-features",
                "--",
                "run",
                "--core",
                str(library),
                "--game-dir",
                str(game),
                "--frames",
                str(FRAMES),
                "--audio-device",
                "nullaudiodevice",
                "--output",
                str(output_dir),
            ],
            cwd=shinkiemu,
            env=probe_env,
        )
        report = json.loads((output_dir / "run.json").read_text(encoding="utf-8"))
        policy, pixel_hash = validate_headless_report(baseline, report, headless.returncode)
        if policy == HEADLESS_PIXEL_POLICY_OBSERVED:
            print(f"headless pixel hash observed (not gated): {pixel_hash}")
        else:
            print(f"headless pixel hash: {pixel_hash}")
        return policy, pixel_hash


def is_text_startup_log(path):
    try:
        with path.open("rb") as stream:
            head = stream.read(4096)
    except OSError:
        return False
    if not head:
        return False
    if head.startswith((b"\xef\xbb\xbf", b"\xff\xfe", b"\xfe\xff")):
        return True
    if b"\x00" in head:
        return False
    try:
        head.decode("utf-8")
    except UnicodeDecodeError:
        return False
    return True


def discover_startup_log(game):
    try:
        entries = sorted(
            game.iterdir(), key=lambda path: (path.name.lower(), path.name)
        )
    except OSError:
        return None
    for path in entries:
        if not path.is_file():
            continue
        if "startup" not in path.name.lower():
            continue
        if is_text_startup_log(path):
            return path
    return None


def parse_parity_flows(raw):
    if not isinstance(raw, str):
        raise RuntimeError("parity flow list must be a comma-separated string")
    flows = [part.strip() for part in raw.split(",") if part.strip()]
    if not flows:
        raise RuntimeError("parity flow list is empty")
    if len(set(flows)) != len(flows):
        raise RuntimeError(f"parity flow list has duplicates: {raw}")
    return flows


def require_parity_flows(flows, label):
    missing = [flow for flow in PARITY_REQUIRED_FLOWS if flow not in flows]
    if missing:
        raise RuntimeError(f"{label} misses required flows: {','.join(missing)}")


def is_digest_hex(value):
    return (
        isinstance(value, str)
        and len(value) == 16
        and all(character in "0123456789abcdef" for character in value)
    )


def format_parity_report(requests, violations, digest):
    return (
        f"parity_report requests={requests} violations={violations} "
        f"categories= digest={digest}"
    )


def format_parity_diff_summary(record):
    return (
        f"parity_diff_summary oracle={record['oracle']} core={record['core']} "
        f"matched={record['matched']} not_requested={record['not_requested']} "
        f"unexpected={record['unexpected']} "
        f"missing_in_index={record['missing_in_index']} "
        f"wrong_variant={record['wrong_variant']} "
        f"violations={record['violations']} digest={record['digest']}"
    )


def validate_parity_baseline(baseline):
    record = baseline.get("oracle_parity")
    if not isinstance(record, dict):
        raise RuntimeError("baseline has no oracle_parity strict gate record")
    flows = parse_parity_flows(record.get("flows"))
    require_parity_flows(flows, "oracle_parity baseline")
    if record.get("violations") != 0:
        raise RuntimeError(
            f"oracle_parity baseline must record zero violations: {record.get('violations')}"
        )
    summaries = record.get("flow_summaries")
    if not isinstance(summaries, dict):
        raise RuntimeError("oracle_parity baseline has no per-flow summaries")
    for flow in flows:
        entry = summaries.get(flow)
        if not isinstance(entry, dict):
            raise RuntimeError(f"oracle_parity baseline has no summary for flow '{flow}'")
        requests = entry.get("requests")
        violations = entry.get("violations")
        digest = entry.get("digest")
        if not isinstance(requests, int) or requests < 0:
            raise RuntimeError(f"oracle_parity flow '{flow}' has invalid request count")
        if violations != 0:
            raise RuntimeError(
                f"oracle_parity flow '{flow}' must record zero violations: {violations}"
            )
        if not is_digest_hex(digest):
            raise RuntimeError(f"oracle_parity flow '{flow}' has invalid digest")
        expected = format_parity_report(requests, violations, digest)
        if entry.get("summary") != expected:
            raise RuntimeError(f"oracle_parity flow '{flow}' summary mismatch")
    total_requests = record.get("requests")
    total_digest = record.get("digest")
    if not isinstance(total_requests, int) or total_requests < 0:
        raise RuntimeError("oracle_parity baseline has invalid total request count")
    if not is_digest_hex(total_digest):
        raise RuntimeError("oracle_parity baseline has invalid total digest")
    expected_total = format_parity_report(total_requests, record.get("violations"), total_digest)
    if record.get("summary") != expected_total:
        raise RuntimeError("oracle_parity baseline total summary mismatch")
    return flows, summaries


def validate_parity_diff_record(record, reasons=None):
    if not isinstance(record, dict):
        raise RuntimeError("missing parity_diff record")
    rationale = PARITY_DIFF_RESIDUAL_REASONS if reasons is None else reasons
    flows = parse_parity_flows(record.get("flows"))
    require_parity_flows(flows, "oracle_parity_diff baseline")
    if not is_digest_hex(record.get("digest")):
        raise RuntimeError("oracle_parity_diff baseline has invalid digest")
    categories = record.get("categories")
    if not isinstance(categories, dict):
        raise RuntimeError("oracle_parity_diff baseline has no category counts")
    for field in ("oracle", "core", "matched"):
        value = record.get(field)
        if not isinstance(value, int) or value < 0:
            raise RuntimeError(f"oracle_parity_diff baseline has invalid {field}")
    for category, field in PARITY_DIFF_CATEGORY_FIELDS.items():
        count = categories.get(category)
        if not isinstance(count, int) or count < 0:
            raise RuntimeError(
                f"oracle_parity_diff baseline has invalid category '{category}'"
            )
        if record.get(field) != count:
            raise RuntimeError(
                f"oracle_parity_diff field '{field}' does not match category '{category}'"
            )
        if category in PARITY_DIFF_ZERO_CATEGORIES and count != 0:
            raise RuntimeError(
                f"parity_diff category '{category}' must be zero, got {count}"
            )
        if count > 0:
            reason = rationale.get(category)
            if not isinstance(reason, str) or not reason.strip():
                raise RuntimeError(
                    f"parity_diff residual category '{category}' has no recorded rationale"
                )
    for category, count in categories.items():
        if category not in PARITY_DIFF_CATEGORY_FIELDS and count != 0:
            raise RuntimeError(
                f"parity_diff category '{category}' is not classified or documented"
            )
    if record.get("violations") != categories.get("fallback_violations"):
        raise RuntimeError("oracle_parity_diff violations do not match fallback category")
    if record.get("summary") != format_parity_diff_summary(record):
        raise RuntimeError("oracle_parity_diff baseline summary mismatch")
    return flows


def validate_parity_diff_baseline(baseline):
    record = baseline.get("oracle_parity_diff")
    if not isinstance(record, dict):
        raise RuntimeError("baseline has no oracle_parity_diff gate record")
    return validate_parity_diff_record(record)


def parity_probe_command(*arguments):
    return [
        "cargo",
        "run",
        "--locked",
        "--release",
        "-p",
        "shinki-emu-luca",
        "--bin",
        "luca_probe",
        "--",
        *arguments,
    ]


def extract_parity_report(output):
    lines = [
        line.strip()
        for line in output.splitlines()
        if line.strip().startswith("parity_report ")
    ]
    if len(lines) != 1:
        raise RuntimeError(f"expected one parity_report line, found {len(lines)}")
    return lines[0]


def run_parity_step(game, baseline, probe_env):
    flows, flow_summaries = validate_parity_baseline(baseline)
    record = baseline["oracle_parity"]
    for flow in flows:
        result = run(
            parity_probe_command("parity", str(game), "--flow", flow, "--strict"),
            cwd=ROOT,
            env=probe_env,
            capture=True,
        )
        output = result.stdout + result.stderr
        line = extract_parity_report(output)
        expected = flow_summaries[flow]["summary"]
        if line != expected:
            raise RuntimeError(
                f"parity summary mismatch for flow '{flow}', expected {expected}, got {line}"
            )
        if "violations=0 categories=" not in line:
            raise RuntimeError(f"parity flow '{flow}' reported violations: {line}")
        print(f"parity {flow}: {line}")
    result = run(
        parity_probe_command("parity", str(game), "--flow", ",".join(flows), "--strict"),
        cwd=ROOT,
        env=probe_env,
        capture=True,
    )
    line = extract_parity_report(result.stdout + result.stderr)
    if line != record["summary"]:
        raise RuntimeError(
            f"parity summary mismatch, expected {record['summary']} got {line}"
        )
    if "violations=0 categories=" not in line:
        raise RuntimeError(f"parity reported violations: {line}")
    print(f"parity: {line}")
    return "passed"


def run_parity_diff_step(game, baseline, probe_env):
    flows = validate_parity_diff_baseline(baseline)
    record = baseline["oracle_parity_diff"]
    log = discover_startup_log(game)
    if log is None:
        raise RuntimeError("no *startup* text log found in reference root")
    expected_digest = record["digest"]
    expected_summary = record["summary"]
    command = parity_probe_command(
        "parity-diff",
        str(log),
        str(game),
        "--flow",
        ",".join(flows),
        "--expect-digest",
        expected_digest,
    )
    result = run(command, cwd=ROOT, env=probe_env, capture=True)
    output = result.stdout + result.stderr
    if expected_summary not in output:
        raise RuntimeError(
            f"parity_diff summary mismatch, expected {expected_summary}"
        )
    for category, count in sorted(record.get("categories", {}).items()):
        marker = f"category {category} count={count}"
        if marker not in output:
            raise RuntimeError(
                f"parity_diff category mismatch, expected {marker}"
            )
        if count > 0:
            print(
                f"parity_diff residual {category}: count={count} "
                f"reason={PARITY_DIFF_RESIDUAL_REASONS[category]}"
            )
    print(f"parity_diff: {expected_summary}")
    return "passed"


def oracle_parity_gate_covers_reference_flows_per_commit():
    checks = 0
    flows = list(PARITY_REQUIRED_FLOWS)
    flow_summaries = {}
    for index, flow in enumerate(flows):
        digest = f"{index + 1:016x}"
        requests = index + 1
        flow_summaries[flow] = {
            "requests": requests,
            "violations": 0,
            "digest": digest,
            "summary": format_parity_report(requests, 0, digest),
        }
    total_requests = len(flows)
    total_digest = "0123456789abcdef"
    valid_baseline = {
        "oracle_parity": {
            "flows": ",".join(flows),
            "requests": total_requests,
            "violations": 0,
            "digest": total_digest,
            "summary": format_parity_report(total_requests, 0, total_digest),
            "flow_summaries": flow_summaries,
        }
    }
    validate_parity_baseline(valid_baseline)
    checks += 1

    missing_flow = copy.deepcopy(valid_baseline)
    missing_flow["oracle_parity"]["flows"] = ",".join(flows[:-1])
    try:
        validate_parity_baseline(missing_flow)
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("parity gate accepted a baseline missing a required flow")

    violated_flow = copy.deepcopy(valid_baseline)
    violated_flow["oracle_parity"]["flow_summaries"]["start"]["violations"] = 1
    try:
        validate_parity_baseline(violated_flow)
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("parity gate accepted a flow with violations")

    categories = {
        "oracle_requested_core_not_requested": 2,
        "core_requested_oracle_not_requested": 4,
        "oracle_requested_missing_in_index": 0,
        "wrong_variant_or_package": 0,
        "fallback_violations": 0,
    }
    diff_record = {
        "flows": ",".join(flows),
        "digest": "fedcba9876543210",
        "oracle": 10,
        "core": 12,
        "matched": 5,
        "not_requested": 2,
        "unexpected": 4,
        "missing_in_index": 0,
        "wrong_variant": 0,
        "violations": 0,
        "categories": categories,
    }
    diff_record["summary"] = format_parity_diff_summary(diff_record)
    validate_parity_diff_record(diff_record)
    checks += 1

    missing_index = copy.deepcopy(diff_record)
    missing_index["missing_in_index"] = 1
    missing_index["categories"]["oracle_requested_missing_in_index"] = 1
    missing_index["summary"] = format_parity_diff_summary(missing_index)
    try:
        validate_parity_diff_record(missing_index)
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("parity_diff gate accepted a nonzero missing_in_index")

    try:
        validate_parity_diff_record(diff_record, reasons={})
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("parity_diff gate accepted residual counts without rationale")

    discovered = sorted(BASELINE_DIR.glob("*.json"))
    if not discovered:
        raise RuntimeError("no baseline files found for parity gate self-test")
    for path in discovered:
        data = json.loads(path.read_text(encoding="utf-8"))
        validate_parity_baseline(data)
        validate_parity_diff_baseline(data)
        checks += 1
    print(
        "oracle_parity_gate_covers_reference_flows_per_commit: "
        f"{checks} checks passed"
    )


def reference_headless_clock_drift_is_reported_without_blocking_other_gates():
    checks = 0
    drift_hash_a = "sha256:" + "1" * 64
    drift_hash_b = "sha256:" + "2" * 64
    fixed_hash = "sha256:" + "3" * 64
    base_report = {
        "schema": "shinki.emu.headless_run.v1",
        "abi": HEADLESS_ABI,
        "presented_samples": FRAMES,
        "acquired_frames": FRAMES * 2,
        "consumed_input_messages": 0,
        "final_pixel_hash": drift_hash_a,
    }
    observed_baseline = {
        "headless_pixel_policy": HEADLESS_PIXEL_POLICY_OBSERVED,
        "headless_pixel_policy_note": "self-test observed headless pixel policy",
        "headless_pixel_hash_observed": drift_hash_a,
    }
    for pixel_hash in (drift_hash_a, drift_hash_b):
        report = dict(base_report, final_pixel_hash=pixel_hash)
        policy, seen = validate_headless_report(observed_baseline, report, 0)
        if policy != HEADLESS_PIXEL_POLICY_OBSERVED or seen != pixel_hash:
            raise RuntimeError("observed headless gate did not report the observed pixel hash")
        checks += 1

    failing_reports = {
        "missing abi": {key: value for key, value in base_report.items() if key != "abi"},
        "wrong abi": dict(base_report, abi="shinki.emu.native.c.v3"),
        "wrong presented_samples": dict(base_report, presented_samples=FRAMES - 1),
        "too few acquired_frames": dict(base_report, acquired_frames=0),
        "too many acquired_frames": dict(
            base_report, acquired_frames=HEADLESS_MAX_ACQUIRED_FRAMES + 1
        ),
        "consumed input messages": dict(base_report, consumed_input_messages=1),
        "missing final_pixel_hash": {
            key: value for key, value in base_report.items() if key != "final_pixel_hash"
        },
        "invalid final_pixel_hash": dict(base_report, final_pixel_hash="sha256:short"),
    }
    for label, report in failing_reports.items():
        try:
            validate_headless_report(observed_baseline, report, 0)
        except RuntimeError:
            checks += 1
        else:
            raise RuntimeError(f"observed headless gate accepted report with {label}")
    try:
        validate_headless_report(observed_baseline, base_report, 1)
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("observed headless gate accepted a nonzero exit code")

    ambiguous_baseline = dict(observed_baseline, headless_pixel_hash=fixed_hash)
    try:
        headless_pixel_policy(ambiguous_baseline)
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("observed headless baseline kept a fixed headless_pixel_hash")

    fixed_baseline = {"headless_pixel_hash": fixed_hash}
    policy, seen = validate_headless_report(
        fixed_baseline, dict(base_report, final_pixel_hash=fixed_hash), 0
    )
    if policy != HEADLESS_PIXEL_POLICY_FIXED or seen != fixed_hash:
        raise RuntimeError("fixed headless gate rejected the matching baseline hash")
    checks += 1
    try:
        validate_headless_report(
            fixed_baseline, dict(base_report, final_pixel_hash=drift_hash_a), 0
        )
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("fixed headless gate accepted a different pixel hash")
    try:
        validate_headless_report(
            {"headless_pixel_hash": None},
            dict(base_report, final_pixel_hash=fixed_hash),
            0,
        )
    except RuntimeError:
        checks += 1
    else:
        raise RuntimeError("fixed headless gate accepted a baseline without a fixed hash")

    observed_paths = 0
    fixed_paths = 0
    discovered = sorted(BASELINE_DIR.glob("*.json"))
    if not discovered:
        raise RuntimeError("no baseline files found for headless gate self-test")
    for path in discovered:
        data = json.loads(path.read_text(encoding="utf-8"))
        policy = headless_pixel_policy(data)
        if policy == HEADLESS_PIXEL_POLICY_OBSERVED:
            observed_paths += 1
            validate_headless_report(
                data, dict(base_report, final_pixel_hash=drift_hash_b), 0
            )
        else:
            fixed_paths += 1
            expected = data["headless_pixel_hash"]
            validate_headless_report(
                data, dict(base_report, final_pixel_hash=expected), 0
            )
            other = drift_hash_a if expected != drift_hash_a else drift_hash_b
            try:
                validate_headless_report(
                    data, dict(base_report, final_pixel_hash=other), 0
                )
            except RuntimeError:
                pass
            else:
                raise RuntimeError(
                    f"fixed headless baseline accepted a wrong pixel hash: {path.name}"
                )
        validate_parity_baseline(data)
        validate_parity_diff_baseline(data)
        bad_parity = copy.deepcopy(data)
        bad_parity["oracle_parity"]["violations"] = 1
        try:
            validate_parity_baseline(bad_parity)
        except RuntimeError:
            pass
        else:
            raise RuntimeError(
                f"headless pixel policy relaxed the strict parity gate: {path.name}"
            )
        bad_diff = copy.deepcopy(data)
        bad_diff["oracle_parity_diff"]["missing_in_index"] = 1
        bad_diff["oracle_parity_diff"]["categories"]["oracle_requested_missing_in_index"] = 1
        bad_diff["oracle_parity_diff"]["summary"] = format_parity_diff_summary(
            bad_diff["oracle_parity_diff"]
        )
        try:
            validate_parity_diff_baseline(bad_diff)
        except RuntimeError:
            pass
        else:
            raise RuntimeError(
                f"headless pixel policy relaxed the strict parity_diff gate: {path.name}"
            )
        checks += 1
    if observed_paths < 1 or fixed_paths < 1:
        raise RuntimeError(
            "expected at least one observed and one fixed headless baseline"
        )
    print(
        "reference_headless_clock_drift_is_reported_without_blocking_other_gates: "
        f"{checks} checks passed"
    )


def library_filename():
    if sys.platform == "win32":
        return "shinki_emu_core_luca.dll"
    if sys.platform == "darwin":
        return "libshinki_emu_core_luca.dylib"
    return "libshinki_emu_core_luca.so"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--game",
        type=Path,
        default=os.environ.get("SHINKI_LUCA_GAME"),
        help="reference game root (default: SHINKI_LUCA_GAME)",
    )
    parser.add_argument(
        "--shinkiemu",
        type=Path,
        default=os.environ.get("SHINKI_EMU_REPO", ROOT.parent / "ShinkiEMU"),
        help="ShinkiEMU checkout containing shinki-emu-headless",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help="baseline JSON (default: match under .shinki/baselines by data signature)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run offline parity and headless gate checks without a game root",
    )
    args = parser.parse_args()
    if args.self_test:
        oracle_parity_gate_covers_reference_flows_per_commit()
        reference_headless_clock_drift_is_reported_without_blocking_other_gates()
        return 0
    if not args.game:
        parser.error("set SHINKI_LUCA_GAME or pass --game")
    game = args.game.resolve()
    shinkiemu = args.shinkiemu.resolve()
    if not game.is_dir():
        parser.error(f"game root does not exist: {game}")
    if not (shinkiemu / "Cargo.toml").is_file():
        parser.error(f"ShinkiEMU checkout does not exist: {shinkiemu}")
    profile_path = None
    headless_policy = None
    headless_hash = None
    try:
        info = inspect_reference(game)
        print(
            f"reference: packages={info['packages']} "
            f"script_packages={info['script_package_count']} "
            f"metrics_tables={info['metrics_tables']} movies={info['movies']}"
        )
        baseline_path, baseline = load_baseline(args.baseline, info)
        print(f"baseline: {baseline_path.name}")
        profile_env, profile_path = derive_profile(game, info)
        headless_policy, headless_hash = build_baseline(
            game, shinkiemu, info, baseline_path, baseline, profile_env
        )
    except (RuntimeError, OSError, ValueError, KeyError) as error:
        print(f"regression failed: {error}", file=sys.stderr)
        return 1
    finally:
        if profile_path:
            try:
                os.unlink(profile_path)
            except OSError:
                pass
    headless_summary = headless_hash
    if headless_policy == HEADLESS_PIXEL_POLICY_OBSERVED:
        headless_summary = f"observed:{headless_hash}"
    print(
        f"regression baseline passed: frames={FRAMES} "
        f"capture={baseline['capture_hash']} "
        f"title={baseline['title_hash']} "
        f"headless={headless_summary}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
