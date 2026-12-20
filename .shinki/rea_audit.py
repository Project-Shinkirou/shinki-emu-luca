#!/usr/bin/env python3
"""Static audit wrapper around the REA CLI for PE reference executables.

The script invokes `npx -y rea-agents@7.2.0` for PE resources, imports,
printable strings and (when available) a Ghidra-backed inventory summary.  It
derives RTTI, task-registry and resource-template inventories from the
printable strings without copying raw strings, work names or local paths into
the output JSON.  Reports are written only to a caller-supplied directory
outside the core repository and its sibling tasks directory.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile

SCHEMA = "luca.rea-audit.v1"
REA_PACKAGE = "rea-agents@7.2.0"
REA_VERSION = "7.2.0"
EXPECTED_TOOL = {"name": "rea-agents", "version": REA_VERSION}
MAX_STRING_WINDOW = 1_500_000
MIN_STRING_LENGTH = 4
STRING_ENCODINGS = ("utf-8", "utf-16le")
MAX_STRING_WINDOWS = 1024
ENGINE_TIMEOUT_SECONDS = 180.0
STATIC_TIMEOUT_SECONDS = 300.0

RTTI_TASK_RE = re.compile(
    r"^\.\?A[VU]([A-Za-z_][A-Za-z0-9_]*(?:@[A-Za-z_][A-Za-z0-9_]*)*)@task@@$"
)
RTTI_ANY_RE = re.compile(r"^\.\?A[VU][^\x00-\x20]+@@$")
TASK_REGISTRY_RE = re.compile(r"^task::([A-Za-z_][A-Za-z0-9_]*)$")
MANGLED_SYMBOL_RE = re.compile(r"^\?[A-Za-z0-9_@?$]+$")
PRINTF_CONVERSION_RE = re.compile(r"%[-+ #0]*[0-9]*(?:\.[0-9]+)?[diouxXs]")
PATH_TEMPLATE_CHARS = set(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_%./-"
)
PRINTF_TEMPLATE_CHARS = set(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_%."
)


class AuditError(Exception):
    pass


class GuardError(AuditError):
    pass


def _sha256_hex(data):
    return hashlib.sha256(data).hexdigest()


def _short_hash(text):
    return hashlib.sha256(text.encode("utf-8", "surrogatepass")).hexdigest()[:16]


def _hash_strings(values):
    digest = hashlib.sha256()
    for value in sorted(set(values)):
        encoded = value.encode("utf-8", "surrogatepass")
        digest.update(len(encoded).to_bytes(4, "little"))
        digest.update(encoded)
    return digest.hexdigest()


def _canonical_json(value):
    return json.dumps(
        value,
        sort_keys=True,
        separators=(",", ":"),
        ensure_ascii=True,
    )


def _normalize_path(path):
    return os.path.normcase(os.path.abspath(str(path)))


def _is_within(child, parent):
    child_n = _normalize_path(child)
    parent_n = _normalize_path(parent)
    try:
        return os.path.commonpath([child_n, parent_n]) == parent_n
    except ValueError:
        return False


def repository_roots():
    repo_root = Path(__file__).resolve().parents[1]
    tasks_root = repo_root.parent / "tasks"
    return repo_root, tasks_root


def check_output_dir(output_dir):
    out = Path(output_dir).expanduser().resolve(strict=False)
    repo_root, tasks_root = repository_roots()
    if _is_within(out, repo_root) or _is_within(out, tasks_root):
        raise GuardError(
            "refusing output directory under repository or tasks directory"
        )
    return out


def _read_user_env(name):
    if os.name != "nt":
        return None
    try:
        import winreg

        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Environment") as key:
            value, _ = winreg.QueryValueEx(key, name)
        if isinstance(value, str) and value:
            return os.path.expandvars(value)
    except Exception:
        return None
    return None


def rea_environment():
    env = os.environ.copy()
    for key in ("JAVA_HOME", "GHIDRA_INSTALL_DIR"):
        if not env.get(key):
            value = _read_user_env(key)
            if value:
                env[key] = value
    return env


def validate_pe_header(path):
    try:
        size = path.stat().st_size
        if size < 0x40:
            return False, size
        with path.open("rb") as handle:
            dos = handle.read(0x40)
            if len(dos) != 0x40 or dos[:2] != b"MZ":
                return False, size
            e_lfanew = struct.unpack_from("<I", dos, 0x3C)[0]
            if e_lfanew < 0x40 or e_lfanew + 24 + 2 > size:
                return False, size
            handle.seek(e_lfanew)
            header = handle.read(24 + 2)
            if len(header) < 26 or header[:4] != b"PE\x00\x00":
                return False, size
            (
                _machine,
                sections,
                _timestamp,
                _symbol_ptr,
                _symbol_count,
                opt_size,
                _characteristics,
            ) = struct.unpack_from("<HHIIIHH", header, 4)
            if sections == 0 or sections > 96:
                return False, size
            if opt_size < 2 or e_lfanew + 24 + opt_size > size:
                return False, size
            magic = struct.unpack_from("<H", header, 24)[0]
            minimum_optional = 96 if magic == 0x10B else 112 if magic == 0x20B else 0
            if not minimum_optional or opt_size < minimum_optional:
                return False, size
        return True, size
    except OSError:
        return False, 0


def _file_sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(1024 * 1024)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def _find_npx():
    npx = shutil.which("npx")
    if not npx:
        raise AuditError("npx was not found on PATH")
    return npx


def _run_rea(arguments, timeout):
    command = [_find_npx(), "-y", REA_PACKAGE, *arguments]
    try:
        completed = subprocess.run(
            command,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            env=rea_environment(),
            cwd=tempfile.gettempdir(),
            check=False,
        )
    except subprocess.TimeoutExpired:
        return None, "timeout"
    except OSError:
        return None, "launch_failed"
    stdout = (completed.stdout or "").strip()
    payload = None
    if stdout:
        try:
            payload = json.loads(stdout)
        except json.JSONDecodeError:
            payload = None
    if completed.returncode != 0:
        code = "tool_error"
        if isinstance(payload, dict):
            raw_code = payload.get("code") or payload.get("error") or "tool_error"
            if isinstance(raw_code, str):
                code = re.sub(r"[^A-Za-z0-9_.-]", "_", raw_code)[:48] or "tool_error"
        return payload, code
    if payload is None:
        return None, "invalid_json"
    return payload, None


def _rea_error_code(payload, fallback):
    if isinstance(payload, dict):
        for key in ("code", "category", "error"):
            value = payload.get(key)
            if isinstance(value, str) and value:
                return re.sub(r"[^A-Za-z0-9_.-]", "_", value)[:48]
    return fallback


def _require_envelope(payload, fallback, operation):
    if not isinstance(payload, dict):
        raise AuditError(f"{operation} returned no JSON object ({fallback})")
    normalized = payload.get("normalized_result")
    if not isinstance(normalized, dict):
        raise AuditError(f"{operation} returned no normalized result ({fallback})")
    return normalized


def _resource_descriptor(descriptor):
    if not isinstance(descriptor, dict):
        return ("unknown", "", "", 0)
    kind = descriptor.get("kind")
    if kind == "id":
        value = descriptor.get("id")
        if isinstance(value, int):
            return ("id", str(value), f"id:{value}", len(f"id:{value}"))
        return ("invalid", "", "id:invalid", 0)
    if kind == "name":
        name = descriptor.get("name")
        if isinstance(name, str):
            token = _short_hash(name)
            return ("name", token, f"name:{token}", len(name))
        hex_token = descriptor.get("utf16le_hex")
        if isinstance(hex_token, str):
            token = _short_hash(hex_token)
            return ("name", token, f"name:{token}", len(hex_token) // 4)
    return ("unknown", "", "unknown", 0)


def parse_resources_envelope(payload):
    normalized = _require_envelope(payload, "tool_error", "inspect-pe-resources")
    resources = normalized.get("resources")
    if not isinstance(resources, list):
        resources = []
    icon_groups = normalized.get("icon_groups")
    icon_group_count = len(icon_groups) if isinstance(icon_groups, list) else 0
    type_counts = {}
    language_counts = {}
    payload_hashes = []
    canonical_entries = []
    for resource in resources:
        if not isinstance(resource, dict):
            continue
        type_kind, type_token, type_label, type_len = _resource_descriptor(
            resource.get("type")
        )
        name_kind, name_token, name_label, name_len = _resource_descriptor(
            resource.get("name")
        )
        lang_kind, lang_token, lang_label, lang_len = _resource_descriptor(
            resource.get("language")
        )
        type_key = (type_kind, type_token)
        type_entry = type_counts.setdefault(
            type_key,
            {
                "kind": type_kind,
                "token": type_token,
                "name_length": type_len,
                "resource_count": 0,
            },
        )
        type_entry["resource_count"] += 1
        lang_key = (lang_kind, lang_token)
        language_counts[lang_key] = language_counts.get(lang_key, 0) + 1
        payload = resource.get("payload")
        payload_hash = ""
        if isinstance(payload, dict):
            candidate = payload.get("sha256")
            if isinstance(candidate, str) and re.fullmatch(r"[0-9a-f]{64}", candidate):
                payload_hash = candidate
                payload_hashes.append(payload_hash)
        canonical_entries.append(
            "|".join((type_label, name_label, lang_label, payload_hash, str(name_len), str(lang_len)))
        )
    type_list = []
    for key in sorted(type_counts):
        entry = type_counts[key]
        if entry["kind"] == "id":
            type_list.append(
                {
                    "kind": "id",
                    "id": int(entry["token"]),
                    "resource_count": entry["resource_count"],
                }
            )
        elif entry["kind"] == "name":
            type_list.append(
                {
                    "kind": "name_sha256",
                    "name_sha256": entry["token"],
                    "name_length": entry["name_length"],
                    "resource_count": entry["resource_count"],
                }
            )
        else:
            type_list.append(
                {
                    "kind": "unknown",
                    "resource_count": entry["resource_count"],
                }
            )
    language_list = []
    for key in sorted(language_counts):
        kind, token = key
        if kind == "id":
            language_list.append(
                {"kind": "id", "id": int(token), "resource_count": language_counts[key]}
            )
        elif kind == "name":
            language_list.append(
                {
                    "kind": "name_sha256",
                    "name_sha256": token,
                    "resource_count": language_counts[key],
                }
            )
        else:
            language_list.append(
                {"kind": "unknown", "resource_count": language_counts[key]}
            )
    artifact = normalized.get("artifact")
    artifact_sha256 = None
    artifact_bytes = None
    if isinstance(artifact, dict):
        if isinstance(artifact.get("sha256"), str):
            artifact_sha256 = artifact["sha256"]
        if isinstance(artifact.get("bytes"), int):
            artifact_bytes = artifact["bytes"]
    return {
        "resource_count": len(resources),
        "type_count": len(type_list),
        "icon_group_count": icon_group_count,
        "types": type_list,
        "languages": language_list,
        "payload_count": len(payload_hashes),
        "resource_digest": _sha256_hex(
            _canonical_json(sorted(canonical_entries)).encode("ascii")
        ),
        "artifact_sha256": artifact_sha256,
        "artifact_bytes": artifact_bytes,
        "format": normalized.get("format")
        if isinstance(normalized.get("format"), str)
        else None,
        "machine": normalized.get("machine")
        if isinstance(normalized.get("machine"), int)
        else None,
    }


def parse_imports_envelope(payload):
    normalized = _require_envelope(payload, "tool_error", "inspect-pe-imports")
    imports = normalized.get("imports")
    delay_imports = normalized.get("delay_imports")
    if not isinstance(imports, list):
        imports = []
    if not isinstance(delay_imports, list):
        delay_imports = []
    dll_entries = []
    named_functions = []
    ordinal_count = 0
    total_functions = 0
    for delay_flag, collection in ((False, imports), (True, delay_imports)):
        for item in collection:
            if not isinstance(item, dict):
                continue
            name = item.get("name")
            if not isinstance(name, str):
                name = ""
            functions = item.get("functions")
            if not isinstance(functions, list):
                functions = []
            function_names = []
            for function in functions:
                if not isinstance(function, dict):
                    continue
                func_name = function.get("name")
                if isinstance(func_name, str) and func_name:
                    function_names.append(func_name)
                    named_functions.append(func_name)
                else:
                    ordinal_count += 1
            total_functions += len(functions)
            dll_entries.append(
                {
                    "name_sha256": _short_hash(name.lower()),
                    "name_length": len(name),
                    "function_count": len(functions),
                    "named_function_count": len(function_names),
                    "delay_load": delay_flag,
                }
            )
    dll_entries.sort(
        key=lambda entry: (
            entry["delay_load"],
            entry["name_sha256"],
            entry["function_count"],
        )
    )
    imphash = None
    raw_imphash = normalized.get("imphash")
    if isinstance(raw_imphash, dict):
        candidate = raw_imphash.get("md5")
        if isinstance(candidate, str):
            imphash = candidate
    return {
        "dll_count": len(imports) + len(delay_imports),
        "function_count": total_functions,
        "named_function_count": len(named_functions),
        "ordinal_function_count": ordinal_count,
        "delay_import_count": len(delay_imports),
        "imphash": imphash,
        "architecture": normalized.get("architecture")
        if isinstance(normalized.get("architecture"), str)
        else None,
        "bits": normalized.get("bits") if isinstance(normalized.get("bits"), int) else None,
        "dlls": dll_entries,
        "dll_names_digest": _sha256_hex(_canonical_json(dll_entries).encode("ascii")),
        "function_names_digest": _hash_strings(named_functions),
    }


def parse_inspect_envelope(payload, status, failure_code):
    if status != "ok" or not isinstance(payload, dict):
        return {
            "engine": "ghidra",
            "status": status,
            "failure_code": failure_code,
            "procedure_count": None,
            "segment_count": None,
            "ghidra_string_count": None,
        }
    normalized = payload.get("normalized_result")
    if not isinstance(normalized, dict):
        return {
            "engine": "ghidra",
            "status": "failed",
            "failure_code": "invalid_payload",
            "procedure_count": None,
            "segment_count": None,
            "ghidra_string_count": None,
        }
    procedure_count = normalized.get("procedure_count")
    segment_count = normalized.get("segment_count")
    string_count = normalized.get("string_count")
    return {
        "engine": "ghidra",
        "status": "ok",
        "failure_code": None,
        "procedure_count": procedure_count if isinstance(procedure_count, int) else None,
        "segment_count": segment_count if isinstance(segment_count, int) else None,
        "ghidra_string_count": string_count if isinstance(string_count, int) else None,
    }


def _window_from_error(payload, current_length):
    if isinstance(payload, dict):
        message = payload.get("message")
        if isinstance(message, str):
            match = re.search(r"A window of (\d+) bytes from offset \d+ fits", message)
            if match:
                candidate = int(match.group(1))
                if 0 < candidate < current_length:
                    return candidate
                if candidate > current_length:
                    return current_length
        details = payload.get("details")
        if isinstance(details, dict):
            limit = details.get("limit")
            if isinstance(limit, dict):
                for key in ("maximum", "effective_value"):
                    candidate = limit.get(key)
                    if isinstance(candidate, int) and 0 < candidate < current_length:
                        return candidate
            refusal = details.get("refusal")
            if isinstance(refusal, dict):
                window_range = refusal.get("range")
                if isinstance(window_range, dict):
                    candidate = window_range.get("maximum")
                    if isinstance(candidate, int) and 0 < candidate < current_length:
                        return candidate
    return max(1, current_length // 2)


def parse_strings_envelope(payload):
    normalized = _require_envelope(payload, "tool_error", "inspect-file-strings")
    strings = normalized.get("strings")
    if not isinstance(strings, list):
        strings = []
    values = []
    encodings = {}
    for item in strings:
        if not isinstance(item, dict):
            continue
        value = item.get("value")
        encoding = item.get("encoding")
        if isinstance(value, str):
            values.append(value)
        if isinstance(encoding, str):
            encodings[encoding] = encodings.get(encoding, 0) + 1
    window = normalized.get("window")
    window_length = None
    if isinstance(window, dict) and isinstance(window.get("length"), int):
        window_length = window["length"]
    reported_counts = {}
    raw_counts = normalized.get("encoding_counts")
    if isinstance(raw_counts, list):
        for item in raw_counts:
            if isinstance(item, dict):
                enc = item.get("encoding")
                count = item.get("count")
                if isinstance(enc, str) and isinstance(count, int):
                    reported_counts[enc] = reported_counts.get(enc, 0) + count
    return values, encodings, reported_counts, window_length


def _task_category(name):
    if name.startswith("Boot"):
        return "boot"
    if "Title" in name:
        return "title"
    if "Message" in name or name.startswith("Dialog"):
        return "message"
    if (
        name.startswith(("System", "Config", "Save", "Options"))
        or "BackLog" in name
        or "ClearSave" in name
        or "Language" in name
    ):
        return "system"
    return "other"


def _path_template_candidates(values):
    candidates = []
    for value in values:
        if not (6 <= len(value) <= 96):
            continue
        if any(char.isspace() for char in value):
            continue
        if any(char not in PATH_TEMPLATE_CHARS for char in value):
            continue
        if "/" not in value or "//" in value:
            continue
        segments = value.split("/")
        first = segments[0]
        if len(first) < 2:
            continue
        title_word = len(first) >= 1 and first[:1].isupper() and first[1:].islower()
        if not (first.isupper() or first.islower() or title_word):
            continue
        last = segments[-1]
        if not (len(last) >= 3 or "%" in last or value.endswith("/")):
            continue
        candidates.append((value, first))
    namespace_counts = {}
    for _value, first in candidates:
        namespace_counts[first] = namespace_counts.get(first, 0) + 1
    return {
        value for value, first in candidates if namespace_counts.get(first, 0) >= 2
    }


def _printf_template_candidates(values):
    templates = set()
    for value in values:
        if not (6 <= len(value) <= 96):
            continue
        if "/" in value:
            continue
        if any(char not in PRINTF_TEMPLATE_CHARS for char in value):
            continue
        if not re.match(r"^[A-Za-z_][A-Za-z0-9_]*", value):
            continue
        if not PRINTF_CONVERSION_RE.search(value):
            continue
        if not ("_" in value or "." in value or "%0" in value):
            continue
        templates.add(value)
    return templates


def classify_strings(values):
    unique_values = set(values)
    rtti_descriptors = set()
    task_descriptors = set()
    task_classes = set()
    task_registry = set()
    mangled_symbols = set()
    for value in unique_values:
        if RTTI_ANY_RE.match(value):
            rtti_descriptors.add(value)
            match = RTTI_TASK_RE.match(value)
            if match:
                class_path = match.group(1)
                segments = class_path.split("@")
                if (
                    "std" not in segments
                    and "lambda" not in segments
                    and "Binder" not in segments
                ):
                    task_descriptors.add(value)
                    task_classes.add(class_path)
        match = TASK_REGISTRY_RE.match(value)
        if match:
            task_registry.add(match.group(1))
        if MANGLED_SYMBOL_RE.match(value):
            mangled_symbols.add(value)
    task_categories = {"boot": 0, "title": 0, "message": 0, "system": 0, "other": 0}
    for name in task_registry:
        task_categories[_task_category(name)] += 1
    path_templates = _path_template_candidates(unique_values)
    printf_templates = _printf_template_candidates(unique_values)
    templates = path_templates | printf_templates
    rtti = {
        "type_descriptor_count": len(rtti_descriptors),
        "task_descriptor_count": len(task_descriptors),
        "task_class_count": len(task_classes),
        "non_task_descriptor_count": len(rtti_descriptors) - len(task_descriptors),
        "descriptor_digest": _hash_strings(rtti_descriptors),
        "task_class_digest": _hash_strings(task_classes),
    }
    task_table = {
        "registry_count": len(task_registry),
        "category_counts": task_categories,
        "registry_digest": _hash_strings(task_registry),
    }
    resource_templates = {
        "template_count": len(templates),
        "path_template_count": len(path_templates),
        "printf_template_count": len(printf_templates),
        "template_digest": _hash_strings(templates),
    }
    decompile_extra = {
        "cxx_symbol_string_count": len(mangled_symbols),
        "cxx_symbol_digest": _hash_strings(mangled_symbols),
    }
    return rtti, task_table, resource_templates, decompile_extra


def summarize_strings(values, occurrences_by_encoding, window_count):
    unique_values = set(values)
    histogram = {
        "len_4_7": 0,
        "len_8_15": 0,
        "len_16_31": 0,
        "len_32_63": 0,
        "len_64_127": 0,
        "len_128_255": 0,
        "len_256_plus": 0,
    }
    for value in unique_values:
        length = len(value)
        if length < 8:
            histogram["len_4_7"] += 1
        elif length < 16:
            histogram["len_8_15"] += 1
        elif length < 32:
            histogram["len_16_31"] += 1
        elif length < 64:
            histogram["len_32_63"] += 1
        elif length < 128:
            histogram["len_64_127"] += 1
        elif length < 256:
            histogram["len_128_255"] += 1
        else:
            histogram["len_256_plus"] += 1
    return {
        "window_count": window_count,
        "min_length": MIN_STRING_LENGTH,
        "encodings": list(STRING_ENCODINGS),
        "total_occurrences": sum(occurrences_by_encoding.values()),
        "unique_count": len(unique_values),
        "occurrences_by_encoding": dict(sorted(occurrences_by_encoding.items())),
        "length_histogram": histogram,
        "digest": _hash_strings(unique_values),
    }


def validate_report(report):
    if not isinstance(report, dict):
        return False
    if report.get("schema") != SCHEMA:
        return False
    if report.get("tool") != EXPECTED_TOOL:
        return False
    input_section = report.get("input")
    if not isinstance(input_section, dict):
        return False
    if not isinstance(input_section.get("sha256"), str) or not re.fullmatch(
        r"[0-9a-f]{64}", input_section["sha256"]
    ):
        return False
    if not isinstance(input_section.get("bytes"), int) or input_section["bytes"] <= 0:
        return False
    resources = report.get("resources")
    if not isinstance(resources, dict):
        return False
    for key in (
        "resource_count",
        "type_count",
        "icon_group_count",
        "payload_count",
    ):
        if not isinstance(resources.get(key), int) or resources[key] < 0:
            return False
    if not isinstance(resources.get("types"), list) or not isinstance(
        resources.get("languages"), list
    ):
        return False
    if not isinstance(resources.get("resource_digest"), str):
        return False
    imports = report.get("imports")
    if not isinstance(imports, dict):
        return False
    for key in ("dll_count", "function_count", "named_function_count", "ordinal_function_count", "delay_import_count"):
        if not isinstance(imports.get(key), int) or imports[key] < 0:
            return False
    if not isinstance(imports.get("dlls"), list):
        return False
    strings = report.get("strings")
    if not isinstance(strings, dict):
        return False
    for key in ("window_count", "total_occurrences", "unique_count"):
        if not isinstance(strings.get(key), int) or strings[key] < 0:
            return False
    if not isinstance(strings.get("digest"), str):
        return False
    rtti = report.get("rtti")
    task_table = report.get("task_table")
    templates = report.get("resource_templates")
    clues = report.get("decompile_clues")
    for section in (rtti, task_table, templates, clues):
        if not isinstance(section, dict):
            return False
    if not isinstance(rtti.get("type_descriptor_count"), int):
        return False
    if not isinstance(task_table.get("registry_count"), int):
        return False
    if not isinstance(task_table.get("category_counts"), dict):
        return False
    if not isinstance(templates.get("template_count"), int):
        return False
    if clues.get("engine") != "ghidra" or clues.get("status") not in (
        "ok",
        "failed",
        "timeout",
        "skipped",
    ):
        return False
    if not isinstance(report.get("record_sha256"), str) or not re.fullmatch(
        r"[0-9a-f]{64}", report["record_sha256"]
    ):
        return False
    if not isinstance(report.get("summary"), str) or not report["summary"].startswith(
        "rea_audit_summary "
    ):
        return False
    return True


def build_summary_line(report):
    return (
        "rea_audit_summary "
        f"resources={report['resources']['resource_count']} "
        f"types={report['resources']['type_count']} "
        f"dlls={report['imports']['dll_count']} "
        f"imports={report['imports']['function_count']} "
        f"strings={report['strings']['unique_count']} "
        f"rtti={report['rtti']['type_descriptor_count']} "
        f"task_classes={report['rtti']['task_class_count']} "
        f"tasks={report['task_table']['registry_count']} "
        f"templates={report['resource_templates']['template_count']} "
        f"engine={report['decompile_clues']['status']} "
        f"digest={report['record_sha256'][:16]}"
    )


def audit_pe(pe_path, skip_engine=False, engine_timeout=ENGINE_TIMEOUT_SECONDS):
    input_sha = _file_sha256(pe_path)
    input_size = pe_path.stat().st_size

    resources_payload, resources_error = _run_rea(
        [
            "inspect-pe-resources",
            str(pe_path),
            "--json",
            "--detail",
            "complete",
            "--no-retain",
        ],
        STATIC_TIMEOUT_SECONDS,
    )
    if resources_error:
        raise AuditError(
            "resources audit failed: "
            + _rea_error_code(resources_payload, resources_error)
        )
    resources = parse_resources_envelope(resources_payload)
    if resources["artifact_sha256"] and resources["artifact_sha256"] != input_sha:
        raise AuditError("resources audit digest mismatch")
    if resources["artifact_bytes"] is not None and resources["artifact_bytes"] != input_size:
        raise AuditError("resources audit size mismatch")

    imports_payload, imports_error = _run_rea(
        [
            "inspect-pe-imports",
            str(pe_path),
            "--json",
            "--detail",
            "complete",
            "--no-retain",
        ],
        STATIC_TIMEOUT_SECONDS,
    )
    if imports_error:
        raise AuditError(
            "imports audit failed: " + _rea_error_code(imports_payload, imports_error)
        )
    imports = parse_imports_envelope(imports_payload)

    all_values = []
    occurrences_by_encoding = {}
    window_count = 0
    offset = 0
    while offset < input_size:
        if window_count >= MAX_STRING_WINDOWS:
            raise AuditError("string scan exceeded window limit")
        remaining = input_size - offset
        length = min(MAX_STRING_WINDOW, remaining)
        attempts = 0
        while True:
            attempts += 1
            if attempts > 8:
                raise AuditError("string scan could not fit a window")
            strings_payload, strings_error = _run_rea(
                [
                    "inspect-file-strings",
                    str(pe_path),
                    "--json",
                    "--detail",
                    "complete",
                    "--offset",
                    str(offset),
                    "--length",
                    str(length),
                    "--min-length",
                    str(MIN_STRING_LENGTH),
                    *[
                        item
                        for encoding in STRING_ENCODINGS
                        for item in ("--encodings", encoding)
                    ],
                    "--no-retain",
                ],
                STATIC_TIMEOUT_SECONDS,
            )
            if not strings_error:
                values, encodings, reported_counts, window_length = (
                    parse_strings_envelope(strings_payload)
                )
                all_values.extend(values)
                source_counts = reported_counts if reported_counts else encodings
                for encoding, count in source_counts.items():
                    occurrences_by_encoding[encoding] = (
                        occurrences_by_encoding.get(encoding, 0) + count
                    )
                actual_length = window_length if window_length and window_length > 0 else length
                offset += actual_length
                window_count += 1
                break
            adjusted = _window_from_error(strings_payload, length)
            if adjusted >= length:
                raise AuditError(
                    "string scan rejected: "
                    + _rea_error_code(strings_payload, strings_error)
                )
            length = adjusted

    strings_section = summarize_strings(
        all_values, occurrences_by_encoding, window_count
    )
    rtti, task_table, resource_templates, decompile_extra = classify_strings(all_values)

    if skip_engine:
        inspect_clue = parse_inspect_envelope(None, "skipped", None)
    else:
        inspect_payload, inspect_error = _run_rea(
            ["inspect", str(pe_path), "--json", "--no-retain"],
            engine_timeout,
        )
        if inspect_error == "timeout":
            inspect_clue = parse_inspect_envelope(None, "timeout", "timeout")
        elif inspect_error:
            inspect_clue = parse_inspect_envelope(
                inspect_payload, "failed", _rea_error_code(inspect_payload, inspect_error)
            )
        else:
            inspect_clue = parse_inspect_envelope(inspect_payload, "ok", None)
    decompile_clues = {
        **inspect_clue,
        **decompile_extra,
    }

    report = {
        "schema": SCHEMA,
        "tool": dict(EXPECTED_TOOL),
        "input": {
            "sha256": input_sha,
            "bytes": input_size,
            "format": resources["format"],
            "machine": resources["machine"],
            "architecture": imports["architecture"],
            "bits": imports["bits"],
        },
        "resources": {
            "resource_count": resources["resource_count"],
            "type_count": resources["type_count"],
            "icon_group_count": resources["icon_group_count"],
            "types": resources["types"],
            "languages": resources["languages"],
            "payload_count": resources["payload_count"],
            "resource_digest": resources["resource_digest"],
        },
        "imports": imports,
        "strings": strings_section,
        "rtti": rtti,
        "task_table": task_table,
        "resource_templates": resource_templates,
        "decompile_clues": decompile_clues,
    }
    body_json = _canonical_json(report)
    record_sha256 = _sha256_hex(body_json.encode("ascii"))
    report["record_sha256"] = record_sha256
    report["summary"] = build_summary_line(report)
    if not validate_report(report):
        raise AuditError("generated report failed schema validation")
    return report


def write_report(report, output_dir):
    out_dir = check_output_dir(output_dir)
    try:
        out_dir.mkdir(parents=True, exist_ok=True)
    except OSError as error:
        raise AuditError("cannot create output directory") from error
    filename = f"rea_audit_{report['input']['sha256'][:16]}.json"
    target = out_dir / filename
    text = json.dumps(report, sort_keys=True, indent=2, ensure_ascii=True) + "\n"
    temp_name = None
    try:
        with tempfile.NamedTemporaryFile(
            "w",
            encoding="utf-8",
            newline="\n",
            dir=str(out_dir),
            prefix=".rea_audit_",
            suffix=".tmp",
            delete=False,
        ) as handle:
            temp_name = handle.name
            handle.write(text)
        os.replace(temp_name, target)
        temp_name = None
    finally:
        if temp_name:
            try:
                os.unlink(temp_name)
            except OSError:
                pass
    return target


def _build_synthetic_report():
    resources_payload = {
        "normalized_result": {
            "artifact": {"sha256": "0" * 64, "bytes": 1024},
            "format": "pe32-plus",
            "machine": 34404,
            "resources": [
                {
                    "type": {"kind": "name", "name": "SYNTH_RES"},
                    "name": {"kind": "id", "id": 7},
                    "language": {"kind": "id", "id": 1033},
                    "payload": {"sha256": "a" * 64},
                }
            ],
            "icon_groups": [],
        }
    }
    imports_payload = {
        "normalized_result": {
            "architecture": "amd64",
            "bits": 64,
            "imphash": {"md5": "b" * 32},
            "imports": [
                {
                    "name": "SYNTH_DLL.dll",
                    "functions": [{"name": "SynthFunction"}, {"ordinal": 1}],
                }
            ],
            "delay_imports": [],
        }
    }
    strings_payload = {
        "normalized_result": {
            "window": {"offset": 0, "length": 1024},
            "encoding_counts": [{"encoding": "utf-8", "count": 7}],
            "strings": [
                {"value": "task::SynthTask", "encoding": "utf-8"},
                {"value": "task::TitleDemo", "encoding": "utf-8"},
                {"value": ".?AVcSynth@task@@", "encoding": "utf-8"},
                {"value": "SYNTH/first", "encoding": "utf-8"},
                {"value": "SYNTH/second", "encoding": "utf-8"},
                {"value": "synth_%04d.dat", "encoding": "utf-8"},
                {"value": "plain", "encoding": "utf-8"},
            ],
        }
    }
    inspect_payload = {
        "normalized_result": {
            "procedure_count": 12,
            "segment_count": 3,
            "string_count": 7,
        }
    }
    resources = parse_resources_envelope(resources_payload)
    imports = parse_imports_envelope(imports_payload)
    values, encodings, reported_counts, _ = parse_strings_envelope(strings_payload)
    strings = summarize_strings(values, reported_counts or encodings, 1)
    rtti, task_table, templates, extra = classify_strings(values)
    clues = {
        **parse_inspect_envelope(inspect_payload, "ok", None),
        **extra,
    }
    report = {
        "schema": SCHEMA,
        "tool": dict(EXPECTED_TOOL),
        "input": {
            "sha256": "1" * 64,
            "bytes": 1024,
            "format": resources["format"],
            "machine": resources["machine"],
            "architecture": imports["architecture"],
            "bits": imports["bits"],
        },
        "resources": {
            "resource_count": resources["resource_count"],
            "type_count": resources["type_count"],
            "icon_group_count": resources["icon_group_count"],
            "types": resources["types"],
            "languages": resources["languages"],
            "payload_count": resources["payload_count"],
            "resource_digest": resources["resource_digest"],
        },
        "imports": imports,
        "strings": strings,
        "rtti": rtti,
        "task_table": task_table,
        "resource_templates": templates,
        "decompile_clues": clues,
    }
    record_sha256 = _sha256_hex(_canonical_json(report).encode("ascii"))
    report["record_sha256"] = record_sha256
    report["summary"] = build_summary_line(report)
    return report


def _write_minimal_pe(path):
    dos = bytearray(0x40)
    dos[0:2] = b"MZ"
    struct.pack_into("<I", dos, 0x3C, 0x40)
    coff = struct.pack("<HHIIIHH", 0x8664, 1, 0, 0, 0, 0xF0, 0x22)
    optional = bytearray(0xF0)
    struct.pack_into("<H", optional, 0, 0x20B)
    path.write_bytes(bytes(dos) + b"PE\x00\x00" + coff + bytes(optional))


def run_self_test():
    script = str(Path(__file__).resolve())
    checks = []

    def check(name, condition, detail=""):
        if condition:
            checks.append((name, True, detail))
            print(f"{name}: passed")
        else:
            checks.append((name, False, detail))
            print(f"{name}: failed {detail}".rstrip(), file=sys.stderr)

    with tempfile.TemporaryDirectory(prefix="rea-audit-selftest-") as temp_root:
        temp = Path(temp_root)
        good_pe = temp / "synthetic.exe"
        _write_minimal_pe(good_pe)
        external_out = temp / "out"
        repo_root, tasks_root = repository_roots()

        repo_out = repo_root / ".shinki" / "_rea_audit_selftest_guard"
        tasks_out = tasks_root / "_rea_audit_selftest_guard"
        repo_proc = subprocess.run(
            [sys.executable, script, str(good_pe), str(repo_out)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        tasks_proc = subprocess.run(
            [sys.executable, script, str(good_pe), str(tasks_out)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
        check(
            "rea_audit_refuses_outputs_inside_repository",
            repo_proc.returncode == 2
            and tasks_proc.returncode == 2
            and "refus" in (repo_proc.stderr + tasks_proc.stderr).lower()
            and not repo_out.exists()
            and not tasks_out.exists(),
        )

        report = _build_synthetic_report()
        serialized = json.dumps(report, sort_keys=True, ensure_ascii=True)
        check(
            "rea_audit_json_schema",
            validate_report(report)
            and report["resources"]["resource_count"] == 1
            and report["imports"]["function_count"] == 2
            and report["strings"]["unique_count"] == 7
            and report["rtti"]["task_class_count"] == 1
            and report["task_table"]["registry_count"] == 2
            and report["resource_templates"]["template_count"] == 3
            and "SYNTH_RES" not in serialized
            and "SYNTH_DLL" not in serialized
            and "task::SynthTask" not in serialized,
        )

        malformed_variants = {
            "empty": b"",
            "text": b"not a portable executable",
            "mz_only": b"MZ" + b"\x00" * 62,
            "bad_signature": b"MZ" + b"\x00" * 58 + struct.pack("<I", 0x40)
            + b"PE\x00\x00" + b"\x00" * 100,
            "truncated": b"MZ" + b"\x00" * 58 + struct.pack("<I", 0x40),
        }
        malformed_ok = True
        for label, content in malformed_variants.items():
            bad = temp / f"malformed_{label}.bin"
            bad.write_bytes(content)
            out = temp / f"out_{label}"
            proc = subprocess.run(
                [sys.executable, script, str(bad), str(out)],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                check=False,
            )
            if proc.returncode != 2 or (out.exists() and any(out.iterdir())):
                malformed_ok = False
        check(
            "rea_audit_rejects_malformed_pe",
            malformed_ok,
        )

        guard_direct = False
        try:
            check_output_dir(repo_root / ".shinki")
            guard_direct = False
        except GuardError:
            guard_direct = True
        check(
            "rea_audit_path_guard_direct",
            guard_direct,
        )
    failed = [name for name, ok, _ in checks if not ok]
    if failed:
        print("rea_audit_self_test: failed", file=sys.stderr)
        return 1
    print("rea_audit_self_test: passed")
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Static PE audit wrapper over the REA CLI (external output only)."
    )
    parser.add_argument("pe", nargs="?", help="path to a PE executable")
    parser.add_argument(
        "output_dir", nargs="?", help="explicit external directory for report JSON"
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run offline path guard, schema and malformed PE self-tests",
    )
    parser.add_argument(
        "--skip-engine",
        action="store_true",
        help="skip the Ghidra-backed inventory call",
    )
    parser.add_argument(
        "--engine-timeout",
        type=float,
        default=ENGINE_TIMEOUT_SECONDS,
        help="timeout in seconds for the Ghidra-backed inventory call",
    )
    args = parser.parse_args(argv)
    if args.self_test:
        return run_self_test()
    if not args.pe or not args.output_dir:
        parser.print_usage(sys.stderr)
        return 2
    try:
        out_dir = check_output_dir(args.output_dir)
    except GuardError as error:
        print(f"rea_audit: {error}", file=sys.stderr)
        return 2
    pe_path = Path(args.pe).expanduser()
    if not pe_path.is_file():
        print("rea_audit: input is not a readable file", file=sys.stderr)
        return 2
    valid, _size = validate_pe_header(pe_path)
    if not valid:
        print("rea_audit: input rejected as malformed PE", file=sys.stderr)
        return 2
    try:
        report = audit_pe(
            pe_path,
            skip_engine=args.skip_engine,
            engine_timeout=args.engine_timeout,
        )
        write_report(report, out_dir)
    except GuardError as error:
        print(f"rea_audit: {error}", file=sys.stderr)
        return 2
    except AuditError as error:
        print(f"rea_audit: {error}", file=sys.stderr)
        return 1
    print(report["summary"])
    return 0


if __name__ == "__main__":
    sys.exit(main())
