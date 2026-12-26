"""Read the MSVC x64 class metadata without mapping a PE or assuming instruction bytes.

A vtable slot identifies an address referenced by that class. It is not a
class-specific implementation, a method name, a calling convention or a
bytecode dispatch index. All file offsets are derived from the section table.
"""
import argparse
import csv
import json
import re
import struct
from collections import Counter, defaultdict
from pathlib import Path


def check(condition, error):
    if not condition:
        raise ValueError(error)


def table_evidence(exe):
    buf = exe.read_bytes()
    check(buf.startswith(b"MZ"), "expected a PE")
    pe, = struct.unpack_from("<I", buf, 60)
    check(buf[pe:pe + 4] == b"PE\0\0", "bad PE signature")
    arch, count = struct.unpack_from("<2H", buf, pe + 4)
    optional, = struct.unpack_from("<H", buf, pe + 20)
    magic, = struct.unpack_from("<H", buf, pe + 24)
    check(arch == 0x8664 and magic == 0x20B, "expected x64 PE32+")
    base, = struct.unpack_from("<Q", buf, pe + 48)
    sections = {}
    for i in range(count):
        at = pe + 24 + optional + 40*i
        raw, vsize, rva, size, offset = struct.unpack_from("<8s4I", buf, at)
        check(offset + size <= len(buf), "truncated section")
        sections[raw.rstrip(b"\0").decode("ascii")] = rva, buf[offset:offset+min(size, vsize)]
    rva, rdata = sections[".rdata"]
    dva, data = sections[".data"]
    text, body = sections[".text"]
    _, unwind = sections[".pdata"]
    funcs = {begin: end for begin, end, _ in struct.iter_unpack("<3I", unwind)
             if text <= begin < end <= text + len(body)}
    types = {}
    for match in re.finditer(rb"\.\?A[VU][^\0]{1,800}@@\0", data):
        start = match.start() - 16
        if start < 0 or start % 8:
            continue
        types[dva+start] = match.group()[:-1].decode("ascii", errors="replace")

    def words(address, count):
        pos = address - rva
        if pos < 0 or pos + count*4 > len(rdata):
            return ()
        return struct.unpack_from(f"<{count}I", rdata, pos)

    def hierarchy(td, chd):
        header = words(chd, 4)
        if not header or header[0] != 0 or not 1 <= header[2] <= 1024:
            return []
        bases = words(header[3], header[2])
        descriptors = [words(entry, 1) for entry in bases]
        if not descriptors or descriptors[0] != (td,) or not all(descriptors):
            return []
        return [types.get(item[0], "?") for item in descriptors]

    tables = {}
    slots = []
    for location in range(0, len(rdata)-15, 8):
        pointer, = struct.unpack_from("<Q", rdata, location)
        col = pointer - base
        header = words(col, 6)
        if not header or header[0] != 1 or header[-1] != col:
            continue
        _, offset, _, td, chd, _ = header
        # A template argument referencing a task is not itself a task class.
        if td not in types or not types[td].endswith("@task@@"):
            continue
        parents = hierarchy(td, chd)
        if not parents:
            continue
        start = location + 8
        vt = base + rva + start
        name = types[td]
        row = dict(name=name, offset=offset, col=hex(pointer), type_va=hex(base+td),
                   hierarchy=parents, table=hex(vt), pointers=[])
        for i in range(start, len(rdata)-7, 8):
            target, = struct.unpack_from("<Q", rdata, i)
            addr = target - base
            if not text <= addr < text+len(body):
                break
            end = funcs.get(addr)
            slots.append((name, hex(vt), (i-start)//8, hex(base+rva+i), hex(target),
                          hex(base+end) if end else ""))
            row["pointers"].append(hex(target))
        if row["pointers"]:
            tables[hex(vt)] = row
    check(tables, "no complete task vtable chains")
    return tables, slots


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    tables, slots = table_evidence(args.exe)
    owners = defaultdict(set)
    for name, _, _, _, target, _ in slots:
        owners[target].add(name)
    classes = {row["name"] for row in tables.values()}
    print("task classes", len(classes), "tables", len(tables), "slots", len(slots))
    print("task-base descendants", sum(".?AVcTask@@" in t["hierarchy"] for t in tables.values()))
    print("table lengths", dict(sorted(Counter(len(t["pointers"]) for t in tables.values()).items())))
    print("targets", len(owners), "distinct unwind starts", len({s[4] for s in slots if s[-1]}))
    print("targets appearing in a single task class", sum(len(x) == 1 for x in owners.values()))
    if args.out:
        args.out.mkdir(parents=True, exist_ok=False)
        with (args.out / "slots.tsv").open("w", encoding="utf8", newline="") as f:
            writer = csv.writer(f, delimiter="\t", lineterminator="\n")
            writer.writerow(("type", "table", "index", "entry", "target", "unwind_end"))
            writer.writerows(slots)
        (args.out / "classes.json").write_text(
            json.dumps(tables, indent=2, ensure_ascii=False) + "\n", encoding="utf8")


if __name__ == "__main__":
    main()
