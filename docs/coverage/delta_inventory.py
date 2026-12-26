"""Post-audit source and operand ledger. No player, interpreter or code loader.

Each covered count is a syntactic upper bound. This tool deliberately has no
'passed' category. A source arm may still reject an operand or get it wrong.
"""
import argparse
import copy
import csv
import hashlib
import json
import re
from collections import Counter, defaultdict
from pathlib import Path

from static_inventory import Inventory, digest_sources, edges, label, mnemonics, read16, signed
from declaration_inventory import flag_inventory, label_inventory, require, string_inventory


def static_depth(inv, root):
    """Conservative caller graph. Traverse both arms. Each call can return."""
    links = {}
    pending = [(root, 0)]
    while pending:
        entry = pending.pop()
        if entry in links:
            continue
        calls, seen, scan = set(), set(), [entry]
        while scan:
            pos = scan.pop()
            if pos in seen or pos not in inv.index:
                continue
            seen.add(pos)
            for kind, dest in edges(inv.index[pos], inv.symbols):
                if kind in ("call", "far"):
                    calls.add(dest)
                else:
                    scan.append(dest)
        links[entry] = calls
        pending.extend(calls - links.keys())
    # Dynamic programming over call sites, not their numerical byte order.
    order = {}
    while len(order) != len(links):
        new = {node: 1 + max((order[t] for t in dests), default=-1)
               for node, dests in links.items() if node not in order and dests <= order.keys()}
        if not new:
            return len(links), None
        order.update(new)
    return len(links), order[root, 0]


def record_checks(inv):
    messages, sizes = Counter(), Counter()
    flag_sets = defaultdict(list)
    controls = Counter()
    for q in inv.index.values():
        body = q.body
        if q.name == "MESSAGE":
            voice, rest = read16(body), body[2:]
            types = []
            for _ in range(3):
                types.append((signed(rest) > 0) - (signed(rest) < 0))
                text, rest = label(rest)
                sizes.update(re.findall(r"\$S(?:\(\d+(?:,\d+)?\)|\d{1,3})?", text))
            messages[tuple(types)] += 1
            require(len(rest) in (1, 5), "message trailer")
            if types == [0, 0, 0]:
                require(voice == 0, "empty but voiced message needs separate handling")
        elif q.name == "SELECT":
            _, counts, trailer = inv.choices[q.key]
            require(min(counts) == max(counts) == trailer, "choice localization mismatch")
        elif q.name in ("SETCGFLAG", "SETBGMFLAG") and q.slot == inv.symbols.get("_varset_システムフラグ"):
            width = 2 if q.name == "SETCGFLAG" else 4
            require(body[width:] in (b"", b"\0"), "unknown flag tail")
            flag_sets[q.name, len(body) == width].append(body[:width])
        elif q.name == "SCISSOR":
            controls["triangle" if len(body) == 4 else "rect"] += 1
        elif q.name == "DIALOG":
            require(read16(body, 2) == 8, "unknown dialog style")
            text, tail = label(body[4:])
            require(not tail and text.splitlines(), "dialog label field")
            controls["dialog"] += 1
    for name in ("SETCGFLAG", "SETBGMFLAG"):
        require(flag_sets[name, True] == flag_sets[name, False], "flag sets differ")
        controls[name + "-pairs"] = len(flag_sets[name, True])
    print("message shapes", dict(messages), "size directives", dict(sizes))
    print("paired flags and controls", dict(controls))
    return dict(controls)


