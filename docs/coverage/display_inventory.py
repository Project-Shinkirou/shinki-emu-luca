"""Read-only census of animation strips, manuals and timed display tasks."""
from collections import Counter, defaultdict
from pathlib import Path
import argparse
import json
import re
import struct

from static_inventory import Inventory, mnemonics, read16
from static_vtables import check


def sprites(path, *, original=False):
    with path.open('rb') as f:
        size, n, first, unit, sub, *_, flags = struct.unpack('<9I', f.read(36))
        check(0 < size <= 16*1024*1024 and 0 < n <= 65536, 'invalid bounds')
        check(flags & 1024 and flags & 7 < 5, 'named PAK expected')
        f.seek(0)
        data = f.read(size)
        start = 36+4*(1, 2, 4, 5, 7)[flags & 7]
        at = sub or struct.unpack_from('<I', data, start-4)[0]
        names = data[at:].split(b'\0')[int(bool(sub)):]
        check(len(names) >= n, 'missing names')
        for i in range(n):
            block, length = struct.unpack_from('<II', data, start+8*i)
            if not length:
                continue
            f.seek(unit*block)
            buf = f.read(28)
            magic, head, width, height, depth, _, x, y, _, _, w, h = struct.unpack('<4sI10H', buf)
            if not magic.startswith(b'CZ'):
                continue
            name = names[i].decode('utf8')
            yield first+i, name if original else name.lower(), (width, height, depth), (x, y, w, h)


def book(path):
    found = defaultdict(set)
    links = defaultdict(list)
    for _, name, (w, h, _), (x, y, cw, ch) in sprites(path):
        item = re.fullmatch(r'(.*)manual(\d+)(?:_linkto_(\d+)_(\d+))?', name)
        if not item:
            continue
        prefix, page, local, dest = item.groups()
        check(0 < w <= cw-x and 0 < h <= ch-y, 'outside authored canvas')
        if dest:
            links[prefix].append((int(page), int(local), int(dest)))
        else:
            check(int(page) not in found[prefix], 'duplicate page')
            found[prefix].add(int(page))
    check(links.keys() <= found.keys(), 'link without book')
    for prefix, items in links.items():
        check(all(p in found[prefix] and d in found[prefix] for p, _, d in items), 'broken link')
        check(len({(p, i) for p, i, _ in items}) == len(items), 'duplicate link id')
    return {prefix or 'default': [len(v), len(links[prefix])] for prefix, v in found.items()}


def groups(path):
    strips = defaultdict(list)
    for word, name, extent, _ in sprites(path):
        match = re.fullmatch(r'(.+)_(\d{4,8})', name)
        stem, n = (match[1], int(match[2])) if match else (name, 0)
        strips[stem].append((word, n, extent))
    frames = {}
    mixed = 0
    for items in strips.values():
        word, seq, extent = items[0]
        check(seq in (0, 1) and len(items) > 1, 'invalid sequence start')
        mixed += len({row[2][2] for row in items}) > 1
        for i, (ident, suffix, fmt) in enumerate(items):
            check((ident, suffix, fmt[:2]) == (word+i, seq+i, extent[:2]),
                  'discontinuity or frame size change')
            check(fmt[2] in (8, 32, 248), 'unknown frame pixel encoding')
        frames[word] = len(items)
    return frames, mixed


def report(files, inv):
    packages = {p.stem.upper(): p for p in files.rglob('*') if p.suffix.lower() == '.pak'}
    frames, mixed = groups(packages['MOVCG'])
    ids = {k+i for k, n in frames.items() for i in range(n)}
    refs = Counter()
    tasks = {v: k for k, v in inv.tasks.items()}
    lines = []
    effect_layers = []
    for code in inv.scripts.values():
        active = {}
        for i, q in enumerate(code):
            if q.name in ('IMAGELOAD', 'IMAGEUPDATE') and len(q.body) >= 4:
                word = read16(q.body, 2)
                if word in ids:
                    check(word in frames, 'reference points inside a strip')
                    refs[word] += 1
            if q.name != 'TASK':
                continue
            b = q.body[2:]
            if read16(q.body) == tasks['EFFNoise']:
                layer, duration = struct.unpack('<Hh', b)
                check(duration == -1, 'unknown noise lifetime')
                clear = next((op for op in code[i+1:] if op.name in ('INIT', 'IMAGELOAD', 'IMAGEUPDATE')
                              and op.body[:2] == b[:2]), None)
                check(clear and clear.name == 'INIT', 'no clear for effect handle')
                effect_layers.append(layer)
            if read16(q.body) == tasks['EFJimaku']:
                plane, key, phase = struct.unpack('<iii', b)
                if phase in (0, 16):
                    check((plane, key) not in active, 'duplicate subtitle opening')
                    active[plane, key] = i
                else:
                    check(phase in (-1, 1, 2), 'unknown closing action')
                    start = active.pop((plane, key))
                    content = [op for op in code[start+1:i] if op.name == 'LOG_BEGIN']
                    check(len(content) == 1, 'expected one log entry per subtitle')
                    lines.append(key)
        check(not active, 'unterminated subtitle')
    return dict(strips=len(frames), frames=len(ids), strip_lengths=sorted(frames.values()),
                mixed_encodings=mixed,
                script_targets=len(refs), strip_sites=sum(refs.values()),
                effect_handles=dict(Counter(effect_layers)), subtitle_pairs=len(lines),
                distinct_subtitles=len(set(lines)), manuals={k: book(packages[k])
                for k in ('MANUAL', 'MANUAL_DECK')})


if __name__ == '__main__':
    ap = argparse.ArgumentParser()
    for name in ('exe', 'files', 'out'):
        ap.add_argument('--'+name, type=Path, required=True)
    args = ap.parse_args()
    result = report(args.files, Inventory(args.files/'SCRIPT.PAK', mnemonics(args.exe), 6))
    text = json.dumps(result, sort_keys=True, indent=2)
    with args.out.open('x', encoding='utf8') as f:
        f.write(text+'\n')
    print(text)
