#!/usr/bin/env python3
"""Read-only oracle checks for native save records and container digests.

The probe validates the two recorded native save metadata layouts and the two
digest-bearing container layouts against the original programs' acceptance
rules, without embedding sample bytes, work names or local paths.  It also
drives an existing `luca_probe native-write` binary twice into temporary
directories to verify deterministic round-trips and to separate imported
records from the old blank default metadata while checking a generated
new-slot record (runtime title plus legal date) against the original rules.

Usage:
    reverse_probe.py self-test
    reverse_probe.py check-info --info PATH [--title TEXT] [--now-year YEAR]
    reverse_probe.py check-container --dat PATH
    reverse_probe.py analyze --dir DIR [--now-year YEAR] [--title TEXT]
    reverse_probe.py audit --dir DIR
    reverse_probe.py default-info
    reverse_probe.py oracle --probe PATH --source-dir DIR [--now-year YEAR]

All emitted JSON is deterministic and contains counts, booleans, reason names
and truncated SHA-256 digests only; sample titles and paths are never printed.
"""

import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
import zlib

SCHEMA = "luca.reverse-probe.v1"

INFO_FILE_LEN = 1300
INFO_DECLARED_LEN = 1296
INFO_TEXT_FIELD_LENS = (128, 128, 1024)
INFO_TRAILER_LEN = 16

EXTENDED_INFO_FILE_LEN = 3632
EXTENDED_INFO_HASH_LEN = 8
EXTENDED_INFO_HEADER_LEN = 14
EXTENDED_INFO_TAIL_LEN = 20
EXTENDED_INFO_VERSION = 2
EXTENDED_INFO_GROUP_COUNT = 3
EXTENDED_INFO_FIELD_CAPACITIES = (128, 128, 1024, 128, 128, 1024, 1024)

SAVEDATA_MAGIC = b"SAVEDATA\x00"
LZW_TAG = b"LZW\x00"
RAW_TAG = b"\x00\x00\x00\x00"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
MAX_LZW_BLOCKS = 1024
MAX_LZW_RAW = 64 * 1024 * 1024
BODY_HEADER_SEGMENTS = 10
BODY_SCRIPT_STRINGS = 4
BODY_SCRIPT_FRAME_SLOTS = 8
BODY_SCRIPT_MARKER = 8
BODY_HISTORY_MAX_SLICES = 60
BODY_XXH64_VERSION_MAX = 32
BODY_XXH64_SCRIPT_STRINGS = 21
BODY_XXH64_SCRIPT_STRINGS_OFFSET = 0x9A2
BODY_XXH64_MAIN_TAIL_LEN = 1905
BODY_XXH64_QUEUE_RECORD_LEN = 3924
BODY_XXH64_QUEUE_RECORDS = 2
BODY_MAX_STRING_BYTES = 8192
DATA_SLOT_RE = re.compile(r"^data(\d{3})\.dat$", re.IGNORECASE)
INFO_SLOT_RE = re.compile(r"^data(\d{3})\.info$", re.IGNORECASE)
THM_SLOT_RE = re.compile(r"^data(\d{3})\.thm$", re.IGNORECASE)

XXH64_P1 = 11400714785074694791
XXH64_P2 = 14029467366897019727
XXH64_P3 = 1609587929392839161
XXH64_P4 = 9650029242287828579
XXH64_P5 = 2870177450012600261
MASK64 = (1 << 64) - 1


class ProbeError(Exception):
    pass


def _short_hash(data):
    return hashlib.sha256(data).hexdigest()[:16]


def _canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True)


def _emit(value):
    print(_canonical(value))


def _u16(data, offset):
    return struct.unpack_from("<H", data, offset)[0]


def _u32(data, offset):
    return struct.unpack_from("<I", data, offset)[0]


def _u24(data, offset):
    return int.from_bytes(data[offset : offset + 3], "little")


def _rotl64(value, shift):
    return ((value << shift) | (value >> (64 - shift))) & MASK64


def _xxh64_round(accumulator, lane):
    accumulator = (accumulator + lane * XXH64_P2) & MASK64
    accumulator = _rotl64(accumulator, 31)
    return (accumulator * XXH64_P1) & MASK64


def _xxh64_merge(accumulator, value):
    accumulator ^= _xxh64_round(0, value)
    return (accumulator * XXH64_P1 + XXH64_P4) & MASK64


def xxh64(data, seed=0):
    """Return the unsigned 64-bit XXH64 digest for bytes-like `data`."""
    data = bytes(data)
    length = len(data)
    at = 0
    if length >= 32:
        v1 = (seed + XXH64_P1 + XXH64_P2) & MASK64
        v2 = (seed + XXH64_P2) & MASK64
        v3 = seed & MASK64
        v4 = (seed - XXH64_P1) & MASK64
        limit = length - 32
        while at <= limit:
            v1 = _xxh64_round(v1, int.from_bytes(data[at : at + 8], "little"))
            v2 = _xxh64_round(v2, int.from_bytes(data[at + 8 : at + 16], "little"))
            v3 = _xxh64_round(v3, int.from_bytes(data[at + 16 : at + 24], "little"))
            v4 = _xxh64_round(v4, int.from_bytes(data[at + 24 : at + 32], "little"))
            at += 32
        result = (
            _rotl64(v1, 1) + _rotl64(v2, 7) + _rotl64(v3, 12) + _rotl64(v4, 18)
        ) & MASK64
        for value in (v1, v2, v3, v4):
            result = _xxh64_merge(result, value)
    else:
        result = (seed + XXH64_P5) & MASK64
    result = (result + length) & MASK64
    while at + 8 <= length:
        lane = _xxh64_round(0, int.from_bytes(data[at : at + 8], "little"))
        result ^= lane
        result = (_rotl64(result, 27) * XXH64_P1 + XXH64_P4) & MASK64
        at += 8
    if at + 4 <= length:
        value = int.from_bytes(data[at : at + 4], "little")
        result ^= (value * XXH64_P1) & MASK64
        result = (_rotl64(result, 23) * XXH64_P2 + XXH64_P3) & MASK64
        at += 4
    while at < length:
        result ^= (data[at] * XXH64_P5) & MASK64
        result = (_rotl64(result, 11) * XXH64_P1) & MASK64
        at += 1
    result ^= result >> 33
    result = (result * XXH64_P2) & MASK64
    result ^= result >> 29
    result = (result * XXH64_P3) & MASK64
    result ^= result >> 32
    return result


def _decode_text(field):
    nul = field.find(0)
    if nul < 0:
        nul = len(field)
    raw = bytes(field[:nul])
    try:
        text = raw.decode("utf-8")
        valid_utf8 = raw == text.encode("utf-8")
    except UnicodeDecodeError:
        text = None
        valid_utf8 = False
    padding_nonzero = sum(1 for byte in field[nul:] if byte)
    return text, valid_utf8, padding_nonzero


def parse_info_bytes(data):
    """Parse one metadata record and report layout facts without raw text."""
    result = {
        "variant": "unknown",
        "layout_ok": False,
        "layout_reasons": [],
        "texts": [],
        "trailer": [0] * 8,
        "declared_len": 0,
        "group_count": 0,
        "version": None,
        "padding_nonzero": 0,
        "digest_ok": None,
    }
    reasons = result["layout_reasons"]
    if len(data) == INFO_FILE_LEN:
        result["variant"] = "compact_md5"
        declared = _u32(data, 0)
        result["declared_len"] = declared
        if declared != INFO_DECLARED_LEN:
            reasons.append("declared_len_mismatch")
        offset = 4
        for capacity in INFO_TEXT_FIELD_LENS:
            field = data[offset : offset + capacity]
            if len(field) != capacity:
                reasons.append("truncated_text_field")
                break
            text, utf8, padding = _decode_text(field)
            if not utf8:
                reasons.append("invalid_utf8")
            result["texts"].append(text)
            result["padding_nonzero"] += padding
            offset += capacity
        trailer_slice = data[offset : offset + INFO_TRAILER_LEN]
        if len(trailer_slice) != INFO_TRAILER_LEN:
            reasons.append("truncated_trailer")
        else:
            result["trailer"] = [
                _u16(trailer_slice, index * 2) for index in range(8)
            ]
        if not reasons:
            result["layout_ok"] = True
        result.pop("texts", None)
        return result

    if len(data) == EXTENDED_INFO_FILE_LEN:
        result["variant"] = "extended_xxh64"
        stored = data[0:EXTENDED_INFO_HASH_LEN]
        computed = xxh64(data[EXTENDED_INFO_HEADER_LEN:], 0).to_bytes(8, "little")
        result["digest_ok"] = stored == computed
        if not result["digest_ok"]:
            reasons.append("digest_mismatch")
        declared = _u32(data, 8)
        result["declared_len"] = declared
        groups = _u16(data, 12)
        result["group_count"] = groups
        if groups == 0 or groups > 16:
            reasons.append("group_count_out_of_range")
        expected_fields = 1 + groups * 2
        version = _u32(data, EXTENDED_INFO_FILE_LEN - 4)
        result["version"] = version
        if version != EXTENDED_INFO_VERSION:
            reasons.append("version_mismatch")
        fields_end = EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN
        offset = EXTENDED_INFO_HEADER_LEN
        capacity_sum = 0
        for index in range(expected_fields):
            if offset + 2 > fields_end:
                reasons.append("truncated_capacity")
                break
            capacity = _u16(data, offset)
            if capacity == 0:
                reasons.append("zero_capacity")
                break
            start = offset + 2
            end = start + capacity
            if end > fields_end:
                reasons.append("field_overrun")
                break
            field = data[start:end]
            text, utf8, padding = _decode_text(field)
            if not utf8:
                reasons.append("invalid_utf8")
            result["texts"].append(text)
            result["padding_nonzero"] += padding
            capacity_sum += capacity
            offset = end
        if offset != fields_end:
            reasons.append("fields_do_not_fill_area")
        if capacity_sum + INFO_TRAILER_LEN != declared:
            reasons.append("declared_len_mismatch")
        trailer_slice = data[fields_end : fields_end + INFO_TRAILER_LEN]
        result["trailer"] = [_u16(trailer_slice, index * 2) for index in range(8)]
        if not reasons:
            result["layout_ok"] = True
        result.pop("texts", None)
        return result

    reasons.append("unknown_file_len")
    return result


