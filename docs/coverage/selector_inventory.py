"""Static UI checks on package indexes, profiles and script operands.

No UI or interpreter is started. Navigation reachability is a property of the
measured point set under a proposed direction rule, not a native input trace.
"""

import argparse
import hashlib
import json
import re
import struct
from collections import Counter, defaultdict
from pathlib import Path

from delta_inventory import load_profile, require
from display_inventory import sprites
from motion_inventory import sections
from static_inventory import Inventory, mnemonics, read16


def keys(items):
    index = {(pkg, name.lower()): word for word, (pkg, name, _) in items.items()}
    variants = defaultdict(set)
    stats = Counter()
    previous = 0
    for word, (pkg, name, _) in items.items():
        match = re.search(r"(_*)(en|zc)$", name, re.IGNORECASE)
        if not match:
            continue
        stem = name[: match.start()].lower()
        base = index.get((pkg, stem))
        if base is None:
            continue
        sep, suffix = match[1], match[2].lower()
        require(len(sep) <= 3, "unknown locale suffix")
        stats[len(sep)] += 1
        variants[base, suffix].add(word)
        previous += name in (items[base][1] + suffix, items[base][1] + "_" + suffix)
    require(all(len(v) == 1 for v in variants.values()), "ambiguous localized name")
    return {"separators": stats, "previous": previous, "total": len(variants)}, variants


def targets(points):
    require(len(points) == len(set(points)), "overlapping focus centers")
    neighbors = []
    for index, (x, y) in enumerate(points):
        reachable = {index}
        for dx, dy in [(0, 1), (0, -1), (1, 0), (-1, 0)]:
            candidates = []
            for j, (xx, yy) in enumerate(points):
                distance = (xx - x) * dx + (yy - y) * dy
                side = abs((xx - x) * dy - (yy - y) * dx)
                if distance > 0:
                    candidates.append((side > distance, distance + side * 2, j))
            if candidates:
                reachable.add(min(candidates)[2])
        neighbors.append(reachable)
    for i, via in enumerate(neighbors):
        for row in neighbors:
            if i in row:
                row.update(via)
    return min(map(len, neighbors)), len(points)


def layouts(exe, model):
    offset, data = next((r, b) for _, s, r, b in sections(exe) if s == ".rdata")
    result = {}
    for name, n, w, h in [
        ("map", 12, 92, 92),
        ("free", 15, 112, 130),
        ("partner", 11, 112, 130),
    ]:
        row = model["layout"][name]
        coords = [
            struct.unpack_from("<ii", data, row["rva"] - offset + 8 * k)
            for k in row["rows"]
        ]
        enabled = [(x + w, y + h) for x, y in coords[:n]]
        if name == "map":
            enabled.extend(
                [
                    (coords[14][0] + 192, coords[14][1] + 48),
                    (coords[15][0] + 90, coords[15][1] + 90),
                ]
            )
        enabled.extend((x + 150, y + 37) for x, y in coords[-5:])
        result[name] = targets(enabled)
    for count in range(7):
        rows = [(335 + 505 * i, 449) for i in range(3)] + [
            (247 + 285 * i, 929) for i in range(count + 1)
        ]
        rows += [(1750, 120), (1811, 385), (1786, 687), (140, 60)]
        if count == 6:
            rows.pop(9)
            rows.extend([(47, 924), (1870, 924)])
        result["edit-" + str(count)] = targets(rows)
    result["decks"] = targets(
        [(960, 165 + 335 * i) for i in range(3)]
        + [(1797, 489), (1714, 898), (134, 969), (1797, 100)]
    )
    return result


