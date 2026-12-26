"""Check references and declared flag extents without running an interpreter.

Run alongside static_inventory.py against the multilingual layout. Only counts,
never script strings, are emitted. A covered range says nothing about which bits
the native runtime would set or the moment at which it would set them.
"""
import argparse
from collections import Counter
from pathlib import Path
import struct
import re

from static_inventory import Inventory, edges, exprs, label, mnemonics, read16, signed


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unpack_labels(raw):
    require(raw.startswith(b"LZW\0"), "not the recorded label layout")
    size, count = struct.unpack_from("<II", raw, 4)
    pos = 12 + 8 * count
    require(pos <= len(raw) and size <= 16 << 20, "invalid label extent")
    result = bytearray()
    for block in range(count):
        words, expected = struct.unpack_from("<II", raw, 12 + 8 * block)
        end = pos + words * 2
        require(end <= len(raw), "truncated label data")
        table = [bytes([n]) for n in range(256)] + [None]
        previous = None
        begin = len(result)
        for code, in struct.iter_unpack("<H", raw[pos:end]):
            require(code != 256 and code <= len(table), "invalid label code")
            if code == len(table):
                require(previous, "invalid first label code")
                value = previous + previous[:1]
            else:
                value = table[code]
            if previous is not None:
                table.append(previous + value[:1])
            require(len(result) + len(value) <= size, "label output overflow")
            result.extend(value)
            previous = value
        require(len(result) - begin == expected, "wrong label block length")
        pos = end
    require(pos == len(raw) and len(result) == size, "invalid final label length")
    return result.decode("utf-8").splitlines()


def label_inventory(inv):
    rows = unpack_labels(inv.entry("_scr_label"))
    require(rows and not rows[0], "missing reserved label row")
    named = Counter()
    unnamed = 0
    for slot, row in enumerate(rows[1:], 1):
        for field in row.split(","):
            if not field:
                continue
            match = re.fullmatch(r"([^:]*):(\d+)\((\d+)\)", field)
            require(match, "invalid label record")
            key = slot, int(match[2])
            require(key in inv.index, f"unresolved label {key}")
            if match[1]:
                named[key] += 1
            else:
                unnamed += 1
    checked = Counter()
    for op in inv.index.values():
        if op.name not in ("FARCALL", "GOSUB", "JUMP"):
            continue
        target = next(iter(edges(op, inv.symbols)))[1]
        if op.name == "JUMP" and not label(op.body)[1]:
            require(target[1] == 0 and target in inv.index, "invalid implicit entry")
            checked["implicit"] += 1
        else:
            require(target in named, f"explicit {op.name} misses label {op.key}")
            checked[op.name] += 1
    print("label rows", len(rows) - 1, "named", sum(named.values()),
          "unique targets", len(named), "anonymous", unnamed, "edges", dict(checked))


def string_inventory(inv):
    capacity = {}
    entries = set()
    for op in inv.scripts[inv.symbols["_varstr"]]:
        if op.name == "VARSTR_ALLOC":
            slot, *values = struct.unpack("<4H", op.body)
            require(slot not in capacity, "duplicate allocation")
            capacity[slot] = values
            continue
        require(op.name == "VARSTR_SET", "unexpected declaration")
        name, tail = label(op.body)
        pair = inv.symbols[name], read16(tail)
        require(pair not in entries, "duplicate local string")
        entries.add(pair)
        tail = tail[2:]
        for _ in range(3):
            _, tail = label(tail)
        require(not tail, "trailing string data")
    refs = Counter()
    logs = Counter()
    quoted = Counter()
    for op in inv.index.values():
        if op.name == "VARSTR" and read16(op.body) < 101 and read16(op.body, 2) == 0:
            refs[op.slot, read16(op.body, 4)] += 1
        if op.name == "LOG_BEGIN":
            tail = op.body[3:]
            widths = []
            for _ in range(3):
                widths.append("empty" if signed(tail) == 0 else "wide")
                require(signed(tail) >= 0, "unexpected narrow text")
                _, tail = label(tail)
            require(len(tail) == 1, "trailer size")
            logs[tuple(widths)] += 1
        if op.name in ("IFN", "IFY"):
            for _, expression in exprs(op):
                if '"' in expression:
                    quoted[op.name] += 1
    require(not (refs.keys() - entries), "unresolved local strings")
    print("allocations", len(capacity), "owners", len({x for x, _ in entries}),
          "declarations", len(entries), "references", sum(refs.values()),
          "unreferenced", len(entries - refs.keys()))
    print("log slots", dict(logs), "quoted tests", dict(quoted))


def select_span(op, tasks):
    if op.name == "SELECT":
        text, _ = label(op.body[8:])
        return op.name, read16(op.body, 6), 1 + 2 * (1 + text.count("$d"))
    if op.name != "TASK":
        return None
    name = tasks[read16(op.body)]
    if name == "DebugSelect":
        text, _ = label(op.body[12:])
        return name, read16(op.body, 8), 2 + text.count("$d")
    if name in ("ShimakingSelect", "GraphicDialog", "MapSelectRB", "ShimaponSelect"):
        return name, read16(op.body, 8), 17
    return None


def flag_inventory(inv):
    seen = set()
    totals = Counter()
    groups = Counter()
    for row in inv.scripts[inv.symbols["_arflag"]]:
        require(row.name == "ARFLAGSET", "unexpected flag declaration")
        slot, *counts = struct.unpack("<5H", row.body)
        require(slot not in seen, "duplicate flag declaration")
        seen.add(slot)
        raw = inv.payload[slot - 1][1]
        tags = [[], [], [], []]
        for op in inv.scripts[slot]:
            if op.flag in (2, 3):
                tag = read16(raw, op.pc + 6)
                group = tag >> 14
                tags[group].append(tag & 0x3FFF)
                groups[group, op.name] += 1
            span = select_span(op, inv.tasks)
            if span is not None:
                name, base, length = span
                require(base >> 14 == 1, "wrong selector tag")
                begin = base & 0x3FFF
                tags[1].extend(range(begin, begin + length))
                groups[1, name] += 1
        for group, size in enumerate(counts):
            require(sorted(tags[group]) == list(range(size)),
                    f"holes, duplicates or overflow in S{slot} group {group}")
            totals[group] += size
    print("flag declarations", len(seen), "resolved slots", dict(sorted(totals.items())))
    print("group sites", dict(sorted(groups.items())))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--pak", type=Path, required=True)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--root-slot", type=int, required=True)
    args = parser.parse_args()
    inv = Inventory(args.pak, mnemonics(args.exe), args.root_slot)
    label_inventory(inv)
    string_inventory(inv)
    flag_inventory(inv)


if __name__ == "__main__":
    main()
