"""Cross-check an executable pair and two script archives by structural identity.

Does not read native instructions or execute code. All report fields are
aggregate counts or fingerprints, never label text or recovered assets.
"""
from collections import Counter, defaultdict
from pathlib import Path
import argparse
import hashlib
import json
import re
import struct

from static_inventory import Inventory, mnemonics, edges, label
from declaration_inventory import unpack_labels
from delta_inventory import load_profile, require
from motion_inventory import sections, tables


def records(layout, get_bytes, string):
    count = layout['count']
    order = get_bytes(layout['order_rva'], count)
    require(sorted(order) == list(range(count)), 'invalid record order')
    require(len(set(string(layout['locked_rva']))) == 1, 'unknown hidden row')
    for field in layout['notification_rvas']:
        require(bool(string(field)), 'missing notice')
    pool = layout['pool']
    data = get_bytes(pool['rva'], pool['bytes'])
    fields = []
    for raw in data.split(b'\0'):
        if len(raw) < 2:
            continue
        try:
            value = raw.decode('utf8')
        except UnicodeDecodeError:
            continue
        if value.isprintable():
            fields.append(value)
    require(len(fields) == pool['fields'], 'string field count')
    shifts = {int(k): v for k, v in pool['shifts'].items()}
    lanes = pool['lanes']
    mapped = {}
    used = set()
    for j in range(3*count):
        if j in pool['missing']:
            continue
        cursor = j + shifts[max(s for s in shifts if s <= j)]
        batch, lane = divmod(cursor, len(lanes))
        address = pool['direct'].get(str(j), batch*len(lanes)+lanes[lane]-1)
        require(0 <= address < len(fields) and address not in used, 'duplicate record field')
        used.add(address)
        value = fields[address]
        if j % 3 == 0:
            require(re.search('[ぁ-ゟァ-ヿ]', value), 'unexpected primary record language')
        elif j % 3 == 1:
            require(re.search('[a-zA-Z]{3}', value), 'unexpected English record language')
        else:
            require(re.search('[一-鿿]', value), 'unexpected Chinese record language')
        mapped[j] = value
    return order, mapped


def island_fields(layout, get_bytes, string, base):
    tables = {}
    for name, count in [('map', 24), ('free', 22), ('partner', 19)]:
        source = layout[name]
        points = [struct.unpack('<ii', get_bytes(source['rva'] + 8*k, 8)) for k in source['rows']]
        require(count == len(points) == len(set(points)), 'selector alias')
        require(all(0 <= x < 1920 and 0 <= y < 1080 for x, y in points), 'selector bounds')
        tables[name] = points
    roster = []
    for i in range(39):
        slot, address = struct.unpack('<QQ', get_bytes(layout['roster'] + 16*i, 16))
        require(slot == i+1, 'roster index')
        if i == 38:
            require(get_bytes(address-base, 1) == b'\0', 'roster end')
        else:
            roster.append(string(address-base))
    partners = struct.unpack('<11I', get_bytes(layout['partners'], 44))
    require(set(partners) == set(range(2, 14)) - {9}, 'partner roster')
    words = struct.unpack('<15I', get_bytes(layout['name_words'], 60))
    require(all(0 < value <= 65535 for value in words), 'portrait labels')
    return tables, roster, partners, words


def read_image(project, exe):
    sha = hashlib.sha256(exe.read_bytes()).hexdigest()
    p = load_profile(project, sha)
    rva, segment = next((r, s) for _, name, r, s in sections(exe) if name == '.rdata')

    def read(address, n):
        pos = address-rva
        require(0 <= pos <= len(segment)-n, 'invalid resource pointer')
        return segment[pos:pos+n]

    def string(address):
        text = read(address, 4096).split(b'\0', 1)[0]
        require(0 < len(text) < 4096, 'invalid localized text')
        return text.decode('utf8')

    ui = {key: tuple(map(string, addresses)) for key, addresses in p['prompt_rvas'].items()}
    grid = p['scenario_map']
    icons = read(grid['icon_table_rva'], 4*grid['icon_count'])
    card = p['interlude']
    cards = read(card['table_rva'], 4*(len(card['groups'])+1))
    _, location, blob, streams = max(tables(exe), key=lambda row: len(row[3]))
    lib = p['motion_table']
    require((location, len(blob), len(streams)) == (lib['rva'], lib['bytes'], lib['count']),
            'motion table bounds differ from profile')
    candidates = {int(id): {k: streams[j][1] for k, j in v['channels'].items()}
                  for id, v in lib.get('candidates', {}).items()}
    declarations = set()
    for m in re.finditer(rb'[\x20-\x7e]{3,}\x00', segment):
        token = m.group()[:-1].lower()
        if re.fullmatch(rb'(script|param)\d*\.pak', token):
            declarations.add(token)
    require(len(declarations) == 2, 'missing or ambiguous primary package declarations')
    catalog = records(p['records']['layout'], read, string)
    image = exe.read_bytes()
    optional = struct.unpack_from('<I', image, 60)[0] + 24
    require(struct.unpack_from('<H', image, optional)[0] == 0x20b, 'expected PE32+')
    base = struct.unpack_from('<Q', image, optional+24)[0]
    island = island_fields(p['island']['layout'], read, string, base)
    boot = string(p['startup_model']['entry_rva'])
    tracks = {}
    for name, group in p['task_tracks'].items():
        for channel, location in group.items():
            data = read(location['rva'], location['bytes'])
            require(len(data) >= 32 and data[-8:] == struct.pack('<ii', 2147483647, 0), 'track end')
            segments = list(struct.iter_unpack('<iiii', data[8:-8]))
            require(all(0 <= t0 < t1 <= 600000 and easing in (0, 1, 2)
                        for t0, t1, _, easing in segments), 'track segments')
            tracks[name, channel] = data
    return sha, (ui, icons, cards, candidates, island, boot, tracks), [s for _, s in streams], declarations, catalog