def task_binding(name, body, profile, sources):
    """Classify an individual request. A partial family does not cover all submodes."""
    display = profile.get('display_tasks', {}).get(name, {})
    cards = profile.get('island', {}).get('collection', {})
    if name == cards.get('map_task'):
        return 'collection-map' if len(body) == 16 and read16(body) != 65535 else 'unbound'
    if name == cards.get('rank_task'):
        return 'ranks' if body == b'\x0a\0' else 'unbound'
    if name == cards.get('deck_task'):
        return 'deck' if body in (b'\0\0', b'\2\0') else 'unbound'
    if name == cards.get('versus_task'):
        return 'versus' if body == b'\0'*6 else 'unbound'
    racquet = profile.get('island', {}).get('tennis', {})
    if name == racquet.get('map_task'):
        return 'opponent-selector' if len(body) == 16 and read16(body) != 65535 else 'unbound'
    if name in (racquet.get('free_task'), racquet.get('partner_task')):
        return 'roster-selector' if not body else 'unbound'
    if name == profile.get('island', {}).get('feed', {}).get('task'):
        return {b'\xff'*4:'feed-init', b'\0\0\1\0':'feed-preview',
                b'\1\0\2\0':'feed-tutorial', b'\0'*4:'feed'}.get(body, 'unbound')
    if display.get('kind') == 'part_sequence':
        return 'part-sequence' if body in (b'\0\0', b'\1\0') else 'unbound'
    if display.get('kind') == 'background_tracking':
        return 'background-tracking' if len(body) == 2 and body[1] in (0, 1) else 'unbound'
    if display.get('kind') == 'layer_sequence':
        return 'layer-sequence' if len(body) == 4 and signed(body, 2) == -1 else 'unbound'
    if display.get('kind') == 'subtitle':
        if len(body) != 12 or int.from_bytes(body[:4], 'little', signed=True) != display['plane']:
            return 'unbound'
        mode = int.from_bytes(body[8:], 'little', signed=True)
        return 'subtitle' if mode in display['starts'] + display['stops'] else 'unbound'
    if display.get('kind') == 'emitter':
        return ('emitter' if body == b'\0\0' or (len(body) == 10 and read16(body) == 1
                and int.from_bytes(body[6:], 'little', signed=True) >= -1) else 'unbound')
    if display.get('kind') == 'camera':
        style = display['model']['style']
        if body == b'\0\0':
            return 'camera-stop'
        if style == 'pulse' and len(body) in (8, 10) and signed(body, 4) > 0:
            return 'camera-pulse'
        if style == 'sway' and len(body) in (6, 8) and read16(body) == 1:
            return 'camera-sway'
        if style == 'shake' and len(body) in (2, 6) and read16(body) in (1, 2):
            return 'camera-shake'
        return 'unbound'
    presentation = profile.get("presentations", {}).get(name)
    if presentation and presentation['kind'] == 'overlay':
        if len(body) % 2:
            return 'unbound'
        args = [signed(body, i) for i in range(0, len(body), 2)]
        for frame in presentation['frames']:
            if frame['args'] == args:
                return 'overlay-open' if frame['planes'] else 'overlay-close'
    elif presentation:
        if name == 'EfButterflyAI':
            return ('clip-stop' if body == b'\0\0' else
                    'clip-art-unverified' if body == b'\1\0' else 'unbound')
        return "presentation"
    if name in profile.get("calendars", {}):
        return "calendar"
    if name in profile.get("prompts", {}) or (
        name == "PrologueDialog" and profile.get("prologue_dialog_model")
    ):
        return "prompt"
    if name == profile.get("scenario_map", {}).get("task"):
        return "map"
    if name == profile.get("shop", {}).get("task"):
        return "shop"
    if name == "DebugSelect" and '"DebugSelect"' in sources["panel"]:
        return "selector"
    interlude = profile.get("interlude", {})
    if name == interlude.get("task"):
        return ("interlude" if len(body) == 4 and read16(body) < len(interlude["groups"])
                else "placeholder")
    if name == "GetRecord" and '"GetRecord"' in sources["island"]:
        return "record" if len(body) == 2 and signed(body) >= 0 else "placeholder"
    return "placeholder" if name in sources["placeholders"] else "unbound"


def load_profile(project, sha):
    profiles = json.loads((project / "Assets/Profiles.json").read_text(encoding="utf8"))
    for base in profiles:
        if base["exe_sha256"] == sha:
            return base
        for layout in base.get("related_builds", []):
            if layout["exe_sha256"] != sha:
                continue
            p = copy.deepcopy(base)
            p["variant"] = layout["variant"]
            p["exe_sha256"] = sha
            if "entry_rva" in layout:
                p["startup_model"]["entry_rva"] = layout["entry_rva"]
            for name, group in p.get('task_tracks', {}).items():
                for channel, track in group.items():
                    track['rva'] = layout['task_tracks'][name][channel]
            p["scenario_map"]["icon_table_rva"] = layout["icons"]
            p["interlude"]["table_rva"] = layout["interlude"]
            if "records" in p:
                p["records"]["layout"] = layout["records"]
            if "island" in p:
                p["island"]["layout"] = layout["island"]
            p["prompt_rvas"] = {k: [n+layout["prompt_delta"] for n in v]
                                for k, v in p["prompt_rvas"].items()}
            table = p["motion_table"]
            table["rva"] = layout["curves"]
            seq = layout["curve_indices"]
            require(sorted(seq) == list(range(table["count"])), "invalid curve mapping")
            for entry in table["candidates"].values():
                entry["channels"] = {k: seq[v] for k, v in entry["channels"].items()}
            return p
    raise ValueError("no reviewed build layout for this executable")


