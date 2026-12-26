"""Story-only control-flow and resource checks. No VM, input playback or frame hook.

Keep the complete package as the denominator for handoffs. A call to a separately
listed side script has a summary return edge. The caller, choice, dialogue, and
side effects on either side of the call remain in the story census.
"""

import argparse
import csv
import hashlib
import json
import re
import struct
from collections import Counter, defaultdict, deque
from pathlib import Path

from delta_inventory import load_profile, require, task_binding
from motion_inventory import sections
from static_inventory import (
    Inventory,
    digest_sources,
    edges,
    exprs,
    label,
    map_cases,
    mnemonics,
    pak,
    read16,
    signed,
)


def assign(op):
    body = op.body
    dest = signed(body)
    if dest < 0:
        return None, None
    rest = body[2:]
    if op.name == "EQUN":
        rhs, tail = signed(rest), rest[2:]
    elif signed(rest) == 32766:
        rhs, tail = signed(rest, 2), rest[4:]
    else:
        rhs, tail = label(rest)
    if len(tail) == 2:
        dest += signed(tail)
    else:
        require(not tail, "assignment suffix")
    return dest, rhs


def variable_access(inv, live):
    """Explicit destinations and expression inputs, without slot names or text.

    Indexed variables and effects of native commands cannot be excluded by
    a zero count here. Keep the explicit and indirect domains separate.
    """
    rows = []
    indirect = []
    for key in sorted(live):
        op = inv.index[key]
        loc = [op.slot, hex(op.pc), op.name]
        if op.name in ("EQUN", "EQU", "ADD", "SUB"):
            dest, _ = assign(op)
            if dest is None:
                indirect.append([*loc, -signed(op.body)])
            else:
                rows.append([dest, *loc, "destination"])
        if op.name == "SELECT":
            rows.append([inv.choices[key][0], *loc, "select-result"])
        for role, text in exprs(op):
            for word in sorted(set(re.findall(r"#([0-9]+)", text))):
                rows.append([int(word), *loc, role])
    return sorted(rows), indirect


def closure(inv, deferred):
    root = inv.root_slot, 0
    stack = [root]
    seen = set()
    handoffs = {}
    while stack:
        key = stack.pop()
        if key in seen:
            continue
        require(key in inv.index, "unresolved entry")
        seen.add(key)
        op = inv.index[key]
        for edge, dest in edges(op, inv.symbols):
            if dest[0] in deferred:
                require(edge in ("far", "call"), "non-call side edge")
                handoffs[key] = dest
            else:
                stack.append(dest)
    return seen, handoffs


def returns(inv, story, handoffs):
    # Least fixed point. A procedure may return if it has a direct return
    # or a continuation whose nested calls can all return. The summary
    # edges of optional activities allow return without claiming a result.
    callers = defaultdict(list)
    needs, todo, normal = {}, deque(), set()
    for key in story:
        op = inv.index[key]
        linked = list(edges(op, inv.symbols))
        if op.name in ("RETURN", "FARRETURN"):
            todo.append(key)
        elif linked:
            needs[key] = (
                2 if key not in handoffs and op.name in ("GOSUB", "FARCALL") else 1
            )
            for _, dest in linked:
                if dest in story:
                    callers[dest].append(key)
    while todo:
        key = todo.popleft()
        if key in normal:
            continue
        normal.add(key)
        for source in callers.get(key, ()):
            needs[source] -= 1
            if needs[source] == 0:
                todo.append(source)
    pending = [(inv.root_slot, 0)]
    live = set()
    while pending:
        key = pending.pop()
        if key in live:
            continue
        live.add(key)
        links = dict(edges(inv.index[key], inv.symbols))
        target = links.get("far", links.get("call"))
        for kind, dest in links.items():
            if dest not in story:
                continue
            if kind == "resume" and key not in handoffs and target not in normal:
                continue
            pending.append(dest)
    return live