def position_shapes(inv):
    labels = defaultdict(list)
    for slot, row in enumerate(unpack_labels(inv.entry('_scr_label'))):
        for field in row.split(','):
            if field:
                name, suffix = field.rsplit(':', 1)
                if name:
                    labels[slot, int(suffix.split('(')[0])].append(name)
    result = {}
    for slot, ops in inv.scripts.items():
        owner, stream = inv.payload[slot-1]
        if owner.isascii() and owner.startswith('_'):
            continue
        records = []
        for op in ops:
            raw = stream[op.pc:op.pc+int.from_bytes(stream[op.pc:op.pc+2], 'little')]
            identity = op.pc, raw
            if op.name in ('JUMP', 'FARCALL'):
                name, tail = label(op.body[2:] if op.name == 'FARCALL' else op.body)
                if name and len(tail) == 4:
                    dest = next(edges(op, inv.symbols))[1]
                    require(labels[dest], 'unlabelled transfer')
                    identity = op.pc, raw[:-4], dest[0], tuple(sorted(labels[dest]))
            records.append(identity)
        result[slot] = owner, records
    return result


def inspect(project, base_exe, base_pak, patch_exe, patch_pak):
    a, b = read_image(project, base_exe), read_image(project, patch_exe)
    require(a[1] == b[1], 'relocated UI, scene or motion contents changed')
    require(Counter(a[2]) == Counter(b[2]), 'curve content or frequency changed')
    profile = load_profile(project, a[0])
    pair = next(v for v in profile['related_builds'] if v['exe_sha256'] == b[0])
    require([b[2][j] for j in pair['curve_indices']] == a[2], 'incorrect fixed stream relocation')
    require(a[3].isdisjoint(b[3]), 'expected two distinct package declarations per build')
    names = mnemonics(base_exe)
    require(names == mnemonics(patch_exe), 'opcode table changed')
    old = Inventory(base_pak, names, 6)
    new = Inventory(patch_pak, names, 6)
    require(old.symbols[a[1][5]] == new.symbols[b[1][5]] == 6, 'startup slot changed')
    keyset = set(dict(old.payload))
    require(keyset <= set(dict(new.payload)), 'missing original entries')
    stable = ['_task', '_varname', '_varstrname', '_varstr', '_varnum',
              '_scissor_trianglelist', '_shakelist']
    require(all(old.entry(k) == new.entry(k) for k in stable), 'declaration data changed')
    changed = sum(d != dict(new.payload)[k] for k, d in old.payload)
    shifted = sum(old.symbols[k] != new.symbols[k] for k in keyset)
    same = sum(u == v for u, v in zip(a[2], b[2]))
    (ids, labels), (new_ids, new_labels) = a[4], b[4]
    require(new_ids.startswith(ids), 'record order changed')
    delta = {k for k, v in labels.items() if new_labels[k] != v}
    require({k//3 for k in delta} == {112, 115, 117} and len(delta) == 9, 'different localizations')
    before, after = position_shapes(old), position_shapes(new)
    eligible = {s for s in before if before[s] == after.get(s)}
    prompt_count = sum(op.name == 'MESSAGE' for s in eligible for op in old.scripts[s])
    return dict(base=a[0], sibling=b[0], declarations=len(stable), common_opcodes=len(names),
                shared_names=len(keyset), changed_entries=changed, shifted_slots=shifted,
                new_entries=len(new.payload)-len(old.payload),
                added_records=len(new.index)-len(old.index),
                added_choices=len(new.choices)-len(old.choices),
                relocated_strings=sum(len(x) for x in a[1][0].values()),
                checked_icons=len(a[1][1])//4, checked_interlude_words=len(a[1][2])//4,
                selector_points={k: len(v) for k, v in a[1][4][0].items()},
                roster_members=len(a[1][4][1]), partners=len(a[1][4][2]),
                portrait_labels=len(a[1][4][3]),
                task_tracks=len(a[1][6]), task_segments=sum(len(v)//16-1 for v in a[1][6].values()),
                matching_curves=len(a[2]), same_physical_index=same,
                record_layouts=[len(ids), len(new_ids)], record_languages=[len(labels),len(new_labels)],
                shared_record_fields=len(labels)-len(delta), variant_record_fields=len(delta),
                same_position_shapes=len(eligible), same_shape_messages=prompt_count,
                complete_return_stacks_verified=False,
                additional_shapes=len({o.form for o in new.index.values()}-
                                      {o.form for o in old.index.values()}))


if __name__ == '__main__':
    ap = argparse.ArgumentParser()
    for name in ('base-exe', 'base-pak', 'patch-exe', 'patch-pak', 'out'):
        ap.add_argument('--'+name, type=Path, required=True)
    args = ap.parse_args()
    report = inspect(Path(__file__).resolve().parents[2], args.base_exe, args.base_pak,
                     args.patch_exe, args.patch_pak)
    with args.out.open('x', encoding='utf8') as dest:
        json.dump(report, dest, sort_keys=True, indent=2)
        dest.write('\n')
    print(report)
