#!/usr/bin/env python3
"""Replace the installed LUCA System core library with a fresh release build.

Manager validates the v2 core package before loading it: the manifest schema,
plugin id, version, runtime descriptor and Core ABI v4 fingerprint, every
payload digest in core.json, the product commit binding, the library header
and the manifest digest in install-receipt.json. Copying the DLL alone is
therefore rejected at load time. This helper mirrors those checks, copies the
built library into the package, rewrites the manifest (upgrading an older
legacy manifest fingerprint to Core ABI v4 and updating the library digest)
together with the receipt digest, and re-verifies the installed package.

Close the Manager before running it: the library stays mapped while a game is
open, and Manager caches the loaded package.
"""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from time import strftime
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[1]
LIBRARY_CRATE = "shinki-emu-core-shinki-emu-luca"
PACKAGE_STEM = "shinki_emu_core_luca"
PLUGIN_ID = "shinki.emu.luca"
FAMILY_ID = "luca-system"
MANIFEST = "core.json"
RECEIPT = "install-receipt.json"
PRODUCT_COMMIT = "source-commit.txt"
MANIFEST_SCHEMA = "shinki.emu.core_package.v2"
RECEIPT_SCHEMA = "shinki.emu.core_install.v1"
CORE_ABI = "shinki.emu.native.c.v4"
# Pre-v4 installed packages carry this legacy fingerprint in core.json. It is
# accepted only as input and rewritten to CORE_ABI; no other ABI value passes.
LEGACY_ABI = "shinki.emu.native.c.v3"
OFFICIAL_CORE_REPOSITORY = "https://project-shinkirou.github.io/data/shinkiemu/v2/"
MAX_MANIFEST_BYTES = 1024 * 1024
MAX_RECEIPT_BYTES = 16 * 1024
MAX_PACKAGE_ENTRIES = 8192
MAX_PACKAGE_PATH_BYTES = 512
MAX_PACKAGE_BYTES = 2 * 1024 * 1024 * 1024
MAX_IMPLEMENTATIONS = 128
MAX_RELEASE_SEQUENCE = 9007199254740991

SUPPORTED_TARGETS = frozenset({
    "wasm32-unknown-unknown",
    "x86_64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-linux-android",
    "aarch64-linux-android",
    "aarch64-apple-ios",
    "aarch64-apple-ios-sim",
    "x86_64-apple-ios",
    "aarch64-unknown-linux-ohos",
    "x86_64-unknown-linux-ohos",
})

HOST_TARGETS = {
    ("win32", "amd64"): "x86_64-pc-windows-msvc",
    ("win32", "x86_64"): "x86_64-pc-windows-msvc",
    ("darwin", "arm64"): "aarch64-apple-darwin",
    ("darwin", "aarch64"): "aarch64-apple-darwin",
    ("darwin", "x86_64"): "x86_64-apple-darwin",
    ("darwin", "amd64"): "x86_64-apple-darwin",
    ("linux", "x86_64"): "x86_64-unknown-linux-gnu",
    ("linux", "amd64"): "x86_64-unknown-linux-gnu",
}

DIGEST_RE = re.compile(r"^[0-9a-f]{64}$")
COMMIT_RE = re.compile(r"^[0-9a-f]{40}$")
SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)
GITHUB_REPO_RE = re.compile(
    r"^https://github\.com/([A-Za-z0-9._-]{1,100})/([A-Za-z0-9._-]{1,100})$"
)


class PackageError(Exception):
    pass


def platform_extension() -> str:
    if sys.platform == "win32":
        return "dll"
    if sys.platform == "darwin":
        return "dylib"
    return "so"


def library_filename() -> str:
    if sys.platform == "win32":
        return f"{PACKAGE_STEM}.dll"
    if sys.platform == "darwin":
        return f"lib{PACKAGE_STEM}.dylib"
    return f"lib{PACKAGE_STEM}.so"


def default_package() -> Path | None:
    appdata = os.environ.get("APPDATA")
    if not appdata:
        return None
    return Path(appdata) / "Shinkirou" / "ShinkiEMU" / "data" / "cores" / PACKAGE_STEM


