"""Locate contiguous keyframe tables by structure, without loading the executable.

The reported stream numbers are relative to the physical table. They are not
CUSTOMMOVE operands. A paired range describes timing evidence, not a proof
that a particular callback reads the corresponding data.
"""
from collections import Counter
from pathlib import Path
import argparse
import csv
import hashlib
import json
import struct

from static_inventory import Inventory, mnemonics, read16, signed
from static_vtables import check


def sections(path):
    exe = path.read_bytes()
    check(exe[:2] == b'MZ', "PE expected")
    pe, = struct.unpack_from('<I', exe, 60)
    check(exe[pe:pe+4] == b'PE\0\0', 'PE signature')
    arch, n = struct.unpack_from('<HH', exe, pe+4)
    size, = struct.unpack_from('<H', exe, pe+20)
    check(arch == 0x8664 and 0 < n < 96, 'x64 section table')
    base, = struct.unpack_from('<Q', exe, pe+48)
    for i in range(n):
        name, vlen, rva, length, off = struct.unpack_from('<8s4I', exe, pe+24+size+i*40)
        if name.rstrip(b'\0') not in (b'.rdata', b'.data'):
            continue
        check(off+length <= len(exe), 'section size')
        yield base, name.rstrip(b'\0').decode(), rva, exe[off:off+min(vlen, length)]


def stream(data, start):
    if start + 32 > len(data):
        return None
    origin, first = struct.unpack_from('<ii', data, start)
    if origin != 0 or abs(first) > 65535:
        return None
    pos = start + 8
    spans = []
    while pos+8 <= len(data) and len(spans) <= 512:
        begin, end = struct.unpack_from('<ii', data, pos)
        if begin == 0x7fffffff and end == 0 and spans:
            return pos + 8, (first, tuple(spans))
        if pos+16 > len(data) or not 0 <= begin < end <= 60000:
            return None
        target, kind = struct.unpack_from('<ii', data, pos+8)
        if abs(target) > 65535 or kind not in (0, 1, 2):
            return None
        if not spans and begin != 0:
            return None
        if spans and (begin < spans[-1][0] or end < spans[-1][1]):
            return None
        spans.append((begin, end, target, kind))
        pos += 16
    return None


def tables(path):
    for base, name, rva, data in sections(path):
        for shift in range(0, 16, 4):
            pos = shift
            while pos < len(data):
                start, rows = pos, []
                while (part := stream(data, pos)):
                    rows.append((base+rva+pos, part[1]))
                    pos = part[0]
                if len(rows) >= 2:
                    yield name, rva+start, data[start:pos], rows
                if not rows:
                    pos += 16


def contexts(inv):
    # Local succession only. Do not cross calls / branches and do not
    # infer execution or duration from a listing with unresolved control flow.
    count = Counter()
    stopped = Counter()
    next_load = Counter()
    until_clear = {}
    for code in inv.scripts.values():
        for i, op in enumerate(code):
            if op.name != 'CUSTOMMOVE':
                continue
            check(len(op.body) == 4, 'motion selector field')
            layer, selector = struct.unpack('<HH', op.body)
            count[selector] += 1
            if not selector:
                continue
            elapsed = 0
            for other in code[i+1:i+301]:
                if other.name in ('FARCALL', 'FARRETURN', 'GOTO', 'IFN', 'IFY', 'JUMP',
                                  'GOSUB', 'RETURN', 'END', 'SELECT'):
                    break
                if other.name == 'MESSAGE':
                    elapsed = None
                if other.name == 'WAIT' and elapsed is not None:
                    if len(other.body) < 2 or signed(other.body) < 0:
                        elapsed = None
                    else:
                        elapsed += signed(other.body)
                if other.name not in ('INIT', 'IMAGELOAD', 'CUSTOMMOVE', 'STOP', 'MOVE'):
                    continue
                if read16(other.body) != layer:
                    continue
                if other.name == 'CUSTOMMOVE' and read16(other.body, 2) == 0:
                    stopped[selector] += 1
                elif other.name in ('IMAGELOAD', 'INIT'):
                    next_load[selector] += 1
                    if elapsed:
                        until_clear.setdefault(selector, Counter())[elapsed] += 1
                break
    return [(n, count[n], stopped[n], next_load[n], sorted(until_clear.get(n, {}).items()))
            for n in sorted(count)]


def analyze(exe, inv, out):
    found = list(tables(exe))
    check(bool(found), 'no repeated keyframe structure')
    name, rva, blob, rows = max(found, key=lambda t: len(t[3]))
    check(sum(len(x[3]) == len(rows) for x in found) == 1, 'ambiguous table')
    out.mkdir(exist_ok=False, parents=True)
    groups = {}
    modes = Counter()
    with (out / 'streams.tsv').open('w', encoding='utf8', newline='') as f:
        writer = csv.writer(f, delimiter='\t', lineterminator='\n')
        writer.writerow('index va first_identical intervals last_end gaps overlaps modes'.split())
        for i, (addr, (v0, spans)) in enumerate(rows):
            first = groups.setdefault((v0, spans), i)
            modes.update(p[3] for p in spans)
            delta = [b[0]-a[1] for a, b in zip(spans, spans[1:])]
            writer.writerow([i, hex(addr), first, len(spans), spans[-1][1],
                             sum(x > 0 for x in delta), sum(x < 0 for x in delta),
                             ','.join(str(x) for x in sorted({p[3] for p in spans}))])
    selectors = contexts(inv)
    with (out / 'selectors.tsv').open('w', encoding='utf8', newline='') as f:
        writer = csv.writer(f, delimiter='\t', lineterminator='\n')
        writer.writerow('operand sites next_zero next_reload waits_to_reload'.split())
        writer.writerows(selectors)
    summary = dict(section=name, rva=rva, bytes=len(blob), streams=len(rows), unique_streams=len(groups),
                   modes=dict(modes), sha256=hashlib.sha256(blob).hexdigest(),
                   positive_selectors=sum(n > 0 for n, *_ in selectors),
                   positive_sites=sum(c for n, c, *_ in selectors if n),
                   cancellation_sites=sum(c for n, c, *_ in selectors if not n),
                   proven_bindings=0)
    (out / 'summary.json').write_text(json.dumps(summary, sort_keys=True, indent=2)+'\n', encoding='utf8')
    return summary


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    for flag in ['exe', 'pak', 'out']:
        parser.add_argument('--'+flag, type=Path, required=True)
    parser.add_argument('--root-slot', type=int, default=6)
    args = parser.parse_args()
    print(analyze(args.exe, Inventory(args.pak, mnemonics(args.exe), args.root_slot), args.out))
