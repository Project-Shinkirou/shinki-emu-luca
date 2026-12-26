"""Static audio record / media cross-check. No audio device or game player."""
from collections import Counter
from pathlib import Path
import argparse
import json
import struct

from static_inventory import Inventory, mnemonics, pak, read16, read32
from static_vtables import check


def directory(file):
    size = file.stat().st_size
    with file.open('rb') as f:
        head, count, first, unit, *_, flags = struct.unpack('<9I', f.read(36))
        check(0 < count <= 65536 and 0 < unit <= 0x10000, 'audio index dimensions')
        check(flags & 7 < 5, 'unknown index variant')
        f.seek(36+4*(1, 2, 4, 5, 7)[flags & 7])
        pairs = list(struct.iter_unpack('<2I', f.read(8*count)))
        check(len(pairs) == count and f.tell() <= head <= size, 'short index')
        for i, (off, length) in enumerate(pairs):
            if not length:
                continue
            check(head <= off * unit <= size-length, 'audio entry range')
            yield first+i, off*unit, length


def loop_region(data, frames):
    check(data[:5] == b'OggS\0', 'expected Ogg')
    at = data.index(b'\x03vorbis')+7
    at += 4 + read32(data, at)
    count = read32(data, at)
    at += 4
    tags = {}
    for _ in range(count):
        n = read32(data, at)
        at += 4
        check(n <= len(data)-at, 'truncated comment')
        key, _, value = data[at:at+n].partition(b'=')
        tags[key.upper()] = value
        at += n
    if b'LOOPSTART' not in tags:
        return 'unmarked'
    start = int(tags[b'LOOPSTART'])
    end = int(tags[b'LOOPEND'])
    check(0 <= start < frames and (end == -1 or start <= end <= frames), 'invalid markers')
    return ('to_eof' if end == -1 else 'total_frames' if end == frames
            else 'last_frame' if end+1 == frames else 'interior')


def page_end(tail):
    # Last page within the spec maximum of 27 + 255 + 255*255 bytes.
    end = len(tail)
    while end > 0:
        pos = tail.rfind(b'OggS\0', 0, end)
        if pos < 0:
            break
        data = tail[pos:]
        if len(data) >= 27 and len(data) == 27+data[26]+sum(data[27:27+data[26]]):
            return struct.unpack_from('<q', data, 6)[0]
        end = pos
    raise ValueError('missing final complete page')


def report(files, inv):
    packages = {p.stem.upper(): p for p in files.rglob('*') if p.suffix.lower() == '.pak'}
    domains, formats, loops = {}, {}, Counter()
    for name in ('MUSIC', 'SE', 'SYSSE', 'VOICE', 'VOICE1'):
        path = packages[name]
        domains[name] = set()
        rates = Counter()
        with path.open('rb') as f:
            for word, start, length in directory(path):
                f.seek(start)
                header = f.read(min(4096 if name == 'MUSIC' else 88, length))
                if not header.startswith(b'OggS\0'):
                    continue
                off = header.index(b'\x01vorbis')
                rates[f'{header[off+11]}ch-{read32(header,off+12)}'] += 1
                domains[name].add(word)
                if name == 'MUSIC':
                    size = min(length, 65307)
                    f.seek(start+length-size)
                    loops[loop_region(header, page_end(f.read(size)))] += 1
        formats[name] = dict(rates)

    params = dict(pak(packages['PARAM']))
    voices = params['_voice_param']
    count, cols = struct.unpack_from('<II', voices)
    at = 8
    for _ in range(count*cols):
        at = voices.index(0, at)+1
    tag, n = struct.unpack_from('<II', voices, at)
    check(n == len(domains['VOICE']), 'voice count mismatch')
    levels = struct.unpack_from(f'<{n}b', voices, at+8)
    effects = {int.from_bytes(params['_se_adjust'][i:i+3], 'little'):
               struct.unpack_from('<b', params['_se_adjust'], i+3)[0]
               for i in range(0, len(params['_se_adjust']), 4)}
    check(effects.keys() <= domains['SE'], 'effect adjustment references another domain')
    movies = params['_movie_adjust']
    adjusted = 0
    while movies:
        _, _, tail = movies.partition(b'\0')
        check(bool(tail), 'movie row')
        movies = tail[1:]
        adjusted += 1

    kinds = Counter()
    missing = Counter()
    for op in inv.index.values():
        b = op.body
        if op.name == 'MESSAGE':
            word = read16(b)
            if word:
                kinds['voice'] += 1
                if word not in domains['VOICE'] and word not in domains['VOICE1']:
                    missing['voice'] += 1
        if op.name == 'SE':
            word = read32(b, 1) if len(b) >= 5 else 0
            if not word:
                kinds['stop_effect'] += 1
            elif word in domains['SE'] or word in domains['SYSSE']:
                kinds['effect'] += 1
            elif word in domains['VOICE'] or word in domains['VOICE1']:
                kinds['effect_from_voice'] += 1
            else:
                missing['effect'] += 1
        if op.name == 'BGM':
            word = read32(b) if b else 0
            kinds['music' if word else 'stop_music'] += 1
            if word and word not in domains['MUSIC']:
                missing['music'] += 1
    return dict(formats=formats, markers=dict(loops), adjustments=dict(
        voice_rows=n, columns=cols, characters=count, tag=tag,
        voice_nonzero=sum(v != 0 for v in levels), effect_rows=len(effects),
        movie_rows=adjusted), sites=dict(kinds), missing=dict(missing))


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