def make_report(inv, project, exe, output):
    src = project / "Source/Families/shinki-emu-luca/src"
    load = lambda name: (src / name).read_text(encoding="utf8")
    sha = hashlib.sha256(exe.read_bytes()).hexdigest()
    profile = load_profile(project, sha)
    opcodes = load("script/opcode.rs").split("pub fn semantic_from_name(", 1)[1].split("\n}", 1)[0]
    hooks = dict(re.findall(r'"([A-Z0-9_]+)"\s*=>\s*Sem::(\w+)', opcodes))
    island = load("extensions/island.rs")
    sources = dict(island=island, panel=load("ui/panel.rs"))
    stub = island.split("fn placeholder(", 1)[1].split("\n}", 1)[0]
    sources["placeholders"] = set(re.findall(r'"(\w+)"\s*=>', stub))
    symbols = set(re.findall(r'"([\w.]+)"', island + load("vm/state.rs")))
    cases, tasks = defaultdict(list), defaultdict(list)
    details = []
    missing = defaultdict(list)
    result = {"source": digest_sources(project), "profile": sha, "root": inv.root_slot,
              "records": len(inv.index), "entry_records": len(inv.reach),
              "passed": 0, "scope": "static-only"}
    for q in inv.index.values():
        cases[q.name].append(q.key)
        if q.name == "TASK":
            tid = read16(q.body)
            name = inv.tasks[tid]
            kind = task_binding(name, q.body[2:], profile, sources)
            tasks[tid].append((q.key, kind))
            if kind in ("placeholder", "unbound"):
                missing[q.key].append("task-" + kind)
            elif kind in ('collection-map', 'ranks', 'deck', 'versus',
                          'opponent-selector', 'roster-selector', 'feed', 'feed-init', 'feed-preview',
                          'feed-tutorial'):
                missing[q.key].append("task-selector-unverified")
            elif kind in ('part-sequence','overlay-open','layer-sequence','subtitle','emitter','camera-pulse','camera-sway','camera-shake',
                          'background-tracking','clip-art-unverified'):
                missing[q.key].append("task-visual-parameters-unverified")
        elif q.name == "CUSTOMMOVE":
            preset = read16(q.body, 2)
            if str(preset) in profile.get("motion_table", {}).get("candidates", {}):
                missing[q.key].append("motion-binding-unverified")
            elif preset and str(preset) not in profile.get("motion_presets", {}):
                missing[q.key].append("no-motion-curve")
        elif q.name == "MCSHAKE":
            missing[q.key].append("parameters-only")
        elif hooks.get(q.name) in (None, "NoOp"):
            missing[q.key].append("no-semantic-consumer")
    for name, refs in inv.calls.items():
        if name not in symbols:
            for key, _ in refs:
                missing[key].append("native-name-not-found")

    def write(name, header, rows):
        with (output / name).open("w", encoding="utf8", newline="") as f:
            writer = csv.writer(f, delimiter="\t", lineterminator="\n")
            writer.writerow(header.split())
            writer.writerows(rows)

    def count_refs(rows):
        return len(rows), sum(k in inv.reach for k in rows), sum(k in missing for k in rows)

    output.mkdir(parents=True, exist_ok=False)
    write("opcodes.tsv", "opcode name source_arm sites entry_sites known_gaps", (
        (code, name, hooks.get(name, "absent"), *count_refs(cases.get(name, [])))
        for code, name in enumerate(inv.names)))
    for number, name in inv.tasks.items():
        rows = tasks[number]
        by_kind = Counter(kind for _, kind in rows)
        details.append((number, name, *count_refs([key for key, kind in rows]),
                        " ".join(f"{k}={v}" for k, v in sorted(by_kind.items()))))
    write("tasks.tsv", "id name sites entry_sites known_gaps handler_candidates", details)
    write("native.tsv", "name lexical_matches references entry_references", (
        (name, int(name in symbols), len(refs), sum(key in inv.reach for key, _ in refs))
        for name, refs in sorted(inv.calls.items())))
    write("open-sites.tsv", "slot pc opcode entry reasons", (
        (sl, hex(pc), inv.index[sl, pc].name, int((sl, pc) in inv.reach), ",".join(sorted(set(why))))
        for (sl, pc), why in sorted(missing.items())))
    result["instruction_table"] = dict(names=len(inv.names), used=len(cases),
        mapped=sum(n in hooks for n in inv.names),
        noop=sum(hooks.get(n) == "NoOp" for n in inv.names),
        used_without_arm=sorted(set(cases) - hooks.keys()))
    result["tasks"] = dict(names=len(inv.tasks), used=sum(bool(v) for v in tasks.values()),
        candidate_names=sum(any(k not in ("placeholder", "unbound") for _, k in rows)
                            for rows in tasks.values()),
        by_binding=dict(Counter(k for rows in tasks.values() for _, k in rows)))
    result["native"] = dict(names=len(inv.calls), source_literals=len(symbols & inv.calls.keys()),
        references=sum(map(len, inv.calls.values())),
        matched_references=sum(len(v) for name, v in inv.calls.items() if name in symbols))
    result["known_open"] = dict(unique_sites=len(missing), entry=sum(k in inv.reach for k in missing),
        by_reason=dict(Counter(r for why in missing.values() for r in set(why))))
    result["call_depth"] = {f"S{root}": static_depth(inv, root) for root in (inv.root_slot, 1)}
    result["control"] = record_checks(inv)
    body = json.dumps(result, ensure_ascii=False, sort_keys=True, indent=2)
    (output / "summary.json").write_text(body + "\n", encoding="utf8")
    print(body)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pak", type=Path, required=True)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--root-slot", type=int, required=True)
    parser.add_argument("--out", type=Path, required=True)
    opts = parser.parse_args()
    inv = Inventory(opts.pak, mnemonics(opts.exe), opts.root_slot)
    require(not inv.gaps, "unresolved control-flow edges")
    label_inventory(inv)
    flag_inventory(inv)
    string_inventory(inv)
    make_report(inv, Path(__file__).resolve().parents[2], opts.exe, opts.out)


if __name__ == "__main__":
    main()