def inspect_info(data, expected_title=None, now_year=None):
    """Validate layout plus the original title/time acceptance conditions.

    Returns counts and reason labels only; text fields and titles are not
    copied into the returned report.
    """
    parsed = parse_info_bytes(data)
    texts = []
    # Re-parse the text fields for the title check, keeping the value local.
    if len(data) == INFO_FILE_LEN:
        offset = 4
        for capacity in INFO_TEXT_FIELD_LENS:
            text, _, _ = _decode_text(data[offset : offset + capacity])
            texts.append(text)
            offset += capacity
    elif len(data) == EXTENDED_INFO_FILE_LEN:
        groups = _u16(data, 12)
        offset = EXTENDED_INFO_HEADER_LEN
        fields_end = EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN
        for _ in range(1 + groups * 2):
            if offset + 2 > fields_end:
                break
            capacity = _u16(data, offset)
            start = offset + 2
            end = start + capacity
            if capacity == 0 or end > fields_end:
                break
            text, _, _ = _decode_text(data[start:end])
            texts.append(text)
            offset = end

    original_reasons = []
    title = texts[0] if texts else None
    title_nonempty = bool(title)
    if not title_nonempty:
        original_reasons.append("title_empty")
    elif expected_title is not None and title.casefold() != expected_title.casefold():
        original_reasons.append("title_mismatch")

    trailer = parsed["trailer"]
    year, month, day, hour, minute, second = trailer[:6]
    del day
    if now_year is None:
        now_year = 2026
    if not (1970 <= year <= now_year):
        original_reasons.append("date_year_out_of_range")
    if not (month < 13 and hour < 24 and minute < 60 and second < 60):
        original_reasons.append("date_field_out_of_range")

    report = {
        "variant": parsed["variant"],
        "layout_ok": parsed["layout_ok"],
        "layout_reasons": parsed["layout_reasons"],
        "original_valid": parsed["layout_ok"] and not original_reasons,
        "original_reasons": original_reasons,
        "title_nonempty": title_nonempty,
        "title_length": len(title.encode("utf-8")) if title else 0,
        "trailer_year": year,
        "trailer_month": month,
        "trailer_hour": hour,
        "trailer_minute": minute,
        "trailer_second": second,
        "declared_len": parsed["declared_len"],
        "group_count": parsed["group_count"],
        "version": parsed["version"],
        "digest_ok": parsed["digest_ok"],
        "padding_nonzero": parsed["padding_nonzero"],
        "file_hash": _short_hash(data),
    }
    return report, title


def inspect_container(data):
    if not data.startswith(SAVEDATA_MAGIC):
        return {
            "magic_ok": False,
            "variant": "unknown",
            "digest_ok": False,
            "length": len(data),
            "file_hash": _short_hash(data),
        }
    md5_ok = False
    xxh_ok = False
    if len(data) >= 25:
        md5_ok = hashlib.md5(data[25:]).digest() == data[9:25]
    if len(data) >= 17:
        xxh_ok = xxh64(data[17:], 0).to_bytes(8, "little") == data[9:17]
    if xxh_ok:
        variant = "xxh64"
        digest_ok = True
    elif md5_ok:
        variant = "md5"
        digest_ok = True
    elif len(data) >= 25 and data[9:25] == hashlib.md5(data[25:]).digest():
        variant = "md5"
        digest_ok = True
    else:
        variant = "unknown"
        digest_ok = False
    return {
        "magic_ok": True,
        "variant": variant,
        "digest_ok": digest_ok,
        "md5_match": md5_ok,
        "xxh64_match": xxh_ok,
        "length": len(data),
        "file_hash": _short_hash(data),
    }


def decode_lzw_words(data, expected):
    if len(data) % 2 != 0:
        raise ProbeError("compressed word stream has an odd byte length")
    if expected < 0 or expected > MAX_LZW_RAW:
        raise ProbeError("decoded block length is outside the probe bound")
    table = [bytes([value]) for value in range(256)] + [b""]
    next_code = 257
    dictionary_bytes = 0
    previous = None
    output = bytearray()
    for offset in range(0, len(data), 2):
        code = _u16(data, offset)
        if code == 256:
            table = [bytes([value]) for value in range(256)] + [b""]
            next_code = 257
            dictionary_bytes = 0
            previous = None
            continue
        if code < 256:
            entry = bytes([code])
        elif code < len(table) and table[code]:
            entry = table[code]
        elif code == next_code and previous is not None:
            entry = previous + previous[:1]
        else:
            raise ProbeError("LZW code is outside the dictionary")
        if len(output) + len(entry) > expected:
            raise ProbeError("decoded block exceeds its declared length")
        output.extend(entry)
        if previous is not None and next_code <= 0xFFFF:
            added = previous + entry[:1]
            dictionary_bytes += len(added)
            if dictionary_bytes > MAX_LZW_RAW:
                raise ProbeError("LZW dictionary exceeds the probe bound")
            if next_code == len(table):
                table.append(added)
            next_code += 1
        previous = entry
    if len(output) != expected:
        raise ProbeError("decoded block length does not match its declared length")
    return bytes(output)


def decode_container_body(data):
    report = inspect_container(data)
    if not report["magic_ok"] or not report["digest_ok"]:
        raise ProbeError("container digest is not valid")
    if report["variant"] == "xxh64":
        tag_offset, body_offset = 17, 21
    elif report["variant"] == "md5":
        tag_offset, body_offset = 25, 29
    else:
        raise ProbeError("unknown container variant")
    tag = data[tag_offset:body_offset]
    if tag == RAW_TAG:
        return data[body_offset:]
    if tag != LZW_TAG:
        raise ProbeError("container compression tag is unknown")
    fields_start = body_offset
    if fields_start + 8 > len(data):
        raise ProbeError("LZW header is truncated")
    total_raw = _u32(data, fields_start)
    block_count = _u32(data, fields_start + 4)
    if block_count == 0 or block_count > MAX_LZW_BLOCKS or total_raw > MAX_LZW_RAW:
        raise ProbeError("LZW header bounds are invalid")
    header_end = fields_start + 8 + block_count * 8
    if header_end > len(data):
        raise ProbeError("LZW block table is truncated")
    blocks = []
    compressed_words = 0
    raw_sum = 0
    for index in range(block_count):
        at = fields_start + 8 + index * 8
        words = _u32(data, at)
        raw_size = _u32(data, at + 4)
        if raw_size > MAX_LZW_RAW:
            raise ProbeError("LZW block raw size is outside the bound")
        compressed_words += words
        raw_sum += raw_size
        blocks.append((words, raw_size))
    if raw_sum != total_raw:
        raise ProbeError("LZW block raw sizes do not sum to the declared total")
    expected_end = header_end + compressed_words * 2
    if expected_end != len(data):
        raise ProbeError("LZW payload length does not match the file length")
    raw = bytearray()
    cursor = header_end
    for words, raw_size in blocks:
        size = words * 2
        raw.extend(decode_lzw_words(data[cursor : cursor + size], raw_size))
        cursor += size
    if len(raw) != total_raw:
        raise ProbeError("decoded length does not match the declared total")
    return bytes(raw)


def _md5_take_u8(raw, at, end):
    if at + 1 > end:
        raise ProbeError("md5 record is truncated")
    return raw[at], at + 1


def _md5_take_u16(raw, at, end):
    if at + 2 > end:
        raise ProbeError("md5 record is truncated")
    return _u16(raw, at), at + 2


def _md5_take_u24(raw, at, end):
    if at + 3 > end:
        raise ProbeError("md5 record is truncated")
    return _u24(raw, at), at + 3


def _md5_take_skip(at, count, end):
    if at + count > end:
        raise ProbeError("md5 record is truncated")
    return at + count