def glyphs(files, inv, story, model):
    # Every non-space character in all three message fields, even text
    # inside tags. The result is not a layout or rasterization test.
    chars = [Counter() for _ in range(3)]
    for k in story:
        op = inv.index[k]
        if op.name == "MESSAGE":
            data = op.body[2:]
        elif op.name == "SELECT":
            data = op.body[8:]
        else:
            continue
        for bag in chars:
            value, data = label(data)
            bag.update(c for c in value if not c.isspace())
    size = model["message_window_model"]["font_size"]
    grids = {}
    for file in sorted(files.rglob("*.PAK")):
        if "font" not in file.stem.lower() or "info" not in file.stem.lower():
            continue
        for _, data in pak(file):
            if not data or read16(data) != size:
                continue
            count = read16(data, 6)
            offset = 8 + 3 * count
            require(len(data) == offset + 262144, "invalid glyph table size")
            ids = struct.unpack_from("<65536H", data, offset)
            require(max(ids) < count, "glyph outside grid")
            grids[file.stem] = {chr(i) for i, slot in enumerate(ids) if slot}
    require(grids, "no same-size tables")
    result = []
    for tag, bag in zip(model["runtime_model"]["languages"], chars):
        hint = tag.get("font_hint", "").lower()
        primary = max((g for k, g in grids.items() if hint in k.lower()), key=len)
        left = bag.keys() - set.union(*grids.values())
        result.append(
            {
                "language": tag["tag"],
                "distinct": len(bag),
                "primary_missing": len(bag.keys() - primary),
                "union_missing": len(left),
                "missing_uses": sum(bag[c] for c in left),
            }
        )
    return {"size": size, "grids": len(grids), "coverage": result}