def host_target() -> str | None:
    system = "linux" if sys.platform.startswith("linux") else sys.platform
    return HOST_TARGETS.get((system, platform.machine().lower()))


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _unique_pairs(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise PackageError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def _reject_constant(value):
    raise PackageError(f"invalid JSON constant: {value}")


def load_json(path: Path, limit: int, label: str):
    try:
        raw = path.read_bytes()
    except OSError as error:
        raise PackageError(f"cannot read {label}: {error.strerror or error}") from error
    if len(raw) > limit:
        raise PackageError(f"{label} exceeds package bounds")
    try:
        parsed = json.loads(
            raw.decode("utf-8"),
            object_pairs_hook=_unique_pairs,
            parse_constant=_reject_constant,
        )
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        raise PackageError(f"{label} is not valid JSON: {error}") from error
    return raw, parsed


def serialize_manifest(manifest: dict) -> bytes:
    return (json.dumps(manifest, indent=2, ensure_ascii=False) + "\n").encode("utf-8")


def is_digest(value) -> bool:
    return isinstance(value, str) and DIGEST_RE.fullmatch(value) is not None


def is_commit(value) -> bool:
    return isinstance(value, str) and COMMIT_RE.fullmatch(value) is not None


def is_dos_device(part: str) -> bool:
    base = part.split(".", 1)[0].rstrip(" ").upper()
    if base in {"CON", "PRN", "AUX", "NUL"}:
        return True
    return len(base) >= 2 and base[-1].isdigit() and base[:-1] in {"COM", "LPT"}


def validate_portable_path(path, label="package path", *, allow_manifest=False) -> list[str]:
    if not isinstance(path, str) or not path or len(path) > MAX_PACKAGE_PATH_BYTES:
        raise PackageError(f"invalid {label}")
    if any(ch in path for ch in ("\\", ":", "\0")) or path.startswith("/"):
        raise PackageError(f"invalid {label}: {path}")
    parts = path.split("/")
    for part in parts:
        if not part or part in (".", "..") or any(ord(ch) < 32 or ord(ch) == 127 for ch in part):
            raise PackageError(f"invalid {label}: {path}")
        if part.endswith((".", " ")) or any(ch in part for ch in '<>"|?*') or is_dos_device(part):
            raise PackageError(f"invalid {label}: {path}")
    root = parts[0].lower()
    if root == RECEIPT.lower():
        raise PackageError(f"reserved {label}: {path}")
    if root == MANIFEST.lower() and not (allow_manifest and path == MANIFEST):
        raise PackageError(f"reserved {label}: {path}")
    if root == PRODUCT_COMMIT.lower() and path != PRODUCT_COMMIT:
        raise PackageError(f"reserved {label}: {path}")
    return parts


class PathTable:
    def __init__(self):
        self._entries = {}

    def insert(self, path: str, *, allow_manifest: bool = False) -> None:
        parts = validate_portable_path(path, allow_manifest=allow_manifest)
        end = 0
        for part in parts:
            end += len(part)
            prefix = path[:end]
            leaf = end == len(path)
            folder = not leaf
            key = prefix.lower()
            entry = self._entries.get(key)
            if entry is None:
                entry = [prefix, folder, False]
                self._entries[key] = entry
            elif entry[0] != prefix or entry[1] != folder or (leaf and entry[2]):
                raise PackageError(f"duplicate or colliding package path: {path}")
            if leaf:
                entry[2] = True
            if len(self._entries) > MAX_PACKAGE_ENTRIES:
                raise PackageError("package path table exceeds bounds")
            end += 1


def is_stem(value: str) -> bool:
    return (
        isinstance(value, str)
        and bool(value)
        and not value.startswith(".")
        and all(ch.isascii() and (ch.isalnum() or ch in "_-.") for ch in value)
    )


def valid_slot(stem: str) -> bool:
    return (
        is_stem(stem)
        and stem == stem.lower()
        and not stem.endswith(".")
        and not stem.endswith(".old")
        and not stem.endswith(".remove")
        and not is_dos_device(stem)
    )


def is_packaged_library(name: str) -> bool:
    basename = name.rsplit("/", 1)[-1]
    stem, dot, extension = basename.rpartition(".")
    if not dot or extension.lower() not in ("dll", "so", "dylib"):
        return False
    normalized = f"{stem}.{platform_extension()}".lower()
    return normalized.startswith("shinki_emu_") or normalized.startswith("libshinki_emu_")


def is_core_id(value) -> bool:
    if not isinstance(value, str) or not value or len(value) > 128:
        return False
    if not all(ch.isascii() and (ch.isalnum() or ch in "._-") for ch in value):
        return False
    if ".." in value or value.endswith("."):
        return False
    stem = value.split(".", 1)[0]
    return not is_dos_device(stem)


def is_engine_family_id(value) -> bool:
    return (
        isinstance(value, str)
        and 0 < len(value) <= 64
        and "a" <= value[0] <= "z"
        and all(("a" <= ch <= "z") or ("0" <= ch <= "9") or ch == "-" for ch in value)
    )


def is_git_ref(value) -> bool:
    if not isinstance(value, str) or not value or len(value) > 256:
        return False
    if ".." in value or "@{" in value or value == "@" or value.endswith("."):
        return False
    for part in value.split("/"):
        if not part or part.startswith(".") or part.endswith(".lock"):
            return False
        if not all(ch.isascii() and (ch.isalnum() or ch in "._-+") for ch in part):
            return False
    return True


def repository_parts(value):
    if not isinstance(value, str):
        return None
    match = GITHUB_REPO_RE.fullmatch(value)
    if not match:
        return None
    owner, repo = match.groups()
    if owner in (".", "..") or repo in (".", "..") or repo.lower().endswith(".git"):
        return None
    return owner, repo


def identity_version(identity: dict) -> str:
    upstream = identity["upstream"]
    adapter = identity["adapter"]
    fields = [
        upstream["repo"],
        upstream["ref_kind"],
        upstream["ref_name"],
        upstream["commit"],
        adapter["repo"],
        adapter["branch"],
        adapter["commit"],
        str(identity["release_sequence"]),
    ]
    digest = hashlib.sha256(("\n".join(fields) + "\n").encode("ascii")).hexdigest()
    readable = "".join(
        ch.lower() if (ch.isascii() and ch.isalnum()) else "-"
        for ch in upstream["ref_name"][:16]
    )
    return f"{upstream['ref_kind']}-{readable}-{digest}"


def validate_identity(identity) -> str:
    if not isinstance(identity, dict) or set(identity) != {"upstream", "adapter", "release_sequence"}:
        raise PackageError("invalid manifest identity")
    upstream = identity["upstream"]
    adapter = identity["adapter"]
    if not isinstance(upstream, dict) or set(upstream) != {"repo", "ref_kind", "ref_name", "commit"}:
        raise PackageError("invalid manifest identity upstream")
    if not isinstance(adapter, dict) or set(adapter) != {"repo", "branch", "commit"}:
        raise PackageError("invalid manifest identity adapter")
    upstream_parts = repository_parts(upstream["repo"])
    if upstream_parts is None or upstream_parts[0].lower() == "project-shinkirou":
        raise PackageError("invalid manifest identity upstream repository")
    adapter_parts = repository_parts(adapter["repo"])
    if adapter_parts is None or adapter_parts[0] != "Project-Shinkirou":
        raise PackageError("invalid manifest identity adapter repository")
    if upstream["ref_kind"] not in ("tag", "branch"):
        raise PackageError("invalid manifest identity ref kind")
    if not is_git_ref(upstream["ref_name"]) or not is_git_ref(adapter["branch"]):
        raise PackageError("invalid manifest identity git ref")
    if not is_commit(upstream["commit"]) or not is_commit(adapter["commit"]):
        raise PackageError("invalid manifest identity commit")
    sequence = identity["release_sequence"]
    if type(sequence) is not int or not (1 <= sequence <= MAX_RELEASE_SEQUENCE):
        raise PackageError("invalid manifest identity release sequence")
    return identity_version(identity)


def validate_runtime(runtime) -> None:
    if not isinstance(runtime, dict) or set(runtime) != {
        "display_name",
        "target",
        "android_context",
        "implementations",
    }:
        raise PackageError("invalid runtime descriptor fields")
    display = runtime["display_name"]
    if (
        not isinstance(display, str)
        or not (1 <= len(display) <= 64)
        or not display.strip()
        or any(ord(ch) < 32 or ord(ch) == 127 for ch in display)
    ):
        raise PackageError("invalid runtime display name")
    target = runtime["target"]
    if not isinstance(target, str) or target not in SUPPORTED_TARGETS:
        raise PackageError(f"invalid runtime target: {target}")
    host = host_target()
    if host is not None and target != host:
        raise PackageError(f"runtime target does not match this host: {target}")
    context = runtime["android_context"]
    if context not in ("optional", "required"):
        raise PackageError("invalid runtime Android context")
    if context == "required" and not target.endswith("-android"):
        raise PackageError("runtime Android context requires an Android target")
    implementations = runtime["implementations"]
    if not isinstance(implementations, list) or not (1 <= len(implementations) <= MAX_IMPLEMENTATIONS):
        raise PackageError("invalid runtime implementations")
    previous = None
    known_family = False
    for item in implementations:
        if not isinstance(item, dict) or set(item) != {"plugin_id", "family_id"}:
            raise PackageError("invalid runtime implementation fields")
        plugin_id = item["plugin_id"]
        family_id = item["family_id"]
        if not is_core_id(plugin_id) or not is_engine_family_id(family_id):
            raise PackageError("invalid runtime implementation")
        if previous is not None and not (previous < plugin_id):
            raise PackageError("runtime implementations are unordered or duplicated")
        previous = plugin_id
        if family_id == FAMILY_ID:
            known_family = True
    if not known_family:
        raise PackageError(f"runtime does not declare the {FAMILY_ID} family")


def manifest_stem(manifest: dict) -> str:
    return Path(manifest["library"]).stem.lower()


def validate_manifest(manifest, *, allow_legacy_abi: bool = False):
    required = {"schema", "plugin_id", "library", "version", "abi", "files", "runtime"}
    if not isinstance(manifest, dict):
        raise PackageError("core manifest is not an object")
    keys = set(manifest)
    if not required <= keys or not keys <= required | {"identity"}:
        raise PackageError("core manifest fields do not match the v2 schema")
    if manifest["schema"] != MANIFEST_SCHEMA:
        raise PackageError(f"manifest schema is not {MANIFEST_SCHEMA}")
    if manifest["plugin_id"] != PLUGIN_ID or not is_core_id(manifest["plugin_id"]):
        raise PackageError(f"manifest plugin_id is not {PLUGIN_ID}")
    allowed_abi = {CORE_ABI}
    if allow_legacy_abi:
        allowed_abi.add(LEGACY_ABI)
    if manifest["abi"] not in allowed_abi:
        raise PackageError(f"manifest abi is not {CORE_ABI}")
    identity = manifest.get("identity")
    if identity is None:
        version = manifest["version"]
        if (
            not isinstance(version, str)
            or len(version) > 64
            or SEMVER_RE.fullmatch(version) is None
            or version == "0.0.0-local"
        ):
            raise PackageError("invalid product version")
    else:
        if manifest["version"] != validate_identity(identity):
            raise PackageError("manifest version does not match identity")
    validate_runtime(manifest["runtime"])
    library = manifest["library"]
    if (
        not isinstance(library, str)
        or not library
        or "/" in library
        or "\\" in library
        or not is_packaged_library(library)
    ):
        raise PackageError("manifest library is not a packaged core library")
    if not valid_slot(manifest_stem(manifest)):
        raise PackageError("manifest library stem is not a valid package slot")
    files = manifest["files"]
    if not isinstance(files, list) or not files or len(files) >= MAX_PACKAGE_ENTRIES:
        raise PackageError("manifest files are invalid or exceed package bounds")
    paths = PathTable()
    seen = set()
    has_library = False
    commit_record = None
    has_license = False
    for record in files:
        if not isinstance(record, dict) or set(record) != {"path", "sha256"}:
            raise PackageError("invalid manifest file record fields")
        path = record["path"]
        paths.insert(path)
        if path.lower() in seen:
            raise PackageError(f"duplicate manifest file path: {path}")
        seen.add(path.lower())
        if not is_digest(record["sha256"]):
            raise PackageError(f"invalid file digest for {path}")
        if path == library:
            has_library = True
        elif is_packaged_library(path):
            raise PackageError(f"unexpected packaged library entry: {path}")
        if path == PRODUCT_COMMIT:
            commit_record = record
        if path.startswith("licenses/"):
            has_license = True
    if not has_library:
        raise PackageError("manifest has no entry for the core library")
    if not has_license:
        raise PackageError("manifest has no license evidence")
    if identity is None and commit_record is None:
        raise PackageError("product manifest has no source commit record")
    if identity is not None and commit_record is not None:
        raise PackageError("fork manifest must not contain a product source commit")


def validate_source(source) -> None:
    if source in ("local", "official"):
        return
    if isinstance(source, dict) and set(source) == {"third_party"}:
        raw = source["third_party"]
        if not isinstance(raw, str) or len(raw) > 2048 or not raw.startswith("https://"):
            raise PackageError("invalid install source URL")
        if any(ord(ch) <= 32 or ord(ch) == 127 or ch == "\\" for ch in raw):
            raise PackageError("invalid install source URL")
        if "?" in raw or "#" in raw or raw == OFFICIAL_CORE_REPOSITORY:
            raise PackageError("invalid install source URL")
        parts = urlsplit(raw)
        if not parts.netloc or not parts.path.endswith("/"):
            raise PackageError("install source URL is not canonical")
        return
    raise PackageError("invalid install source")


def validate_receipt(receipt, manifest: dict, manifest_bytes: bytes, directory: Path) -> None:
    required = {
        "schema",
        "source",
        "plugin_id",
        "version",
        "archive_sha256",
        "stem",
        "manifest_sha256",
    }
    if not isinstance(receipt, dict):
        raise PackageError("install receipt is not an object")
    keys = set(receipt)
    if not required <= keys or not keys <= required | {"replaces"}:
        raise PackageError("install receipt fields are invalid")
    if receipt["schema"] != RECEIPT_SCHEMA:
        raise PackageError(f"receipt schema is not {RECEIPT_SCHEMA}")
    validate_source(receipt["source"])
    if receipt["plugin_id"] != manifest["plugin_id"]:
        raise PackageError("receipt plugin_id does not match manifest")
    if receipt["version"] != manifest["version"]:
        raise PackageError("receipt version does not match manifest")
    stem = manifest_stem(manifest)
    if receipt["stem"] != stem:
        raise PackageError("receipt stem does not match manifest library")
    if receipt["stem"] != directory.name:
        raise PackageError(f"package directory name is not {receipt['stem']}")
    if not is_digest(receipt["archive_sha256"]):
        raise PackageError("receipt archive_sha256 is invalid")
    if not is_digest(receipt["manifest_sha256"]):
        raise PackageError("receipt manifest_sha256 is invalid")
    if receipt["manifest_sha256"] != hashlib.sha256(manifest_bytes).hexdigest():
        raise PackageError("receipt manifest_sha256 does not match core.json")
    if receipt["source"] != "local" and manifest["version"] == "0.0.0-local":
        raise PackageError("non-local install cannot use a local version")
    if "replaces" in receipt:
        previous = receipt["replaces"]
        if not isinstance(previous, dict) or set(previous) != {
            "stem",
            "source",
            "archive_sha256",
            "manifest_sha256",
        }:
            raise PackageError("invalid receipt replacement record")
        validate_source(previous["source"])
        if (
            not valid_slot(previous["stem"])
            or not is_digest(previous["archive_sha256"])
            or not is_digest(previous["manifest_sha256"])
        ):
            raise PackageError("invalid receipt replacement record")


def check_library_header(path: Path, target: str) -> None:
    try:
        with path.open("rb") as handle:
            header = handle.read(64 * 1024)
    except OSError as error:
        raise PackageError(f"cannot read core library: {error.strerror or error}") from error
    arch = (
        "x86_64"
        if target.startswith("x86_64")
        else "aarch64"
        if target.startswith("aarch64")
        else None
    )
    extension = platform_extension()
    if extension == "dll":
        if len(header) < 64 or header[:2] != b"MZ":
            raise PackageError("core library is not a PE image")
        offset = struct.unpack_from("<I", header, 0x3C)[0]
        if offset + 24 > len(header) or header[offset:offset + 4] != b"PE\0\0":
            raise PackageError("core library has no PE header")
        machine = struct.unpack_from("<H", header, offset + 4)[0]
        characteristics = struct.unpack_from("<H", header, offset + 22)[0]
        expected = {"x86_64": 0x8664, "aarch64": 0xAA64}.get(arch)
        if expected is None or machine != expected or not (characteristics & 0x2000):
            raise PackageError("core library architecture or PE type is incompatible")
    elif extension == "so":
        if len(header) < 64 or header[:7] != b"\x7fELF\x02\x01\x01":
            raise PackageError("core library is not an ELF64 little-endian image")
        e_type = struct.unpack_from("<H", header, 16)[0]
        e_machine = struct.unpack_from("<H", header, 18)[0]
        e_version = struct.unpack_from("<I", header, 20)[0]
        e_ehsize = struct.unpack_from("<H", header, 52)[0]
        expected = {"x86_64": 62, "aarch64": 183}.get(arch)
        if (
            expected is None
            or e_type != 3
            or e_machine != expected
            or e_version != 1
            or e_ehsize != 64
        ):
            raise PackageError("core library architecture or ELF type is incompatible")
    else:
        if len(header) < 32:
            raise PackageError("core library is not a Mach-O image")
        magic = struct.unpack_from("<I", header, 0)[0]
        cputype = struct.unpack_from("<I", header, 4)[0]
        filetype = struct.unpack_from("<I", header, 12)[0]
        expected = {"x86_64": 0x01000007, "aarch64": 0x0100000C}.get(arch)
        if magic != 0xFEEDFACF or expected is None or cputype != expected or filetype != 6:
            raise PackageError("core library architecture or Mach-O type is incompatible")


def verify_package(directory: Path, *, allow_legacy_abi: bool = False) -> None:
    directory = Path(directory)
    if not directory.is_dir() or directory.is_symlink():
        raise PackageError(f"not an installed core package: {directory}")
    manifest_path = directory / MANIFEST
    receipt_path = directory / RECEIPT
    for sidecar in (manifest_path, receipt_path):
        if sidecar.is_symlink() or not sidecar.is_file():
            raise PackageError(f"missing package sidecar: {sidecar.name}")
        metadata = sidecar.lstat()
        if getattr(metadata, "st_file_attributes", 0) & 0x400:
            raise PackageError(f"package sidecar is a reparse point: {sidecar.name}")
    manifest_bytes, manifest = load_json(manifest_path, MAX_MANIFEST_BYTES, MANIFEST)
    _, receipt = load_json(receipt_path, MAX_RECEIPT_BYTES, RECEIPT)
    validate_manifest(manifest, allow_legacy_abi=allow_legacy_abi)
    validate_receipt(receipt, manifest, manifest_bytes, directory)
    expected = {record["path"]: record for record in manifest["files"]}
    seen_paths = set()
    total = 0
    examined = 0
    stack = [("", directory)]
    while stack:
        prefix, current = stack.pop()
        try:
            entries = sorted(os.scandir(current), key=lambda entry: entry.name)
        except OSError as error:
            raise PackageError(f"cannot scan package directory: {error.strerror or error}") from error
        for entry in entries:
            examined += 1
            if examined > MAX_PACKAGE_ENTRIES:
                raise PackageError("package directory exceeds entry bounds")
            relative = entry.name if not prefix else f"{prefix}/{entry.name}"
            if len(relative) > MAX_PACKAGE_PATH_BYTES:
                raise PackageError(f"package path exceeds bounds: {relative}")
            try:
                metadata = entry.stat(follow_symlinks=False)
            except OSError as error:
                raise PackageError(f"cannot inspect package entry: {relative}") from error
            if entry.is_symlink() or (getattr(metadata, "st_file_attributes", 0) & 0x400):
                raise PackageError(f"package entry is a link or reparse point: {relative}")
            if entry.is_dir(follow_symlinks=False):
                folder_prefix = f"{relative}/"
                if not any(path.startswith(folder_prefix) for path in expected):
                    raise PackageError(f"unexpected package directory: {relative}")
                stack.append((relative, entry.path))
                continue
            if not entry.is_file(follow_symlinks=False):
                raise PackageError(f"unexpected package entry: {relative}")
            if relative in (MANIFEST, RECEIPT):
                continue
            record = expected.get(relative)
            if record is None:
                raise PackageError(f"unexpected file in package: {relative}")
            total += metadata.st_size
            if total > MAX_PACKAGE_BYTES:
                raise PackageError("package contents exceed bounds")
            path = directory / relative
            if relative == PRODUCT_COMMIT:
                try:
                    data = path.read_bytes()
                except OSError as error:
                    raise PackageError(f"cannot read product source commit: {error.strerror or error}") from error
                if len(data) != 40 or not is_commit(data.decode("ascii", "replace")):
                    raise PackageError("invalid product source commit record")
                if hashlib.sha256(data).hexdigest() != record["sha256"]:
                    raise PackageError("digest mismatch: source-commit.txt")
            elif sha256_file(path) != record["sha256"]:
                raise PackageError(f"digest mismatch: {relative}")
            seen_paths.add(relative)
    if seen_paths != set(expected):
        missing = sorted(set(expected) - seen_paths)
        raise PackageError("missing package files: " + ", ".join(missing))
    check_library_header(directory / manifest["library"], manifest["runtime"]["target"])


def install_package(directory: Path, library: Path, *, backup: bool = False):
    directory = Path(directory).resolve()
    library = Path(library).resolve()
    if not directory.is_dir() or directory.is_symlink():
        raise PackageError(f"not an installed core package: {directory}")
    manifest_path = directory / MANIFEST
    receipt_path = directory / RECEIPT
    if not manifest_path.is_file() or not receipt_path.is_file():
        raise PackageError(f"not an installed core package: {directory}")
    # Validate the complete existing package first so a broken package is
    # never rewritten; the legacy ABI fingerprint is the only accepted input.
    verify_package(directory, allow_legacy_abi=True)
    if not library.is_file():
        raise PackageError(f"missing built library: {library}")
    _, manifest = load_json(manifest_path, MAX_MANIFEST_BYTES, MANIFEST)
    _, receipt = load_json(receipt_path, MAX_RECEIPT_BYTES, RECEIPT)
    name = manifest["library"]
    target = directory / name
    if backup:
        backup_dir = directory.with_name(f"{directory.name}.bak-{strftime('%Y%m%d-%H%M%S')}")
        shutil.copytree(directory, backup_dir)
        print(f"backup: {backup_dir}")
    try:
        shutil.copyfile(library, target)
    except PermissionError as error:
        raise PackageError(
            f"cannot replace {target}: close the Manager and any running game first"
        ) from error
    except OSError as error:
        raise PackageError(f"cannot replace {target}: {error.strerror or error}") from error
    digest = sha256_file(target)
    manifest["abi"] = CORE_ABI
    for record in manifest["files"]:
        if record["path"] == name:
            record["sha256"] = digest
    manifest_bytes = serialize_manifest(manifest)
    manifest_path.write_bytes(manifest_bytes)
    receipt["manifest_sha256"] = hashlib.sha256(manifest_bytes).hexdigest()
    receipt_path.write_text(
        json.dumps(receipt, separators=(",", ":"), ensure_ascii=False),
        encoding="utf-8",
    )
    verify_package(directory, allow_legacy_abi=False)
    return target, digest, receipt["manifest_sha256"]


def _synthetic_library() -> bytes:
    arch = "aarch64" if platform.machine().lower() in ("arm64", "aarch64") else "x86_64"
    extension = platform_extension()
    if extension == "dll":
        data = bytearray(512)
        data[:2] = b"MZ"
        struct.pack_into("<I", data, 0x3C, 0x80)
        data[0x80:0x84] = b"PE\0\0"
        struct.pack_into("<H", data, 0x84, 0x8664 if arch == "x86_64" else 0xAA64)
        struct.pack_into("<H", data, 0x96, 0x2000)
        return bytes(data)
    if extension == "dylib":
        data = bytearray(64)
        struct.pack_into("<I", data, 0, 0xFEEDFACF)
        struct.pack_into("<I", data, 4, 0x01000007 if arch == "x86_64" else 0x0100000C)
        struct.pack_into("<I", data, 12, 6)
        return bytes(data)
    data = bytearray(64)
    data[:7] = b"\x7fELF\x02\x01\x01"
    struct.pack_into("<H", data, 16, 3)
    struct.pack_into("<H", data, 18, 62 if arch == "x86_64" else 183)
    struct.pack_into("<I", data, 20, 1)
    struct.pack_into("<H", data, 52, 64)
    return bytes(data)


def _make_package(
    root: Path,
    case: str,
    *,
    abi: str = CORE_ABI,
    identity: dict | None = None,
    version: str | None = None,
    runtime: dict | None = None,
    extra_files: dict | None = None,
    library_bytes: bytes | None = None,
    include_commit: bool = True,
    include_license: bool = True,
    after=None,
) -> Path:
    target = host_target() or "x86_64-pc-windows-msvc"
    library = library_filename()
    stem = Path(library).stem.lower()
    directory = root / case / stem
    directory.mkdir(parents=True)
    if runtime is None:
        runtime = {
            "display_name": "LUCA System",
            "target": target,
            "android_context": "optional",
            "implementations": [{"plugin_id": PLUGIN_ID, "family_id": FAMILY_ID}],
        }
    if identity is None and version is None:
        version = "0.1.0"
    contents = {
        library: _synthetic_library() if library_bytes is None else library_bytes,
    }
    if include_license:
        contents["licenses/shinki.emu.luca/LICENSE-MIT"] = b"MIT\n"
    if include_commit and identity is None:
        contents[PRODUCT_COMMIT] = b"a" * 40
    contents.update(extra_files or {})
    files = []
    for path in sorted(contents):
        file_path = directory / path
        file_path.parent.mkdir(parents=True, exist_ok=True)
        file_path.write_bytes(contents[path])
        files.append({"path": path, "sha256": hashlib.sha256(contents[path]).hexdigest()})
    manifest = {
        "schema": MANIFEST_SCHEMA,
        "plugin_id": PLUGIN_ID,
        "library": library,
        "version": version,
        "abi": abi,
        "files": files,
        "runtime": runtime,
    }
    if identity is not None:
        manifest["identity"] = identity
    receipt = {
        "schema": RECEIPT_SCHEMA,
        "source": "local",
        "plugin_id": PLUGIN_ID,
        "version": version,
        "archive_sha256": "b" * 64,
        "stem": stem,
        "manifest_sha256": None,
    }
    if after is not None:
        after(directory, manifest, receipt)
    manifest_bytes = serialize_manifest(manifest)
    (directory / MANIFEST).write_bytes(manifest_bytes)
    if receipt.get("manifest_sha256") is None:
        receipt["manifest_sha256"] = hashlib.sha256(manifest_bytes).hexdigest()
    (directory / RECEIPT).write_text(
        json.dumps(receipt, separators=(",", ":"), ensure_ascii=False),
        encoding="utf-8",
    )
    return directory


def run_self_test() -> int:
    checks = []

    def check(name, condition, detail=""):
        if condition:
            checks.append((name, True))
            print(f"{name}: passed")
        else:
            checks.append((name, False))
            print(f"{name}: failed {detail}".rstrip(), file=sys.stderr)

    def snapshot(directory: Path):
        return {
            path.relative_to(directory).as_posix(): path.read_bytes()
            for path in sorted(directory.rglob("*"))
            if path.is_file()
        }

    def rejects(action) -> bool:
        try:
            action()
        except PackageError:
            return True
        return False

    with tempfile.TemporaryDirectory(prefix="luca-install-selftest-") as temp_root:
        temp = Path(temp_root)
        built = temp / "built-library.bin"
        first_bytes = _synthetic_library() + b"release-1"
        built.write_bytes(first_bytes)

        legacy = _make_package(temp, "legacy-upgrade", abi=LEGACY_ABI)
        target, digest, manifest_sha = install_package(legacy, built)
        manifest = json.loads((legacy / MANIFEST).read_text(encoding="utf-8"))
        receipt = json.loads((legacy / RECEIPT).read_text(encoding="utf-8"))
        manifest_bytes = (legacy / MANIFEST).read_bytes()
        ok = (
            manifest["abi"] == CORE_ABI
            and manifest_sha == receipt["manifest_sha256"] == hashlib.sha256(manifest_bytes).hexdigest()
            and digest == hashlib.sha256(first_bytes).hexdigest()
            and target == legacy / manifest["library"]
            and (legacy / manifest["library"]).read_bytes() == first_bytes
            and all(sha256_file(legacy / e["path"]) == e["sha256"] for e in manifest["files"])
        )
        second_bytes = _synthetic_library() + b"release-2"
        built.write_bytes(second_bytes)
        _, digest2, manifest_sha2 = install_package(legacy, built)
        manifest2 = json.loads((legacy / MANIFEST).read_text(encoding="utf-8"))
        receipt2 = json.loads((legacy / RECEIPT).read_text(encoding="utf-8"))
        manifest2_bytes = (legacy / MANIFEST).read_bytes()
        try:
            verify_package(legacy, allow_legacy_abi=False)
            verified = True
        except PackageError:
            verified = False
        ok = ok and verified and (
            manifest2["abi"] == CORE_ABI
            and manifest_sha2 == receipt2["manifest_sha256"]
            == hashlib.sha256(manifest2_bytes).hexdigest()
            and digest2 == hashlib.sha256(second_bytes).hexdigest()
            and (legacy / manifest2["library"]).read_bytes() == second_bytes
            and all(sha256_file(legacy / e["path"]) == e["sha256"] for e in manifest2["files"])
        )
        check("local_install_preserves_v4_manifest_digests_and_abi", ok)

        for label, value in (("v5", "shinki.emu.native.c.v5"), ("empty", "")):
            package = _make_package(temp, f"bad-abi-{label}", abi=value)
            before = snapshot(package)
            check(
                f"install_rejects_wrong_abi_{label}",
                rejects(lambda: install_package(package, built)) and snapshot(package) == before,
            )
        package = _make_package(
            temp, "bad-abi-missing", after=lambda d, m, r: m.pop("abi")
        )
        before = snapshot(package)
        check(
            "install_rejects_wrong_abi_missing",
            rejects(lambda: install_package(package, built)) and snapshot(package) == before,
        )

        package = _make_package(temp, "digest-mismatch")
        (package / "licenses" / "shinki.emu.luca" / "LICENSE-MIT").write_bytes(b"tampered\n")
        check("install_rejects_digest_mismatch", rejects(lambda: install_package(package, built)))

        package = _make_package(temp, "missing-file")
        (package / PRODUCT_COMMIT).unlink()
        check("install_rejects_missing_file", rejects(lambda: install_package(package, built)))

        package = _make_package(temp, "extra-file")
        (package / "unexpected.bin").write_bytes(b"extra")
        check("install_rejects_unexpected_file", rejects(lambda: install_package(package, built)))

        package = _make_package(
            temp,
            "receipt-mismatch",
            after=lambda d, m, r: r.__setitem__("manifest_sha256", "c" * 64),
        )
        check("install_rejects_receipt_manifest_mismatch", rejects(lambda: install_package(package, built)))

        package = _make_package(temp, "bad-commit", include_commit=False, extra_files={PRODUCT_COMMIT: b"A" * 40})
        check("install_rejects_invalid_source_commit", rejects(lambda: install_package(package, built)))
        package = _make_package(temp, "missing-commit", include_commit=False)
        check("install_rejects_missing_source_commit", rejects(lambda: install_package(package, built)))
        package = _make_package(temp, "missing-license", include_license=False)
        check("install_rejects_missing_license", rejects(lambda: install_package(package, built)))

        package = _make_package(
            temp,
            "bad-runtime-family",
            runtime={
                "display_name": "LUCA System",
                "target": host_target() or "x86_64-pc-windows-msvc",
                "android_context": "optional",
                "implementations": [{"plugin_id": PLUGIN_ID, "family_id": "unknown-engine"}],
            },
        )
        check("install_rejects_unknown_runtime_family", rejects(lambda: install_package(package, built)))
        other_target = (
            "x86_64-unknown-linux-gnu" if sys.platform == "win32" else "x86_64-pc-windows-msvc"
        )
        package = _make_package(
            temp,
            "bad-runtime-target",
            runtime={
                "display_name": "LUCA System",
                "target": other_target,
                "android_context": "optional",
                "implementations": [{"plugin_id": PLUGIN_ID, "family_id": FAMILY_ID}],
            },
        )
        check("install_rejects_mismatched_runtime_target", rejects(lambda: install_package(package, built)))

        package = _make_package(temp, "bad-library-header", library_bytes=b"not a dynamic library")
        check("install_rejects_invalid_library_header", rejects(lambda: install_package(package, built)))

        identity = {
            "upstream": {
                "repo": "https://github.com/example/engine",
                "ref_kind": "tag",
                "ref_name": "v1.2.3",
                "commit": "d" * 40,
            },
            "adapter": {
                "repo": "https://github.com/Project-Shinkirou/shinki-emu-luca",
                "branch": "main",
                "commit": "e" * 40,
            },
            "release_sequence": 1,
        }
        fork_version = identity_version(identity)
        package = _make_package(temp, "fork-identity", identity=identity, version=fork_version)
        try:
            install_package(package, built)
            fork_manifest = json.loads((package / MANIFEST).read_text(encoding="utf-8"))
            fork_ok = fork_manifest["abi"] == CORE_ABI and fork_manifest["version"] == fork_version
        except PackageError:
            fork_ok = False
        check("install_accepts_fork_identity_without_product_commit", fork_ok)

    failed = [name for name, ok in checks if not ok]
    if failed:
        print("local_install_self_test: failed", file=sys.stderr)
        return 1
    print("local_install_self_test: passed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--package",
        type=Path,
        default=default_package(),
        help="installed core package directory (default: Manager's cores/%s)" % PACKAGE_STEM,
    )
    parser.add_argument(
        "--library",
        type=Path,
        default=ROOT / "target" / "release" / library_filename(),
        help="built core library to install",
    )
    parser.add_argument(
        "--build",
        action="store_true",
        help="run cargo build --locked --release for the core library before installing",
    )
    parser.add_argument(
        "--backup",
        action="store_true",
        help="copy the current package to a timestamped sibling directory first",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="run offline manifest, ABI, digest and package validation self-tests",
    )
    args = parser.parse_args()

    if args.self_test:
        return run_self_test()
    if args.package is None:
        parser.error("set APPDATA or pass --package")
    if args.build:
        subprocess.run(
            ["cargo", "build", "--locked", "--release", "-p", LIBRARY_CRATE],
            cwd=ROOT,
            check=True,
        )
    try:
        target, digest, manifest_sha = install_package(
            args.package, args.library, backup=args.backup
        )
    except PackageError as error:
        print(f"install-local: {error}", file=sys.stderr)
        return 1
    print(f"installed: {target}")
    print(f"library sha256:  {digest}")
    print(f"manifest sha256: {manifest_sha}")
    print("package verified: close and reopen the Manager to load the new library")
    return 0


if __name__ == "__main__":
    sys.exit(main())