def _md5_parse_record_prefix(raw, start, full):
    """Parse the original record prefix from the record length word at start."""
    if start + 2 > len(raw):
        raise ProbeError("md5 record length is truncated")
    record_len = _u16(raw, start)
    if record_len < 4:
        raise ProbeError("md5 record is too short")
    end = start + record_len
    if end > len(raw):
        raise ProbeError("md5 record is truncated")
    at = start + 2
    count1, at = _md5_take_u16(raw, at, end)
    if count1 > 1024:
        raise ProbeError("md5 count list is too large")
    at = _md5_take_skip(at, count1 * 2, end)
    string_count, at = _md5_take_u16(raw, at, end)
    if string_count > 512:
        raise ProbeError("md5 string table is too large")
    for _ in range(string_count):
        string_start = at
        while True:
            unit, at = _md5_take_u16(raw, at, end)
            if unit == 0:
                break
            if at - string_start > BODY_MAX_STRING_BYTES:
                raise ProbeError("md5 string is too long")
    script_field_at = at
    script_id, at = _md5_take_u16(raw, at, end)
    script_offset, at = _md5_take_u24(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u8(raw, at, end)
    frame_count, at = _md5_take_u8(raw, at, end)
    if frame_count > BODY_SCRIPT_FRAME_SLOTS:
        raise ProbeError("md5 frame count is outside the recorded stack")
    if frame_count:
        at = _md5_take_skip(at, frame_count * 9 + 2, end)
    scene_count, at = _md5_take_u8(raw, at, end)
    scene_len, at = _md5_take_u8(raw, at, end)
    if scene_len > 0x54:
        raise ProbeError("md5 scene slot length is outside the recorded table")
    at = _md5_take_skip(at, scene_count * (1 + scene_len), end)
    layer_count, at = _md5_take_u8(raw, at, end)
    layer_len, at = _md5_take_u8(raw, at, end)
    if layer_len > 0x7C:
        raise ProbeError("md5 layer slot length is outside the recorded table")
    at = _md5_take_skip(at, layer_count * (2 + layer_len), end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u8(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    object_count, at = _md5_take_u8(raw, at, end)
    at = _md5_take_skip(at, object_count * 9, end)
    _, at = _md5_take_u8(raw, at, end)
    _, at = _md5_take_u8(raw, at, end)
    _, at = _md5_take_u8(raw, at, end)
    entry_count, at = _md5_take_u8(raw, at, end)
    at = _md5_take_skip(at, entry_count * 5, end)
    _, at = _md5_take_u8(raw, at, end)
    _, at = _md5_take_u8(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u8(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u8(raw, at, end)
    byte_count, at = _md5_take_u8(raw, at, end)
    at = _md5_take_skip(at, byte_count, end)
    _, at = _md5_take_u8(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    _, at = _md5_take_u16(raw, at, end)
    at = _md5_take_skip(at, 9, end)
    if full:
        flag_count, at = _md5_take_u16(raw, at, end)
        bit_bytes = (1 + 4 * flag_count + 7) // 8
        at = _md5_take_skip(at, bit_bytes, end)
    return {
        "record_len": record_len,
        "count1": count1,
        "string_count": string_count,
        "script_field_at": script_field_at,
        "script_id": script_id,
        "script_offset": script_offset,
        "frame_count": frame_count,
        "consumed": at - start,
    }


def inspect_md5_body_layout(raw):
    """Validate the original MD5 body framing and return a compact report."""
    result = {
        "layout_ok": False,
        "old_core_layout": False,
        "main_len": 0,
        "count1": 0,
        "string_count": 0,
        "script_id": 0,
        "script_offset": 0,
        "frame_count": 0,
        "history_count": 0,
        "queue_count": 0,
        "tail_ok": False,
    }
    if len(raw) < 4:
        return result
    main_len = _u16(raw, 0)
    result["main_len"] = main_len
    if main_len < 37 or main_len > len(raw):
        return result
    if (
        main_len in (37, 607)
        and raw[2:22] == b"\x00" * 20
        and _u16(raw, 22) == 1
        and raw[24:26] == b"\x00\x00"
        and raw[36] == BODY_SCRIPT_MARKER
    ):
        result["old_core_layout"] = True
    try:
        header = _md5_parse_record_prefix(raw, 0, True)
        result.update(
            {
                "count1": header["count1"],
                "string_count": header["string_count"],
                "script_id": header["script_id"],
                "script_offset": header["script_offset"],
                "frame_count": header["frame_count"],
            }
        )
        cursor = main_len
        history_count, cursor = _md5_take_u16(raw, cursor, len(raw))
        result["history_count"] = history_count
        for _ in range(history_count):
            record_start = cursor
            _md5_parse_record_prefix(raw, record_start, False)
            record_len = _u16(raw, record_start)
            if record_start + record_len > len(raw):
                raise ProbeError("md5 history record is truncated")
            cursor = record_start + record_len
        queue_count, cursor = _md5_take_u16(raw, cursor, len(raw))
        result["queue_count"] = queue_count
        for _ in range(queue_count):
            record_start = cursor
            _md5_parse_record_prefix(raw, record_start, False)
            record_len = _u16(raw, record_start)
            if record_start + record_len > len(raw):
                raise ProbeError("md5 queue record is truncated")
            cursor = record_start + record_len
        result["tail_ok"] = cursor + 1 == len(raw) and raw[cursor] == 0
        result["layout_ok"] = result["tail_ok"]
    except (ProbeError, IndexError, struct.error):
        result["layout_ok"] = False
    return result


def inspect_md5_body_prefix(raw):
    """Read the original first-record field order of the MD5 body layout.

    The first record starts with its own u16 length (including the length
    word). After it comes a u16 count with that many u16 values, a u16 table
    count with NUL-terminated UTF-16 entries, then the script position words.
    """
    result = {
        "main_len": 0,
        "payload_len": 0,
        "count1": 0,
        "string_count": 0,
        "string_table_ok": False,
        "script_fields_present": False,
        "script_id": 0,
        "script_offset": 0,
        "frame_count": 0,
    }
    if len(raw) < 4:
        return result
    main_len = _u16(raw, 0)
    result["main_len"] = main_len
    if main_len < 4 or main_len > len(raw):
        return result
    main = raw[2:main_len]
    result["payload_len"] = len(main)
    if len(main) < 4:
        return result
    count1 = _u16(main, 0)
    result["count1"] = count1
    if count1 > 1024:
        return result
    at = 2 + count1 * 2
    if at + 2 > len(main):
        return result
    string_count = _u16(main, at)
    result["string_count"] = string_count
    at += 2
    if string_count > 512:
        return result
    for _ in range(string_count):
        start = at
        while at + 2 <= len(main) and _u16(main, at) != 0:
            at += 2
        if at + 2 > len(main):
            return result
        at += 2
        if at - start > BODY_MAX_STRING_BYTES:
            return result
    result["string_table_ok"] = True
    if at + 11 > len(main):
        return result
    result["script_fields_present"] = True
    result["script_id"] = _u16(main, at)
    result["script_offset"] = _u24(main, at + 2)
    result["frame_count"] = main[at + 10]
    return result


def inspect_xxh64_body_prefix(raw):
    """Read the core/recorded extended body header and script position.

    The extended body starts with a NUL-terminated version text, then a
    length-prefixed main record whose payload repeats the version text. The
    script fields follow 21 NUL-terminated UTF-16 string slots at the recorded
    payload offset. All reads are bounds checked.
    """
    result = {
        "decoded_ok": False,
        "version_header_ok": False,
        "payload_header_ok": False,
        "strings_ok": False,
        "script_marker_ok": False,
        "tail_ok": False,
        "version_len": 0,
        "main_len": 0,
        "script_id": 0,
        "script_offset": 0,
        "history_count": 0,
        "queue_count": 0,
    }
    if len(raw) < 4:
        return result
    zero = raw.find(0, 0, min(len(raw), BODY_XXH64_VERSION_MAX))
    if zero <= 0 or any(byte < 0x21 or byte > 0x7E for byte in raw[:zero]):
        return result
    header_len = zero + 1
    result["version_len"] = zero
    result["version_header_ok"] = True
    if header_len + 2 > len(raw):
        return result
    main_len = _u16(raw, header_len)
    result["main_len"] = main_len
    if main_len < header_len + 2:
        return result
    main_end = header_len + main_len
    if main_end > len(raw):
        return result
    payload_start = header_len + 2
    if raw[payload_start : payload_start + header_len] != raw[:header_len]:
        return result
    result["payload_header_ok"] = True
    cursor = payload_start + BODY_XXH64_SCRIPT_STRINGS_OFFSET
    if cursor > main_end:
        return result
    for _ in range(BODY_XXH64_SCRIPT_STRINGS):
        start = cursor
        while True:
            if cursor + 2 > main_end:
                return result
            if raw[cursor] == 0 and raw[cursor + 1] == 0:
                cursor += 2
                break
            cursor += 2
            if cursor - start > BODY_MAX_STRING_BYTES:
                return result
    result["strings_ok"] = True
    if cursor + 11 > main_end:
        return result
    result["script_id"] = _u16(raw, cursor)
    result["script_offset"] = _u24(raw, cursor + 2)
    if raw[cursor + 10] != BODY_SCRIPT_MARKER:
        return result
    result["script_marker_ok"] = True

    at = main_end
    if at + 2 > len(raw):
        return result
    history_count = _u16(raw, at)
    at += 2
    result["history_count"] = history_count
    for _ in range(history_count):
        if at + 2 > len(raw):
            return result
        size = _u16(raw, at)
        if size < 2 or at + size > len(raw):
            return result
        at += size
    if at + 2 > len(raw):
        return result
    first_queue = _u16(raw, at)
    at += 2
    if first_queue == 0:
        if at + 2 > len(raw):
            return result
        queue_count = _u16(raw, at)
        at += 2
    else:
        queue_count = first_queue
    result["queue_count"] = queue_count
    for _ in range(queue_count):
        if at + 2 > len(raw):
            return result
        size = _u16(raw, at)
        if size < 2 or at + size > len(raw):
            return result
        at += size
    result["tail_ok"] = at + 1 == len(raw) and raw[at] == 0
    result["decoded_ok"] = result["tail_ok"]
    return result


def inspect_body_history(raw):
    """Consume the version-1 history and queue sections and tail byte.

    Each history/queue record starts with a u16 total length that includes the
    length word itself. Payload bytes are the state record after that word.
    """
    result = {
        "history_count": 0,
        "slices_read": 0,
        "slices_ok": False,
        "payload_bytes": 0,
        "nonzero_slices": 0,
        "remaining_bytes": 0,
        "queue_count": 0,
        "queue_slices_ok": False,
        "tail_ok": False,
    }
    if len(raw) < 6:
        return result
    main_len = _u16(raw, 0)
    if main_len < 4 or main_len > len(raw):
        return result
    cursor = main_len
    if cursor + 2 > len(raw):
        return result
    count = _u16(raw, cursor)
    cursor += 2
    result["history_count"] = count
    limit = min(count, BODY_HISTORY_MAX_SLICES * 8)
    for _ in range(limit):
        if cursor + 2 > len(raw):
            return result
        size = _u16(raw, cursor)
        if size < 2 or cursor + size > len(raw):
            return result
        payload = raw[cursor + 2 : cursor + size]
        cursor += size
        result["slices_read"] += 1
        result["payload_bytes"] += len(payload)
        if any(payload):
            result["nonzero_slices"] += 1
    result["slices_ok"] = result["slices_read"] == count
    if cursor + 2 > len(raw):
        return result
    queue_count = _u16(raw, cursor)
    cursor += 2
    result["queue_count"] = queue_count
    queue_read = 0
    for _ in range(min(queue_count, 500 * 8)):
        if cursor + 2 > len(raw):
            break
        size = _u16(raw, cursor)
        if size < 2 or cursor + size > len(raw):
            break
        cursor += size
        queue_read += 1
    result["queue_slices_ok"] = queue_read == queue_count
    result["remaining_bytes"] = len(raw) - cursor
    result["tail_ok"] = result["remaining_bytes"] == 1 and raw[cursor] == 0
    return result


def inspect_png(data):
    report = {
        "png_ok": False,
        "width": 0,
        "height": 0,
        "length": len(data),
        "file_hash": _short_hash(data),
    }
    if not data.startswith(PNG_SIGNATURE):
        return report
    at = 8
    saw_ihdr = False
    saw_idat = False
    saw_iend = False
    while at + 12 <= len(data):
        length = int.from_bytes(data[at : at + 4], "big")
        kind = data[at + 4 : at + 8]
        end = at + 12 + length
        if end > len(data):
            return report
        payload = data[at + 8 : at + 8 + length]
        stored_crc = int.from_bytes(data[at + 8 + length : end], "big")
        if zlib.crc32(kind + payload) & 0xFFFFFFFF != stored_crc:
            return report
        if kind == b"IHDR" and length == 13:
            report["width"], report["height"] = struct.unpack(">II", payload[:8])
            saw_ihdr = True
        elif kind == b"IDAT":
            saw_idat = True
        elif kind == b"IEND":
            saw_iend = True
        at = end
        if saw_iend:
            break
    report["png_ok"] = saw_ihdr and saw_idat and saw_iend and at == len(data)
    return report


def rehash_extended_bytes(data):
    """Return a copy of an extended info bytearray with a matching digest."""
    out = bytearray(data)
    digest = xxh64(out[EXTENDED_INFO_HEADER_LEN:], 0).to_bytes(
        EXTENDED_INFO_HASH_LEN, "little"
    )
    out[0:EXTENDED_INFO_HASH_LEN] = digest
    return bytes(out)


def build_xxh64_body(script_slot, script_offset):
    version = b"2.3.2.1\x00"
    payload = bytearray(version)
    payload.extend(b"\x00" * (BODY_XXH64_SCRIPT_STRINGS_OFFSET - len(payload)))
    payload.extend(b"\x00" * (BODY_XXH64_SCRIPT_STRINGS * 2))
    payload.extend(struct.pack("<H", script_slot))
    payload.extend(int(script_offset & 0xFFFFFF).to_bytes(3, "little"))
    payload.extend(struct.pack("<HH", 0, 0))
    payload.extend(bytes([0, BODY_SCRIPT_MARKER]))
    payload.extend(b"\x00" * BODY_XXH64_MAIN_TAIL_LEN)
    main_len = len(payload) + 2
    raw = bytearray(version)
    raw.extend(struct.pack("<H", main_len))
    raw.extend(payload)
    raw.extend(struct.pack("<HHH", 0, 0, BODY_XXH64_QUEUE_RECORDS))
    for _ in range(BODY_XXH64_QUEUE_RECORDS):
        record = bytearray(BODY_XXH64_QUEUE_RECORD_LEN)
        struct.pack_into("<H", record, 0, BODY_XXH64_QUEUE_RECORD_LEN)
        record[2 : 2 + len(version)] = version
        raw.extend(record)
    raw.append(0)
    return bytes(raw)


def build_default_info(variant):
    if variant == "md5":
        out = bytearray(INFO_FILE_LEN)
        struct.pack_into("<I", out, 0, INFO_DECLARED_LEN)
        return bytes(out)
    if variant == "xxh64":
        out = bytearray(EXTENDED_INFO_FILE_LEN)
        struct.pack_into("<I", out, 8, sum(EXTENDED_INFO_FIELD_CAPACITIES) + INFO_TRAILER_LEN)
        struct.pack_into("<H", out, 12, EXTENDED_INFO_GROUP_COUNT)
        offset = EXTENDED_INFO_HEADER_LEN
        for capacity in EXTENDED_INFO_FIELD_CAPACITIES:
            struct.pack_into("<H", out, offset, capacity)
            offset += 2 + capacity
        fields_end = EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN
        struct.pack_into("<I", out, fields_end + INFO_TRAILER_LEN, EXTENDED_INFO_VERSION)
        digest = xxh64(out[EXTENDED_INFO_HEADER_LEN:], 0).to_bytes(8, "little")
        out[0:EXTENDED_INFO_HASH_LEN] = digest
        return bytes(out)
    raise ProbeError("unknown variant")


def build_synthetic_info(variant, title, date):
    year, month, day, hour, minute, second = date
    trailer = struct.pack(
        "<8H",
        year,
        month,
        day,
        hour,
        minute,
        second,
        0,
        0,
    )
    encoded_title = title.encode("utf-8")
    if variant == "md5":
        texts = (encoded_title, b"", b"")
        out = bytearray(INFO_FILE_LEN)
        struct.pack_into("<I", out, 0, INFO_DECLARED_LEN)
        offset = 4
        for capacity, text in zip(INFO_TEXT_FIELD_LENS, texts):
            if len(text) + 1 > capacity:
                raise ProbeError("text exceeds field capacity")
            out[offset : offset + len(text)] = text
            offset += capacity
        out[offset : offset + INFO_TRAILER_LEN] = trailer
        return bytes(out)
    capacities = EXTENDED_INFO_FIELD_CAPACITIES
    texts = (encoded_title,) + (b"",) * (len(capacities) - 1)
    out = bytearray(EXTENDED_INFO_FILE_LEN)
    struct.pack_into("<I", out, 8, sum(capacities) + INFO_TRAILER_LEN)
    struct.pack_into("<H", out, 12, EXTENDED_INFO_GROUP_COUNT)
    offset = EXTENDED_INFO_HEADER_LEN
    for capacity, text in zip(capacities, texts):
        if len(text) + 1 > capacity:
            raise ProbeError("text exceeds field capacity")
        struct.pack_into("<H", out, offset, capacity)
        out[offset + 2 : offset + 2 + len(text)] = text
        offset += 2 + capacity
    fields_end = EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN
    out[fields_end : fields_end + INFO_TRAILER_LEN] = trailer
    struct.pack_into("<I", out, fields_end + INFO_TRAILER_LEN, EXTENDED_INFO_VERSION)
    digest = xxh64(out[EXTENDED_INFO_HEADER_LEN:], 0).to_bytes(8, "little")
    out[0:EXTENDED_INFO_HASH_LEN] = digest
    return bytes(out)


def _build_core_style_body(script_slot, script_offset):
    payload = bytearray()
    for _ in range(BODY_HEADER_SEGMENTS):
        payload += b"\x00\x00"
    payload += struct.pack("<H", 1)
    payload += b"\x00\x00"
    payload += struct.pack("<H", script_slot) + script_offset.to_bytes(3, "little")
    payload += b"\x00" * 5 + bytes([BODY_SCRIPT_MARKER])
    main_len = 2 + len(payload)
    return struct.pack("<H", main_len) + bytes(payload) + b"\x00\x00\x00"


def _build_md5_record_prefix(script_slot, script_offset, full):
    payload = bytearray()
    payload += struct.pack("<HH", 0, BODY_SCRIPT_STRINGS)
    payload += b"\x00\x00" * BODY_SCRIPT_STRINGS
    payload += struct.pack("<H", script_slot) + script_offset.to_bytes(3, "little")
    payload += b"\x00\x00" + b"\x00\x00" + b"\x00" * 6
    payload += b"\x00\x00" + b"\x00"
    payload += b"\x00\x00"
    payload += b"\x00" * 7
    payload += b"\x00\x00" + b"\x00"
    payload += b"\x00\x00" + b"\x00\x00" + b"\x00\x00"
    payload += b"\x00" * 3
    payload += b"\x00\x00" + b"\x00\x00" + b"\x00" * 9
    if full:
        payload += b"\x00\x00" + b"\x00"
    if len(payload) != (67 if full else 64):
        raise ProbeError("md5 record prefix builder length mismatch")
    return bytes(payload)


def _build_parser_style_body(
    script_slot,
    script_offset,
    history_extras=None,
    queue_extras=(),
):
    payload = bytearray(_build_md5_record_prefix(script_slot, script_offset, True))
    payload += b"\x00" * (607 - 2 - len(payload))
    raw = bytearray(struct.pack("<H", 607)) + payload
    if history_extras is None:
        history = bytearray(_build_md5_record_prefix(script_slot, script_offset, False))
        history += b"\x00" * (332 - 2 - len(history))
        raw += struct.pack("<HH", 1, 332) + history
    else:
        raw += struct.pack("<H", len(history_extras))
        for extra in history_extras:
            record = bytearray(_build_md5_record_prefix(script_slot, script_offset, False))
            record += extra
            raw += struct.pack("<H", 2 + len(record)) + record
    raw += struct.pack("<H", len(queue_extras))
    for extra in queue_extras:
        record = bytearray(_build_md5_record_prefix(script_slot, script_offset, False))
        record += extra
        raw += struct.pack("<H", 2 + len(record)) + record
    raw.append(0)
    return bytes(raw)


def second_reverse_evidence_matches_probes():
    """Cross-check reverse-engineered layouts against probe decoders.

    Every check is built from synthetic records; no local sample bytes, work
    names or paths are embedded.  A failure means a recorded rule and the
    probe implementation no longer agree.
    """
    checks = []
    valid_date = (2026, 12, 20, 0, 6, 0)
    extended = build_synthetic_info("xxh64", "Probe Sample", valid_date)
    stored = extended[:EXTENDED_INFO_HASH_LEN]
    computed = xxh64(extended[EXTENDED_INFO_HEADER_LEN:], 0).to_bytes(
        EXTENDED_INFO_HASH_LEN, "little"
    )
    capacities = []
    at = EXTENDED_INFO_HEADER_LEN
    for _ in range(1 + EXTENDED_INFO_GROUP_COUNT * 2):
        capacity = _u16(extended, at)
        capacities.append(capacity)
        at += 2 + capacity
    fields_end = EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN
    checks.append(("a_extended_info_digest_offsets", stored == computed))
    checks.append(
        (
            "a_extended_info_declared_and_groups",
            _u32(extended, 8) == sum(EXTENDED_INFO_FIELD_CAPACITIES) + INFO_TRAILER_LEN
            and _u16(extended, 12) == EXTENDED_INFO_GROUP_COUNT,
        )
    )
    checks.append(
        (
            "a_extended_info_capacity_order",
            tuple(capacities) == EXTENDED_INFO_FIELD_CAPACITIES
            and at == fields_end
            and _u32(extended, EXTENDED_INFO_FILE_LEN - 4) == EXTENDED_INFO_VERSION,
        )
    )
    extended_report = inspect_info(extended, "Probe Sample", 2026)[0]
    checks.append(
        (
            "a_extended_info_accepted_by_original_rule",
            extended_report["original_valid"] and extended_report["digest_ok"],
        )
    )
    compact = build_synthetic_info("md5", "Probe Sample", valid_date)
    compact_parsed = parse_info_bytes(compact)
    compact_extended_digest = xxh64(
        compact[EXTENDED_INFO_HEADER_LEN:], 0
    ).to_bytes(EXTENDED_INFO_HASH_LEN, "little")
    checks.append(
        (
            "a_compact_info_fails_extended_rule",
            compact_parsed["variant"] == "compact_md5"
            and compact_parsed["layout_ok"]
            and compact[:EXTENDED_INFO_HASH_LEN] != compact_extended_digest,
        )
    )
    checks.append(
        (
            "b_compact_info_layout",
            len(compact) == INFO_FILE_LEN
            and _u32(compact, 0) == INFO_DECLARED_LEN
            and INFO_TEXT_FIELD_LENS == (128, 128, 1024)
            and 4 + sum(INFO_TEXT_FIELD_LENS) + INFO_TRAILER_LEN == INFO_FILE_LEN,
        )
    )
    payload = b"probe-container-payload"
    xxh_container = SAVEDATA_MAGIC + xxh64(payload, 0).to_bytes(8, "little") + payload
    md5_container = SAVEDATA_MAGIC + hashlib.md5(payload).digest() + payload
    xxh_report = inspect_container(xxh_container)
    md5_report = inspect_container(md5_container)
    checks.append(
        ("a_container_xxh64_layout", xxh_report["variant"] == "xxh64" and xxh_report["digest_ok"])
    )
    checks.append(
        ("b_container_md5_layout", md5_report["variant"] == "md5" and md5_report["digest_ok"])
    )
    tampered_md5 = bytearray(md5_container)
    tampered_md5[9] ^= 1
    checks.append(("b_container_md5_tamper_rejected", not inspect_container(bytes(tampered_md5))["digest_ok"]))

    intended_slot = 7
    intended_offset = 0x00279
    core_body = _build_core_style_body(intended_slot, intended_offset)
    core_prefix = inspect_md5_body_prefix(core_body)
    core_payload = core_body[2 : core_prefix["main_len"]]
    checks.append(
        (
            "core_body_prefix_ignores_intended_script_position",
            core_prefix["string_count"] == 0
            and core_prefix["script_id"] == 0
            and core_prefix["script_offset"] == 0
            and core_prefix["script_id"] != intended_slot
            and core_prefix["script_offset"] != intended_offset,
        )
    )
    checks.append(
        (
            "core_body_offset_byte_becomes_scene_count",
            len(core_payload) > 26 and core_payload[26] == (intended_offset & 0xFF),
        )
    )
    parser_body = _build_parser_style_body(intended_slot, intended_offset)
    parser_prefix = inspect_md5_body_prefix(parser_body)
    checks.append(
        (
            "parser_body_prefix_reads_recorded_script_position",
            parser_prefix["string_count"] == BODY_SCRIPT_STRINGS
            and parser_prefix["string_table_ok"]
            and parser_prefix["script_fields_present"]
            and parser_prefix["script_id"] == intended_slot
            and parser_prefix["script_offset"] == intended_offset
            and parser_prefix["frame_count"] == 0,
        )
    )
    checks.append(
        (
            "parser_body_strings_have_four_entries",
            parser_prefix["string_count"] == BODY_SCRIPT_STRINGS,
        )
    )

    history_payload = b"ABC"
    history_body = _build_parser_style_body(
        intended_slot,
        intended_offset,
        history_extras=[history_payload],
        queue_extras=[b"XY"],
    )
    history = inspect_body_history(history_body)
    history_prefix = _build_md5_record_prefix(intended_slot, intended_offset, False)
    checks.append(
        (
            "history_slice_framing_consumes_payload_and_tail",
            history["history_count"] == 1
            and history["slices_read"] == 1
            and history["slices_ok"]
            and history["payload_bytes"] == len(history_prefix) + len(history_payload)
            and history["nonzero_slices"] == 1
            and history["queue_count"] == 1
            and history["queue_slices_ok"]
            and history["remaining_bytes"] == 1
            and history["tail_ok"],
        )
    )
    zero_history_body = (
        struct.pack("<H", 4)
        + b"\x00\x00"
        + struct.pack("<H", 1)
        + struct.pack("<H", 16)
        + b"\x00" * 14
        + struct.pack("<H", 0)
        + b"\x00"
    )
    zero_history = inspect_body_history(zero_history_body)
    checks.append(
        (
            "zero_history_record_reports_empty_slice",
            zero_history["slices_read"] == 1
            and zero_history["nonzero_slices"] == 0
            and zero_history["remaining_bytes"] == 1
            and zero_history["tail_ok"],
        )
    )
    checks.append(
        (
            "history_helper_cap_recorded",
            BODY_HISTORY_MAX_SLICES == 60 and BODY_SCRIPT_FRAME_SLOTS == 8,
        )
    )
    layout = inspect_md5_body_layout(parser_body)
    checks.append(
        (
            "core_written_md5_body_matches_parser_layout",
            layout["layout_ok"]
            and not layout["old_core_layout"]
            and layout["main_len"] == 607
            and layout["count1"] == 0
            and layout["string_count"] == BODY_SCRIPT_STRINGS
            and layout["script_id"] == intended_slot
            and layout["script_offset"] == intended_offset
            and layout["frame_count"] == 0
            and layout["history_count"] == 1
            and layout["queue_count"] == 0
            and len(parser_body) == 944
            and len(history_prefix) == 64
            and len(_build_md5_record_prefix(intended_slot, intended_offset, True)) == 67
            and parser_body[611 : 611 + 64] == parser_body[2 : 2 + 64],
        )
    )
    corrupt_cases = []
    for offset, value in ((4, 513), (24, 9), (26, 0x55)):
        mutated = bytearray(parser_body)
        if offset == 4:
            mutated[offset : offset + 2] = struct.pack("<H", value)
        else:
            mutated[offset] = value
        corrupt_cases.append(mutated)
    mutated_history = bytearray(parser_body)
    mutated_history[609:611] = struct.pack("<H", 65)
    corrupt_cases.append(mutated_history)
    mutated_tail = bytearray(parser_body)
    mutated_tail[-1] = 1
    corrupt_cases.append(mutated_tail)
    corrupt_cases.append(parser_body[:-1])
    checks.append(
        (
            "core_written_md5_body_rejects_corrupt_records",
            all(not inspect_md5_body_layout(bytes(item))["layout_ok"] for item in corrupt_cases),
        )
    )
    checks.append(
        (
            "old_core_layout_is_detected_for_upgrade",
            inspect_md5_body_layout(bytes(core_body))["old_core_layout"],
        )
    )
    failed = [name for name, flag in checks if not flag]
    return {
        "passed": not failed,
        "checks": len(checks),
        "failed": failed,
    }


def analyze_dir(directory, now_year=None, expected_title=None):
    directory = Path(directory)
    if not directory.is_dir():
        raise ProbeError("directory does not exist")
    infos = {}
    containers = {}
    thumbs = {}
    for path in sorted(directory.iterdir()):
        if not path.is_file():
            continue
        name = path.name
        info_match = INFO_SLOT_RE.match(name)
        dat_match = DATA_SLOT_RE.match(name)
        thm_match = THM_SLOT_RE.match(name)
        if info_match:
            infos[info_match.group(1)] = path
        elif dat_match:
            containers[dat_match.group(1)] = path
        elif thm_match:
            thumbs[thm_match.group(1)] = path

    derived_title = expected_title
    title_counts = {}
    for path in infos.values():
        try:
            data = path.read_bytes()
        except OSError:
            continue
        _, title = inspect_info(data, None, now_year)
        if title:
            title_counts[title] = title_counts.get(title, 0) + 1
    if derived_title is None and title_counts:
        derived_title = sorted(title_counts.items(), key=lambda item: (-item[1], item[0]))[0][0]

    info_reports = []
    for slot, path in sorted(infos.items()):
        data = path.read_bytes()
        report, _ = inspect_info(data, derived_title, now_year)
        report["slot"] = slot
        info_reports.append(report)
    dat_reports = []
    for slot, path in sorted(containers.items()):
        report = inspect_container(path.read_bytes())
        report["slot"] = slot
        dat_reports.append(report)
    thumb_reports = []
    for slot, path in sorted(thumbs.items()):
        report = inspect_png(path.read_bytes())
        report["slot"] = slot
        thumb_reports.append(report)

    valid_infos = [report for report in info_reports if report["original_valid"]]
    reason_counts = {}
    for report in info_reports:
        for reason in report["layout_reasons"] + report["original_reasons"]:
            reason_counts[reason] = reason_counts.get(reason, 0) + 1
    variants = {}
    for report in info_reports:
        entry = variants.setdefault(
            report["variant"],
            {"info": 0, "layout_ok": 0, "original_valid": 0, "declared_lens": []},
        )
        entry["info"] += 1
        if report["layout_ok"]:
            entry["layout_ok"] += 1
        if report["original_valid"]:
            entry["original_valid"] += 1
        if report["declared_len"] not in entry["declared_lens"]:
            entry["declared_lens"].append(report["declared_len"])
    for entry in variants.values():
        entry["declared_lens"] = sorted(entry["declared_lens"])

    dat_variants = {}
    for report in dat_reports:
        key = "%s_%s" % (report["variant"], "ok" if report["digest_ok"] else "bad")
        dat_variants[key] = dat_variants.get(key, 0) + 1

    slots_with_dat = sorted(set(infos) & set(containers))
    slots_with_thm = sorted(set(infos) & set(thumbs))
    report = {
        "schema": SCHEMA,
        "kind": "directory",
        "info_count": len(info_reports),
        "info_variants": variants,
        "info_original_valid": len(valid_infos),
        "info_reason_counts": reason_counts,
        "container_count": len(dat_reports),
        "container_variants": dat_variants,
        "thumbnail_count": len(thumb_reports),
        "thumbnail_ok": sum(1 for item in thumb_reports if item["png_ok"]),
        "thumbnail_dimensions": sorted(
            {"%dx%d" % (item["width"], item["height"]) for item in thumb_reports if item["png_ok"]}
        ),
        "slots_with_dat": len(slots_with_dat),
        "slots_with_thm": len(slots_with_thm),
        "title_consistent": len(valid_infos) == len(info_reports),
    }
    return report, derived_title


def audit_dir(directory):
    evidence = second_reverse_evidence_matches_probes()
    directory = Path(directory)
    if not directory.is_dir():
        raise ProbeError("directory does not exist")
    info_variants = {}
    container_variants = {}
    thumbnail_dims = {}
    body = {
        "decoded": 0,
        "decode_failed": 0,
        "skipped_bad_digest": 0,
        "layout_ok": 0,
        "old_core_layout": 0,
        "string_count_histogram": {},
        "frame_count_histogram": {},
        "script_prefix_zero": 0,
        "script_prefix_nonzero": 0,
        "history_slices_ok": 0,
        "history_slices_nonzero": 0,
        "history_payload_bytes": 0,
        "history_remaining_one": 0,
        "queue_slices_ok": 0,
        "history_tail_ok": 0,
    }
    xxh64_body = {
        "decoded": 0,
        "decode_failed": 0,
        "skipped_bad_digest": 0,
        "verified_bodies": 0,
        "layout_failed": 0,
        "version_header_ok": 0,
        "payload_header_ok": 0,
        "strings_ok": 0,
        "script_marker_ok": 0,
        "tail_ok": 0,
        "script_prefix_zero": 0,
        "script_prefix_nonzero": 0,
        "history_count_histogram": {},
        "queue_count_histogram": {},
    }
    for path in sorted(directory.iterdir()):
        if not path.is_file():
            continue
        if INFO_SLOT_RE.match(path.name):
            parsed = parse_info_bytes(path.read_bytes())
            entry = info_variants.setdefault(
                parsed["variant"],
                {"layout_ok": 0, "layout_bad": 0, "digest_ok": 0, "digest_bad": 0},
            )
            entry["layout_ok" if parsed["layout_ok"] else "layout_bad"] += 1
            if parsed["digest_ok"] is True:
                entry["digest_ok"] += 1
            elif parsed["digest_ok"] is False:
                entry["digest_bad"] += 1
        elif DATA_SLOT_RE.match(path.name):
            data = path.read_bytes()
            report = inspect_container(data)
            key = "%s_%s" % (
                report["variant"],
                "ok" if report["digest_ok"] else "bad",
            )
            container_variants[key] = container_variants.get(key, 0) + 1
            if report["variant"] == "xxh64":
                if not report["digest_ok"]:
                    xxh64_body["skipped_bad_digest"] += 1
                    continue
                try:
                    raw = decode_container_body(data)
                except ProbeError:
                    xxh64_body["decode_failed"] += 1
                    continue
                xxh64_body["decoded"] += 1
                prefix = inspect_xxh64_body_prefix(raw)
                if prefix["decoded_ok"]:
                    xxh64_body["verified_bodies"] += 1
                else:
                    xxh64_body["layout_failed"] += 1
                for field in (
                    "version_header_ok",
                    "payload_header_ok",
                    "strings_ok",
                    "script_marker_ok",
                    "tail_ok",
                ):
                    if prefix[field]:
                        xxh64_body[field] += 1
                if prefix["script_id"] == 0 and prefix["script_offset"] == 0:
                    xxh64_body["script_prefix_zero"] += 1
                else:
                    xxh64_body["script_prefix_nonzero"] += 1
                history_key = str(prefix["history_count"])
                xxh64_body["history_count_histogram"][history_key] = (
                    xxh64_body["history_count_histogram"].get(history_key, 0) + 1
                )
                queue_key = str(prefix["queue_count"])
                xxh64_body["queue_count_histogram"][queue_key] = (
                    xxh64_body["queue_count_histogram"].get(queue_key, 0) + 1
                )
                continue
            if report["variant"] != "md5" or not report["digest_ok"]:
                if report["variant"] == "md5":
                    body["skipped_bad_digest"] += 1
                continue
            try:
                raw = decode_container_body(data)
            except ProbeError:
                body["decode_failed"] += 1
                continue
            body["decoded"] += 1
            layout = inspect_md5_body_layout(raw)
            if layout["layout_ok"]:
                body["layout_ok"] += 1
            if layout["old_core_layout"]:
                body["old_core_layout"] += 1
            prefix = inspect_md5_body_prefix(raw)
            string_key = str(prefix["string_count"])
            body["string_count_histogram"][string_key] = (
                body["string_count_histogram"].get(string_key, 0) + 1
            )
            frame_key = str(prefix["frame_count"])
            body["frame_count_histogram"][frame_key] = (
                body["frame_count_histogram"].get(frame_key, 0) + 1
            )
            if prefix["script_id"] == 0 and prefix["script_offset"] == 0:
                body["script_prefix_zero"] += 1
            else:
                body["script_prefix_nonzero"] += 1
            history = inspect_body_history(raw)
            if history["slices_ok"]:
                body["history_slices_ok"] += 1
            if history["queue_slices_ok"]:
                body["queue_slices_ok"] += 1
            if history["tail_ok"]:
                body["history_tail_ok"] += 1
            if history["nonzero_slices"] > 0:
                body["history_slices_nonzero"] += 1
            body["history_payload_bytes"] += history["payload_bytes"]
            if history["remaining_bytes"] == 1:
                body["history_remaining_one"] += 1
        elif THM_SLOT_RE.match(path.name):
            report = inspect_png(path.read_bytes())
            if report["png_ok"]:
                dims = "%dx%d" % (report["width"], report["height"])
                thumbnail_dims[dims] = thumbnail_dims.get(dims, 0) + 1
    return {
        "schema": SCHEMA,
        "kind": "reverse-audit",
        "evidence": evidence,
        "info_variants": info_variants,
        "container_variants": container_variants,
        "thumbnail_dimensions": thumbnail_dims,
        "body_prefix": body,
        "xxh64_body": xxh64_body,
    }


def write_files_map(directory):
    directory = Path(directory)
    result = {}
    for path in sorted(directory.iterdir()):
        if path.is_file():
            result[path.name] = path.read_bytes()
    return result


def run_native_write(probe, source_dir, destination):
    command = [str(probe), "native-write", str(source_dir), str(destination)]
    completed = subprocess.run(
        command,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=600,
    )
    if completed.returncode != 0:
        raise ProbeError("native-write failed: %s" % completed.stderr.strip()[:200])
    return completed.stdout


def command_self_test(args):
    checks = []
    checks.append(("xxh64_empty", xxh64(b"", 0) == 0xEF46DB3751D8E999))
    checks.append(("xxh64_abc", xxh64(b"abc", 0) == 0x44BC2CF5AD770999))
    checks.append(
        ("xxh64_long_deterministic", xxh64(bytes(range(256)) * 9, 0) == xxh64(bytes(range(256)) * 9, 0))
    )
    synthetic_title = "Probe Sample"
    valid_date = (2026, 12, 20, 0, 6, 0)
    for variant in ("md5", "xxh64"):
        valid = build_synthetic_info(variant, synthetic_title, valid_date)
        report, title = inspect_info(valid, synthetic_title, 2026)
        checks.append(("%s_valid_accepted" % variant, report["original_valid"]))
        checks.append(("%s_title_roundtrip" % variant, title == synthetic_title))
        wrong = inspect_info(valid, "Other Sample", 2026)[0]
        checks.append(("%s_wrong_title_rejected" % variant, "title_mismatch" in wrong["original_reasons"]))
        future = build_synthetic_info(variant, synthetic_title, (2027, 1, 1, 0, 0, 0))
        checks.append(
            ("%s_future_year_rejected" % variant, "date_year_out_of_range" in inspect_info(future, synthetic_title, 2026)[0]["original_reasons"])
        )
        bad_month = build_synthetic_info(variant, synthetic_title, (2026, 13, 1, 0, 0, 0))
        checks.append(
            ("%s_bad_month_rejected" % variant, "date_field_out_of_range" in inspect_info(bad_month, synthetic_title, 2026)[0]["original_reasons"])
        )
        bad_hour = build_synthetic_info(variant, synthetic_title, (2026, 12, 20, 24, 0, 0))
        checks.append(
            ("%s_bad_hour_rejected" % variant, "date_field_out_of_range" in inspect_info(bad_hour, synthetic_title, 2026)[0]["original_reasons"])
        )
        bad_second = build_synthetic_info(variant, synthetic_title, (2026, 12, 20, 0, 0, 60))
        checks.append(
            ("%s_bad_second_rejected" % variant, "date_field_out_of_range" in inspect_info(bad_second, synthetic_title, 2026)[0]["original_reasons"])
        )
        utf8_title = "Probe 样本"
        utf8_record = build_synthetic_info(variant, utf8_title, valid_date)
        utf8_report, utf8_decoded = inspect_info(utf8_record, utf8_title, 2026)
        checks.append(
            (
                "%s_new_slot_utf8_title_accepted" % variant,
                utf8_report["layout_ok"]
                and utf8_report["original_valid"]
                and utf8_decoded == utf8_title,
            )
        )
        blank = build_default_info(variant)
        blank_report = inspect_info(blank, synthetic_title, 2026)[0]
        checks.append(
            (
                "%s_default_rejected" % variant,
                blank_report["layout_ok"]
                and not blank_report["original_valid"]
                and "title_empty" in blank_report["original_reasons"]
                and "date_year_out_of_range" in blank_report["original_reasons"],
            )
        )
        corrupted = bytearray(blank)
        corrupted[0] ^= 0xFF
        if variant == "xxh64":
            checks.append(
                ("xxh64_digest_rejected", not inspect_info(bytes(corrupted), synthetic_title, 2026)[0]["original_valid"])
            )
        else:
            checks.append(
                ("md5_declared_len_rejected", "declared_len_mismatch" in inspect_info(bytes(corrupted), synthetic_title, 2026)[0]["layout_reasons"])
            )

    payload = b"probe-payload-for-digest"
    md5_container = SAVEDATA_MAGIC + hashlib.md5(payload).digest() + payload
    md5_report = inspect_container(md5_container)
    checks.append(("container_md5", md5_report["variant"] == "md5" and md5_report["digest_ok"]))
    xxh_container = SAVEDATA_MAGIC + xxh64(payload, 0).to_bytes(8, "little") + payload
    xxh_report = inspect_container(xxh_container)
    checks.append(("container_xxh64", xxh_report["variant"] == "xxh64" and xxh_report["digest_ok"]))
    broken = bytearray(md5_container)
    broken[-1] ^= 1
    checks.append(("container_md5_digest_rejected", not inspect_container(bytes(broken))["digest_ok"]))
    xxh_broken = bytearray(xxh_container)
    xxh_broken[-1] ^= 1
    checks.append(("container_xxh64_digest_rejected", not inspect_container(bytes(xxh_broken))["digest_ok"]))

    a_extended = build_synthetic_info("xxh64", synthetic_title, valid_date)
    checks.append(
        (
            "a_extended_field_area_ends_at_3612",
            EXTENDED_INFO_HEADER_LEN
            + sum(2 + capacity for capacity in EXTENDED_INFO_FIELD_CAPACITIES)
            == EXTENDED_INFO_FILE_LEN - EXTENDED_INFO_TAIL_LEN
            == 3612,
        )
    )
    bad_version = bytearray(a_extended)
    struct.pack_into("<I", bad_version, EXTENDED_INFO_FILE_LEN - 4, 3)
    bad_version_report = inspect_info(
        rehash_extended_bytes(bad_version), synthetic_title, 2026
    )[0]
    checks.append(
        (
            "a_extended_version_rejected",
            "version_mismatch" in bad_version_report["layout_reasons"]
            and not bad_version_report["layout_ok"],
        )
    )
    bad_declared = bytearray(a_extended)
    struct.pack_into("<I", bad_declared, 8, 3599)
    bad_declared_report = inspect_info(
        rehash_extended_bytes(bad_declared), synthetic_title, 2026
    )[0]
    checks.append(
        (
            "a_extended_declared_len_rejected",
            "declared_len_mismatch" in bad_declared_report["layout_reasons"],
        )
    )
    bad_capacity = bytearray(a_extended)
    struct.pack_into("<H", bad_capacity, EXTENDED_INFO_HEADER_LEN, 127)
    bad_capacity_report = inspect_info(
        rehash_extended_bytes(bad_capacity), synthetic_title, 2026
    )[0]
    checks.append(("a_extended_capacity_rejected", not bad_capacity_report["layout_ok"]))
    checks.append(
        (
            "a_extended_rejects_compact_layout",
            parse_info_bytes(build_synthetic_info("md5", synthetic_title, valid_date))[
                "variant"
            ]
            == "compact_md5"
            and len(build_synthetic_info("md5", synthetic_title, valid_date))
            != EXTENDED_INFO_FILE_LEN,
        )
    )
    a_body = build_xxh64_body(7, 0x279)
    a_body_prefix = inspect_xxh64_body_prefix(a_body)
    checks.append(
        (
            "a_body_prefix_reads_recorded_script_position",
            a_body_prefix["decoded_ok"]
            and a_body_prefix["version_header_ok"]
            and a_body_prefix["payload_header_ok"]
            and a_body_prefix["strings_ok"]
            and a_body_prefix["script_marker_ok"]
            and a_body_prefix["script_id"] == 7
            and a_body_prefix["script_offset"] == 0x279
            and a_body_prefix["history_count"] == 0
            and a_body_prefix["queue_count"] == BODY_XXH64_QUEUE_RECORDS,
        )
    )
    broken_a_body = inspect_xxh64_body_prefix(a_body[:-1])
    checks.append(("a_body_truncated_rejected", not broken_a_body["decoded_ok"]))

    reverse_evidence = second_reverse_evidence_matches_probes()
    checks.append(("reverse_evidence_matches_probes", reverse_evidence["passed"]))
    for name in reverse_evidence["failed"]:
        checks.append(("reverse_" + name, False))

    passed = all(flag for _, flag in checks)
    result = {
        "schema": SCHEMA,
        "kind": "self-test",
        "passed": passed,
        "checks": len(checks),
        "failed": [name for name, flag in checks if not flag],
        "reverse_checks": reverse_evidence["checks"],
        "xxh64_empty": "%016x" % xxh64(b"", 0),
        "xxh64_abc": "%016x" % xxh64(b"abc", 0),
    }
    _emit(result)
    return 0 if passed else 1


def command_check_info(args):
    path = Path(args.info)
    data = path.read_bytes()
    now_year = args.now_year if args.now_year is not None else 2026
    report, _ = inspect_info(data, args.title, now_year)
    report["schema"] = SCHEMA
    report["kind"] = "info"
    _emit(report)
    return 0


def command_check_container(args):
    data = Path(args.dat).read_bytes()
    report = inspect_container(data)
    report["schema"] = SCHEMA
    report["kind"] = "container"
    _emit(report)
    return 0


def command_analyze(args):
    report, _ = analyze_dir(args.dir, args.now_year, args.title)
    _emit(report)
    return 0


def command_audit(args):
    report = audit_dir(args.dir)
    _emit(report)
    return 0 if report["evidence"]["passed"] else 1


def command_default_info(args):
    now_year = args.now_year if args.now_year is not None else 2026
    variants = {}
    for variant in ("md5", "xxh64"):
        data = build_default_info(variant)
        report, _ = inspect_info(data, None, now_year)
        variants[variant] = {
            "layout_ok": report["layout_ok"],
            "original_valid": report["original_valid"],
            "original_reasons": report["original_reasons"],
            "declared_len": report["declared_len"],
            "length": len(data),
            "file_hash": _short_hash(data),
        }
    _emit(
        {
            "schema": SCHEMA,
            "kind": "default-info",
            "variants": variants,
            "both_rejected": all(
                item["layout_ok"] and not item["original_valid"]
                for item in variants.values()
            ),
        }
    )
    return 0


def command_oracle(args):
    probe = Path(args.probe)
    source_dir = Path(args.source_dir)
    if not probe.is_file():
        raise ProbeError("probe binary does not exist")
    now_year = args.now_year if args.now_year is not None else 2026
    source_report, title = analyze_dir(source_dir, now_year, None)
    failures = []
    if source_report["info_count"] == 0 or source_report["container_count"] == 0:
        failures.append("source_empty")
    if source_report["info_original_valid"] != source_report["info_count"]:
        failures.append("source_info_not_valid")
    if source_report["title_consistent"] is not True:
        failures.append("source_title_inconsistent")
    if not all(digest_key.endswith("_ok") for digest_key in source_report["container_variants"]):
        failures.append("source_container_digest")

    default_variants = {}
    for variant in ("md5", "xxh64"):
        data = build_default_info(variant)
        report, _ = inspect_info(data, title, now_year)
        default_variants[variant] = {
            "layout_ok": report["layout_ok"],
            "original_valid": report["original_valid"],
            "original_reasons": report["original_reasons"],
            "file_hash": _short_hash(data),
        }
    if not all(
        item["layout_ok"] and not item["original_valid"]
        for item in default_variants.values()
    ):
        failures.append("default_info_unexpected_acceptance")

    new_slot_variants = {}
    for variant in ("md5", "xxh64"):
        data = build_synthetic_info(variant, title, (now_year, 12, 20, 0, 6, 0))
        report, decoded_title = inspect_info(data, title, now_year)
        new_slot_variants[variant] = {
            "layout_ok": report["layout_ok"],
            "original_valid": report["original_valid"],
            "original_reasons": report["original_reasons"],
            "title_matches": decoded_title == title,
            "declared_len": report["declared_len"],
            "length": len(data),
            "file_hash": _short_hash(data),
        }
        if not (report["layout_ok"] and report["original_valid"] and decoded_title == title):
            failures.append("new_slot_info_not_accepted")

    container_layouts = {}
    for variant in ("md5", "xxh64"):
        payload = b"variant-container-layout"
        if variant == "md5":
            data = SAVEDATA_MAGIC + hashlib.md5(payload).digest() + payload
        else:
            data = SAVEDATA_MAGIC + xxh64(payload, 0).to_bytes(8, "little") + payload
        report = inspect_container(data)
        container_layouts[variant] = {
            "variant": report["variant"],
            "digest_ok": report["digest_ok"],
            "length": len(data),
            "file_hash": _short_hash(data),
        }
        if report["variant"] != variant or not report["digest_ok"]:
            failures.append("container_layout_not_accepted")

    source_files = write_files_map(source_dir)
    with tempfile.TemporaryDirectory(prefix="reverse-probe-") as temporary:
        root = Path(temporary)
        first = root / "first"
        second = root / "second"
        first.mkdir()
        second.mkdir()
        run_native_write(probe, source_dir, first)
        run_native_write(probe, source_dir, second)
        first_files = write_files_map(first)
        second_files = write_files_map(second)
        deterministic = first_files == second_files
        if not deterministic:
            failures.append("native_write_not_deterministic")

        written_report, written_title = analyze_dir(first, now_year, title)
        if written_title != title:
            failures.append("written_title_mismatch")
        if written_report["info_original_valid"] != written_report["info_count"]:
            failures.append("written_info_not_valid")
        if not all(
            digest_key.endswith("_ok")
            for digest_key in written_report["container_variants"]
        ):
            failures.append("written_container_digest")

        comparison = {}
        for ext in ("dat", "info", "thm"):
            same = 0
            different = 0
            missing = 0
            for name, data in sorted(first_files.items()):
                if not name.lower().endswith("." + ext):
                    continue
                if name not in source_files:
                    missing += 1
                elif source_files[name] == data:
                    same += 1
                else:
                    different += 1
            comparison["%s_same" % ext] = same
            comparison["%s_different" % ext] = different
            comparison["%s_not_in_source" % ext] = missing
        if comparison["dat_different"] or comparison["dat_not_in_source"]:
            failures.append("roundtrip_dat_changed")
        if comparison["info_different"] or comparison["info_not_in_source"]:
            failures.append("roundtrip_info_changed")
        if comparison["thm_different"] == 0:
            failures.append("thumbnail_not_reencoded")

        output_map_digest = _short_hash(
            b"".join(
                name.encode("utf-8") + b"\0" + _short_hash(data).encode("ascii")
                for name, data in sorted(first_files.items())
            )
        )

    report = {
        "schema": SCHEMA,
        "kind": "oracle",
        "passed": not failures,
        "failures": failures,
        "source": source_report,
        "default_info": default_variants,
        "new_slot_info": new_slot_variants,
        "container_layouts": container_layouts,
        "native_write": {
            "deterministic": deterministic,
            "comparison": comparison,
            "written": written_report,
            "output_map_digest": output_map_digest,
        },
        "evidence_bound": {
            "source_samples_validate": source_report["info_original_valid"] == source_report["info_count"],
            "core_default_info_rejected": all(
                item["layout_ok"] and not item["original_valid"]
                for item in default_variants.values()
            ),
            "new_slot_info_accepted": all(
                item["layout_ok"] and item["original_valid"] and item["title_matches"]
                for item in new_slot_variants.values()
            ),
            "xxh64_new_slot_info_accepted": new_slot_variants["xxh64"]["layout_ok"]
            and new_slot_variants["xxh64"]["original_valid"]
            and new_slot_variants["xxh64"]["title_matches"],
            "md5_new_slot_info_accepted": new_slot_variants["md5"]["layout_ok"]
            and new_slot_variants["md5"]["original_valid"]
            and new_slot_variants["md5"]["title_matches"],
            "container_layouts_accepted": all(
                item["variant"] == key and item["digest_ok"]
                for key, item in container_layouts.items()
            ),
            "imported_records_roundtrip_exact": comparison.get("dat_different") == 0
            and comparison.get("info_different") == 0,
        },
    }
    _emit(report)
    return 0 if not failures else 1


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    subparsers.add_parser("self-test")

    check_info = subparsers.add_parser("check-info")
    check_info.add_argument("--info", required=True)
    check_info.add_argument("--title")
    check_info.add_argument("--now-year", type=int)

    check_container = subparsers.add_parser("check-container")
    check_container.add_argument("--dat", required=True)

    analyze = subparsers.add_parser("analyze")
    analyze.add_argument("--dir", required=True)
    analyze.add_argument("--now-year", type=int)
    analyze.add_argument("--title")

    audit = subparsers.add_parser("audit")
    audit.add_argument("--dir", required=True)

    default_info = subparsers.add_parser("default-info")
    default_info.add_argument("--now-year", type=int)

    oracle = subparsers.add_parser("oracle")
    oracle.add_argument("--probe", required=True)
    oracle.add_argument("--source-dir", required=True)
    oracle.add_argument("--now-year", type=int)
    return parser


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "self-test":
            return command_self_test(args)
        if args.command == "check-info":
            return command_check_info(args)
        if args.command == "check-container":
            return command_check_container(args)
        if args.command == "analyze":
            return command_analyze(args)
        if args.command == "audit":
            return command_audit(args)
        if args.command == "default-info":
            return command_default_info(args)
        if args.command == "oracle":
            return command_oracle(args)
        raise ProbeError("unknown command")
    except (ProbeError, OSError, ValueError) as error:
        _emit({"schema": SCHEMA, "kind": "error", "error": type(error).__name__, "detail": str(error)[:200]})
        return 2


if __name__ == "__main__":
    sys.exit(main())