def menu(files, profile):
    pages = profile["title_assets"]["pages"]
    expected = [len(row) for row in pages["rows"]]
    wanted = {v.lower() for v in profile["title_assets"]["layers"]}
    observations = []
    for path in files.rglob("*.PAK"):
        if "image" not in path.parent.name.lower() or "syscg" not in path.stem.lower():
            continue
        for name, raw in pak(path):
            if not raw.startswith(b"CZ0") or name.lower() not in wanted:
                continue
            offset, w, h, depth = struct.unpack_from("<I3H", raw, 4)
            pitch = pages["pitch"]
            if h != pitch * len(expected) or "glow" in name.lower():
                continue
            if depth in (8, 248):
                alpha = raw[offset + 3 : offset + 1024 : 4]
                pixels = raw[offset + 1024 :].translate(alpha)
            elif depth == 32:
                pixels = raw[offset + 3 :: 4]
            else:
                raise ValueError("unknown title alpha format")
            require(len(pixels) == w * h, "atlas length")
            bands = []
            for start in range(0, h, pitch):
                active = [
                    i
                    for i in range(w)
                    if max(pixels[start * w + i : (start + pitch) * w : w]) > 32
                ]
                groups = []
                for x in active:
                    if not groups or x - groups[-1][1] >= max(2, w // 32):
                        groups.append([x, x])
                    else:
                        groups[-1][1] = x
                bands.append(groups)
            require(list(map(len, bands)) == expected, "menu label count")
            observations.append(bands)
    require(
        len(observations) == 2 and observations[0] == observations[1],
        "menu states differ",
    )
    return {"states": len(observations), "rows": expected, "labels": sum(expected)}


def map_side_targets(inv, test, side):
    """Follow the successful equality branch to the first called body.

    A destination is classified as an activity only if each possible
    immediate call path leads to a listed side script. An ordinary body,
    unknown transfer or loop keeps the item in the main denominator.
    """

    def follow(key, trail):
        if key[0] in side:
            return {key[0]}
        if key in trail or len(trail) >= 32:
            return set()
        op = inv.index[key]
        links = dict(edges(op, inv.symbols))
        path = trail | {key}
        if op.name in ("IFN", "IFY"):
            left = follow(links["taken"], path)
            right = follow(links["fall"], path)
            return (left | right) if left and right else set()
        if op.name in ("FARCALL", "GOSUB", "GOTO", "JUMP"):
            return follow(
                next(dest for k, dest in links.items() if k != "resume"), path
            )
        return set()

    require(inv.index[test].name == "IFN", "unrecognized map dispatch")
    return follow(dict(edges(inv.index[test], inv.symbols))["fall"], set())


def route_links(inv, live, profile):
    rows = inv.scripts[inv.root_slot]
    completion = profile["startup_model"]["completion_counter"][1:]
    ids = {name: n for n, name in inv.tasks.items()}
    links = {}
    for i, op in enumerate(rows):
        if op.name != "TROPHY" or op.key not in live:
            continue
        event = int.from_bytes(op.body, "little")
        require(event not in links, "duplicate trophy")
        record = rows[i - 1]
        require(
            record.name == "TASK"
            and read16(record.body) == ids[profile["records"]["task"]],
            "award does not identify a record",
        )
        flag = next(
            (
                v
                for v in reversed(rows[max(i - 14, 0) : i - 1])
                if v.name == "EQUN"
                and read16(v.body, 2) == 1
                and inv.vars.get(read16(v.body), "").endswith("クリア")
            ),
            None,
        )
        require(flag, "missing route clear")
        key = read16(flag.body)
        links[event] = [
            event,
            hex(op.pc),
            key,
            hex(flag.pc),
            read16(record.body, 2),
            int(key in completion),
        ]
    require(
        len(links) == 10 and {v[2] for v in links.values()} >= set(completion),
        "route counter",
    )
    return [v for _, v in sorted(links.items())]


def inventory(project, exe, archive, files, out, side):
    sha = hashlib.sha256(exe.read_bytes()).hexdigest()
    profile = load_profile(project, sha)
    section, data = next((v, b) for _, n, v, b in sections(exe) if n == ".rdata")
    off = profile["startup_model"]["entry_rva"] - section
    require(0 <= off < len(data) - 256, "invalid entry pointer")
    entry = data[off : off + 256].split(b"\0", 1)[0].decode("utf8")
    slots = {n: j for j, (n, _) in enumerate(pak(archive), 1)}
    inv = Inventory(archive, mnemonics(exe), slots[entry])
    require(
        not inv.gaps and len(side) == 7 and side <= inv.scripts.keys(), "input scripts"
    )
    require(
        all(
            re.match(r"^(?:_.*CS|(?:RB)?90_)", inv.payload[n - 1][0], re.IGNORECASE)
            for n in side
        ),
        "check side script layout",
    )
    story, handoffs = closure(inv, side)
    live = returns(inv, story, handoffs)
    routes = route_links(inv, live, profile)

    def write(file, fields, values):
        with (out / file).open("x", encoding="utf8", newline="") as stream:
            w = csv.writer(stream, delimiter="\t", lineterminator="\n")
            w.writerow(fields.split())
            w.writerows(values)

    out.mkdir(parents=True, exist_ok=False)
    write("endings.tsv", "trophy pc shared_flag write_pc record counted", routes)
    access, indirect = variable_access(inv, live)
    write("variables.tsv", "word slot pc opcode role", access)
    write("indexed.tsv", "slot pc opcode base", indirect)
    surfaces = Counter()
    movie_words = set()
    for k in live:
        op = inv.index[k]
        if op.name == "MOVIE":
            _, tail = label(op.body)
            if len(tail) == 4:
                movie_words.add(read16(tail, 2))
    for k in live:
        op = inv.index[k]
        if op.name in ("IMAGELOAD", "IMAGEUPDATE"):
            value = read16(op.body, 2)
            if value >= 65000:
                surfaces[value, op.name] += 1
    write(
        "surfaces.tsv",
        "surface opcode sites fallback",
        (
            [
                word,
                opcode,
                uses,
                profile.get("surface_backdrops", {}).get(str(word), "-"),
            ]
            for (word, opcode), uses in sorted(surfaces.items())
        ),
    )
    write(
        "boundaries.tsv",
        "slot pc callee target",
        ((s, hex(pc), t, hex(dest)) for (s, pc), (t, dest) in sorted(handoffs.items())),
    )
    src = project / "Source/Families/shinki-emu-luca/src"

    def read(path):
        return (src / path).read_text(encoding="utf8")

    ops = (
        read("script/opcode.rs")
        .split("pub fn semantic_from_name(", 1)[1]
        .split("\n}", 1)[0]
    )
    hooks = dict(re.findall(r'"([A-Z0-9_]+)"\s*=>\s*Sem::(\w+)', ops))
    arm = read("extensions/island.rs")
    stubs = arm.split("fn placeholder(", 1)[1].split("\n}", 1)[0]
    sources = {
        "panel": read("ui/panel.rs"),
        "island": arm,
        "placeholders": set(re.findall(r'"(\w+)"\s*=>', stubs)),
    }
    native = set(re.findall(r'"([\w.]+)"', arm + read("vm/state.rs")))
    unmatched = Counter()
    for name, uses in inv.calls.items():
        for key, _ in uses:
            if key in live and name not in native:
                unmatched[key] += 1
    issues = defaultdict(set)
    names, outcomes = Counter(), Counter()
    choices = []
    task_cases = Counter()
    variables = set()
    motion = Counter()
    boundary_tasks = {profile["island"]["feed"]["task"]}
    for key in sorted(live):
        op = inv.index[key]
        name, body = op.name, op.body
        names[name] += 1
        if hooks.get(name) in (None, "NoOp"):
            issues[key].add("no-semantic")
        if key in unmatched:
            issues[key].add("native-name-absent")
        if name == "TASK":
            tid = read16(body)
            label_name = inv.tasks[tid]
            outcome = task_binding(label_name, body[2:], profile, sources)
            if label_name in boundary_tasks:
                outcome = "side-init"
            task_cases[tid, outcome] += 1
            outcomes[outcome] += 1
            if outcome in ("unbound", "placeholder"):
                issues[key].add(outcome)
            elif outcome.startswith("camera-") or outcome in (
                "clip-art-unverified",
                "emitter",
                "part-sequence",
                "overlay-open",
                "layer-sequence",
                "subtitle",
                "background-tracking",
            ):
                issues[key].add("visual-parameters")
        if (
            name in ("IMAGELOAD", "IMAGEUPDATE")
            and read16(body, 2) >= 65000
            and (
                str(read16(body, 2)) not in profile.get("surface_backdrops", {})
                or read16(body, 2) not in movie_words
            )
        ):
            issues[key].add("surface-source-unverified")
        if name == "CUSTOMMOVE":
            selector = read16(body, 2)
            motion[selector] += 1
            if selector:
                candidate = str(selector) in profile["motion_table"]["candidates"]
                issues[key].add("candidate-motion" if candidate else "unbound-motion")
        if name == "SELECT":
            variable, counts, total = inv.choices[key]
            require(all(n in (0, total) for n in counts), "choice language arity")
            choices.append([key[0], hex(key[1]), variable, total, *counts])
        for _, expression in exprs(op):
            variables.update(int(n) for n in re.findall(r"#(\d+)", expression))
    write("choices.tsv", "slot pc result count language0 language1 language2", choices)
    write(
        "opcodes.tsv",
        "name consumer sites",
        ((name, hooks.get(name), sites) for name, sites in sorted(names.items())),
    )
    write(
        "tasks.tsv",
        "id name candidate sites",
        (
            (n, inv.tasks[n], outcome, count)
            for (n, outcome), count in sorted(task_cases.items())
        ),
    )
    write(
        "pending.tsv",
        "slot pc name reasons",
        (
            (s, hex(pc), inv.index[s, pc].name, ",".join(sorted(values)))
            for (s, pc), values in sorted(issues.items())
        ),
    )
    maps = []
    config = profile["scenario_map"]
    for loc, test, value, kind in map_cases(inv):
        if loc not in live or kind != "has-call":
            continue
        menu_id = read16(inv.index[loc].body, 6)
        point = config["points"][str(value)]
        row = (
            config["preview_by_selector"]
            .get(str(menu_id), {})
            .get(str(value), point["preview"])
        )
        require(0 <= row < len(config["locations"]), "preview outside atlas")
        maps.append(
            (
                menu_id,
                loc[0],
                hex(loc[1]),
                hex(test[1]),
                value,
                row,
                *config["locations"][row],
                ",".join(map(str, sorted(map_side_targets(inv, test, side)))) or "-",
            )
        )
    write("maps.tsv", "index slot pc branch value preview x y side_targets", maps)
    counts = Counter(m[0] for m in maps)
    require(len(counts) == outcomes["map"], "menu missing destinations")
    result = {
        "scope": "structural only",
        "source": digest_sources(project),
        "image": sha,
        "root": inv.root_slot,
        "excluded_slots": sorted(side),
        "boundary_calls": len(handoffs),
        "package": inv.stats(inv.reach),
        "conservative": inv.stats(story),
        "returning": inv.stats(live),
        "unreachable_returns": len(story - live),
        "story_trophies": len(routes),
        "story_counter": sum(v[-1] for v in routes),
        "maps": len(counts),
        "map_candidates": len(maps),
        "map_side_items": sum(r[-1] != "-" for r in maps),
        "map_story_items": sum(r[-1] == "-" for r in maps),
        "task_arms": outcomes,
        "custom_motion": motion,
        "open": Counter(c for v in issues.values() for c in v),
        "open_sites": len(issues),
        "unmatched_native_uses": sum(unmatched.values()),
        "system_inputs": sorted(k for k in variables if k >= 24000),
    }
    if files:
        result["menu"] = menu(files, profile)
        result["glyphs"] = glyphs(files, inv, live, profile)
    text = json.dumps(result, sort_keys=True, ensure_ascii=False, indent=2)
    (out / "summary.json").write_text(text + "\n", encoding="utf8")
    print(
        {
            k: result[k]
            for k in ("returning", "boundary_calls", "open", "maps", "map_candidates")
        }
    )
    if files:
        print(result["menu"], result["glyphs"])


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    for flag in ("exe", "pak", "out"):
        ap.add_argument("--" + flag, type=Path, required=True)
    ap.add_argument("--files", type=Path, help="matching assets only")
    ap.add_argument(
        "--side-slots", required=True, help="comma-separated one-based slots"
    )
    opt = ap.parse_args()
    inventory(
        Path(__file__).resolve().parents[2],
        opt.exe,
        opt.pak,
        opt.files,
        opt.out,
        set(map(int, opt.side_slots.split(","))),
    )