def fields(inv, model):
    by_label = {label: k for k, label in inv.vars.items()}
    require(len(by_label) == len(inv.vars), "ambiguous variables")
    for block, key in [("collection", "マップ選択決定"), ("tennis", "島ポン選択決定")]:
        task = model[block]["map_task"]
        (tid,) = (i for i, nm in inv.tasks.items() if nm == task)
        rows = inv.task_rows[tid]
        require(
            len(rows) == 1 and read16(rows[0][2]) == by_label[key], "selector writeback"
        )
    totals = {}
    banks = [
        ("map_character_list", 38),
        ("ranking_character_id", 38),
        ("SHIMAMON_GET_LIST", 103),
        ("SHIMAMON_LIST", 103),
        ("SFIGHT_LIBRARY_FLAG_STATE_GET", 103),
        ("SFIGHT_LIBRARY_FLAG_STATE_SHOW", 103),
        ("SFIGHT_LIBRARY_FEED_FLAG_INDEX", 20),
        ("SFIGHT_LIBRARY_FEED_STATE_SHOW", 20),
        ("player_id", 5),
        ("player_entry", 5),
        ("tournament8_team_id", 9),
        ("tournament4_team_id", 5),
        ("tournament2_team_id", 3),
        ("team_set_character1", 21),
        ("team_set_character2", 21),
        ("team_set_name", 21),
        ("progress_winner_character_list", 19),
        ("G_RB_TABLE_TENNIS_FREE_MATCH_RELEASE_CHARACTER_FLAG_START_INDEX", 19),
    ]
    for name, length in banks:
        indices = [by_label[f"{name}[{i}]"] for i in range(length)]
        require(
            indices == list(range(indices[0], indices[0] + length)),
            "nonconsecutive bank",
        )
        require(f"{name}[{length}]" not in by_label, "bank continues")
        totals[name] = length
    require(
        all(
            f"player_deck_list_{deck}_{slot}" in by_label
            for deck in range(1, 4)
            for slot in range(1, 4)
        ),
        "deck symbols",
    )
    return {"banks": len(totals), "elements": sum(totals.values()), "deck_slots": 9}


def report(project, exe, scripts, files):
    sha = hashlib.sha256(exe.read_bytes()).hexdigest()
    profile = load_profile(project, sha)
    model = profile["island"]
    items = {}
    for path in files.rglob("*"):
        if path.suffix.lower() != ".pak" or path.stem.upper() not in {
            "OTHCG",
            "EVENTCG",
            "PARTS",
            "SYSCG",
            "SYSCG2",
            "CHARCG",
            "BGCG",
            "MOVCG",
        }:
            continue
        for word, original, size, _ in sprites(path, original=True):
            items[word] = (path.stem, original, size[:2])
    sizes, variants = keys(items)
    m = model["collection"]
    count = m["card_count"]
    require(m["card_stride"] == 4, "unknown card stride")
    for i in range(count):
        word = m["card_base"] + i * 4
        stem = f"sfight_card_{i + 1:04d}_"
        for j, suffix in enumerate(["full", "full_en", "full_zc", "icon"]):
            _, name, extent = items[word + j]
            require(name.lower() == stem + suffix, "card name mismatch")
            require(extent == ((280, 186) if j == 3 else (424, 625)), "card extent")
        require(
            variants[word, "en"] == {word + 1} and variants[word, "zc"] == {word + 2},
            "card locales",
        )
    for i, word in enumerate(m["help_sheets"]):
        for off in range(3):
            require(
                items[word + off][2] == (1920, 1080 * m["help_counts"][i]),
                "help page extent",
            )
    inv = Inventory(scripts, mnemonics(exe), 6)
    reach = layouts(exe, model)
    require(
        all(found == size for found, size in reach.values()), "isolated focus target"
    )
    return {
        "profile": sha,
        "cards": count,
        "card_images": 4 * count,
        "locale": sizes,
        "focus": reach,
        "help_rows": sum(m["help_counts"]),
        "variables": fields(inv, model),
    }


if __name__ == "__main__":
    ap = argparse.ArgumentParser(description=__doc__)
    for flag in ("exe", "pak", "files", "out"):
        ap.add_argument("--" + flag, type=Path, required=True)
    opt = ap.parse_args()
    result = report(Path(__file__).resolve().parents[2], opt.exe, opt.pak, opt.files)
    text = json.dumps(result, sort_keys=True, indent=2)
    with opt.out.open("x", encoding="utf8") as f:
        f.write(text + "\n")
    print(text)
