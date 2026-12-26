"""Reconcile successful input-only runs with the static story inventory.

A visited instruction, a chosen option, an END and a verified visual effect
are different observations. No game, engine, original process or savedata is
loaded by this report. Input game artifacts are read strictly as data.
"""

import argparse
import csv
import hashlib
import json
from collections import Counter
from pathlib import Path

from delta_inventory import load_profile, require
from static_inventory import Inventory, map_cases, mnemonics, read16
from story_inventory import closure, map_side_targets, returns, route_links

SIDE = {2, 3, 278, 279, 280, 414, 415}


def read_json(path):
    return json.loads(path.read_text(encoding="utf8"))


def read_run(plan, directory, image, inv, live, award_pcs):
    receipt = read_json(directory / "acceptance.json")
    require(receipt["image"] == plan["image"] == image, "input image mismatch")
    require(receipt["audio_device"] == "nullaudiodevice", "wrong audio backend")
    require(receipt["complete"] and receipt["award_ok"], "incomplete run")
    require(receipt["sampled_issues"] == 0 and receipt["frames"] > 0, "run failed")
    require(receipt["goal"] == plan["goal"], "wrong ending")
    goal = receipt["goal"]
    end = receipt["terminal"]
    loc = (end["slot"], end["offset"])
    require(tuple(plan["terminal"]) == loc and loc in live, "unexpected END")
    require(inv.index[loc].name == "END", "terminal is not END")
    require(
        all(
            end[k] == 0
            for k in ("unimplemented", "unresolved", "missing_voice", "media_failures")
        ),
        "unresolved command, condition or media",
    )
    require(receipt["prior"] == plan["prior_trophies"], "wrong prior awards")
    prizes = set(plan["prior_trophies"])
    revisit = bool(plan.get("revisit"))
    require(bool(receipt.get("revisit")) == revisit, "different replay modes")
    require((goal in prizes) == (bool(goal) and revisit), "reused award")
    if revisit:
        require(prizes == award_pcs.keys(), "incomplete prior game")

    if goal:
        prizes.add(goal)
    require(set(receipt["trophies"]) == prizes, "unexpected awards or lost progress")
    require(bool(goal) == receipt["earned"], "wrong award status")
    with (directory / "sites.tsv").open(encoding="utf8", newline="") as stream:
        places = [
            (int(row["slot"]), int(row["pc"], 0))
            for row in csv.DictReader(stream, delimiter="\t")
        ]
    sites = set(places)
    require(len(sites) == len(places) == end["script_sites"], "incomplete site list")
    require(sites <= inv.index.keys() and loc in sites, "invalid observed site")
    require({k for k in sites if inv.index[k].name == "END"} == {loc}, "extra END")
    require(
        sites - live <= {k for k in sites if k[0] in SIDE}, "outside story inventory"
    )
    require(
        {k for k in sites if inv.index[k].name == "TROPHY"}
        == ({award_pcs[goal]} if goal else set()),
        "award site not observed",
    )
    actions = receipt["evidence"]
    require(
        len(actions)
        == len(plan["actions"])
        == receipt["actions"]
        == receipt["planned"],
        "incomplete player input",
    )
    inputs = set()
    prev = 0
    for row, expected in zip(actions, plan["actions"]):
        frame, slot, pc, kind, selected = row
        require(prev < frame and (slot, pc) in sites, "invalid player input location")
        prev = frame
        require(
            row[1:] == [expected[k] for k in ("slot", "pc", "input", "value")],
            "unexpected player input",
        )
        op = inv.index[slot, pc]
        if kind == "choice":
            require(op.name == "SELECT", "choice location is not a selection")
            require(0 <= selected < inv.choices[slot, pc][2], "invalid choice")
            require(expected["allowed"][expected["focus"]] == selected, "hidden choice")
        else:
            require(
                kind in ("shop", "map", "dialog") and op.name == "TASK",
                "invalid task input",
            )
            if kind == "map":
                require(selected in expected["allowed"], "invalid map decision")
        inputs.add((slot, pc, kind, selected))
    targets = {tuple(v) for v in plan.get("target_sites", [])}
    require(targets <= live, "expected site outside the main script")
    movies = receipt["movies"]
    film_keys = {(f["slot"], f["offset"]) for f in movies}
    actual = {k for k in sites if inv.index[k].name == "MOVIE"}
    require(receipt["observed_movie_sites"] == end["movie_count"], "missed movie")
    require(
        not movies or (actual == film_keys and end["movie_count"] == len(movies)),
        "film locations do not agree",
    )
    if "playback" in end:
        require(len(end["playback"]) == end["movie_count"], "missing decoder results")
        if movies:
            require(
                all(
                    p["eof"]
                    and p["frames"] >= p["frame_changes"] > 0
                    and p["video_end_us"] > 0
                    and p["audio_end_us"] != 0
                    for p in end["playback"]
                ),
                "no natural EOF",
            )
    recent = receipt["last_observation"]
    require(recent["pcm"] >= recent["non_silent"] > 0, "no non-silent mixed PCM")
    metrics = {
        "language": receipt["language"],
        "goal": goal,
        "revisit": revisit,
        "host_gaps_ms": receipt.get("host_gaps_ms", []),
        "active_seconds": receipt.get("active_seconds"),
        "terminal": list(loc),
        "rendered": receipt["frames"],
        "input_actions": receipt["actions"],
        "keys": receipt["inputs"],
        "prior": receipt["prior"],
        "earned": receipt["trophies"],
        "clock": receipt["clock"],
        "seconds": receipt["seconds"],
        "audio_device": receipt["audio_device"],
        "sampled_pcm": recent["pcm"],
        "sampled_non_silent": recent["non_silent"],
        "unknown": end["unimplemented"],
        "unresolved": end["unresolved"],
        "missing_voice": end["missing_voice"],
        "media_failures": end["media_failures"],
        "missing_texture_ids": end.get("missing_textures"),
        "surface_backdrops": end.get("surface_backdrops"),
        "provisional": end["reasons"],
        "instructions": end["instructions"],
        "message_stops": end["message_count"],
        "choice_stops": end["choice_count"],
        "story_sites": len(sites & live),
        "target_sites": len(targets),
        "observed_target_sites": len(targets & sites),
        "missed_target_sites": sorted(targets - sites),
        "other_sites": len(sites - live),
        "movie_events": end["movie_count"],
        "hands_off_films": movies,
        "playback": end.get("playback"),
    }
    return sites, inputs, metrics


def planned_inputs(directories, sha):
    """Union the selected actions, without treating a plan as an observation."""
    actions = set()
    for folder in directories:
        batch = sorted(folder.glob("route-*.json"))
        require(batch, "empty plan directory")
        for path in batch:
            plan = read_json(path)
            require(plan["image"] == sha, "wrong plan edition")
            for act in plan["actions"]:
                actions.add((act["slot"], act["pc"], act["input"], act["value"]))
    return actions


def compare(exe, archive, pairs, output, complete, plans=(), strict=False):
    sha = hashlib.sha256(exe.read_bytes()).hexdigest()
    profile = load_profile(Path(__file__).resolve().parents[2], sha)
    inv = Inventory(archive, mnemonics(exe), 6)
    scope, boundaries = closure(inv, SIDE)
    live = returns(inv, scope, boundaries)
    awards = {
        row[0]: (inv.root_slot, int(row[1], 0))
        for row in route_links(inv, live, profile)
    }
    require(not inv.gaps, "damaged script input")
    visited, issued, outcomes = set(), set(), []
    seen = set()
    for plan, run in pairs:
        require(run.resolve() not in seen, "same receipt repeated")
        seen.add(run.resolve())
        sites, actions, case = read_run(read_json(plan), run, sha, inv, live, awards)
        outcomes.append(case)
        visited.update(sites)
        issued.update(actions)
    extra = visited - live
    actual = live & visited
    observed = {tuple(row["terminal"]) for row in outcomes}
    exits = {k for k in live if inv.index[k].name == "END"}
    reached = {row["goal"] for row in outcomes if row["goal"] and not row["revisit"]}
    if complete:
        require(observed == exits and reached == awards.keys(), "incomplete ending set")
        require(
            len({tuple(row["terminal"]) for row in outcomes if not row["goal"]}) == 4,
            "missing non-award END",
        )
    options = {
        (s, p, "choice", j)
        for (s, p), (_, _, count) in inv.choices.items()
        if (s, p) in live
        for j in range(count)
    }
    points = {
        (s, p, "map", value)
        for (s, p), _, value, kind in map_cases(inv)
        if (s, p) in live and kind == "has-call"
    }
    require(
        {k for k in issued if k[2] in ("choice", "map")} <= options | points,
        "input lacks static menu item",
    )
    activities = {
        (s, p, "map", value)
        for (s, p), test, value, kind in map_cases(inv)
        if (s, p) in live and kind == "has-call" and map_side_targets(inv, test, SIDE)
    }
    planned = planned_inputs(plans, sha)
    require(
        {k for k in planned if k[2] in ("choice", "map")} <= options | points,
        "plan outside declared choices",
    )
    require(not strict or planned, "strict input comparison requires plans")
    output.mkdir(exist_ok=False, parents=True)

    def table(name, columns, rows):
        with (output / (name + ".tsv")).open(
            "x", newline="", encoding="utf8"
        ) as stream:
            writer = csv.writer(stream, delimiter="\t", lineterminator="\n")
            writer.writerow(columns.split())
            writer.writerows(rows)

    def counts(sites, classify):
        return Counter(
            tag for key in sites if (tag := classify(inv.index[key])) is not None
        )

    def count_table(name, classify):
        static = counts(live, classify)
        dynamic = counts(actual, classify)
        table(
            name,
            "key static visited unvisited",
            (
                (key, static[key], dynamic[key], static[key] - dynamic[key])
                for key in sorted(static)
            ),
        )
        return {"static": len(static), "visited": len(dynamic)}

    def ratio(total, found):
        return {"static": len(total), "visited": len(total & found)}

    def named(*names):
        return ratio({key for key in live if inv.index[key].name in names}, actual)

    metrics = {
        "scope": "union of unique story instruction locations reached by submitted inputs",
        "image": sha,
        "package": hashlib.sha256(archive.read_bytes()).hexdigest(),
        "runs": len(outcomes),
        "award_ids": sorted(reached),
        "observed_terminal_locations": sorted(observed),
        "rendered": sum(r["rendered"] for r in outcomes),
        "player_decisions": sum(r["input_actions"] for r in outcomes),
        "frames_advanced_per_run": "accelerated, except for hands-off films",
        "replays": sum(r["revisit"] for r in outcomes),
        "planned": {
            name: sum(v[2] == name for v in planned)
            for name in ["choice", "map", "dialog", "shop"]
        },
        "planned_but_unissued": len(planned - issued),
        "target_sites": sum(c["target_sites"] for c in outcomes),
        "observed_target_sites": sum(c["observed_target_sites"] for c in outcomes),
        "unplanned_actions": len(issued - planned) if planned else None,
        "unverified_motion_calls": sum(
            sum(
                v for key, v in r["provisional"].items() if key.startswith("CUSTOMMOVE")
            )
            for r in outcomes
        ),
        "mixed_media": {
            "completed_films": sum(
                1 for r in outcomes for clip in r["playback"] or [] if clip["eof"]
            ),
            "skipped_films": sum(
                1 for r in outcomes for clip in r["playback"] or [] if not clip["eof"]
            ),
            "decoded_pictures": sum(
                clip["frames"] for r in outcomes for clip in r["playback"] or []
            ),
            "picture_changes": sum(
                clip["frame_changes"] for r in outcomes for clip in r["playback"] or []
            ),
            "measured_starvation": sum(
                "starved_audio_frames" in clip
                for r in outcomes
                for clip in r["playback"] or []
                if clip["audio_end_us"] is not None
            ),
            "starved_audio_frames": sum(
                clip.get("starved_audio_frames", 0)
                for r in outcomes
                for clip in r["playback"] or []
            ),
            "host_gaps": sum(len(r["host_gaps_ms"]) for r in outcomes),
        },
        "opcodes": count_table("opcodes", lambda op: op.name),
        "flags": count_table("flags", lambda op: f"{op.name}/{op.flag}"),
        "layouts": count_table(
            "layouts", lambda op: f"{op.name}/{op.flag}/{len(op.body)}"
        ),
        "task_ids": count_table(
            "tasks", lambda op: read16(op.body) if op.name == "TASK" else None
        ),
        "scripts": count_table("scripts", lambda op: op.slot),
        "instructions": ratio(live, actual),
        "messages": named("MESSAGE"),
        "movie_commands": named("MOVIE"),
        "conditions": named("IFN", "IFY"),
        "choice_commands": named("SELECT"),
        "map_commands": ratio({k[:2] for k in points}, actual),
        "issued_choices": ratio(options, issued),
        "issued_map_items": ratio(points, issued),
        "issued_story_map_items": ratio(points - activities, issued),
        "issued_activity_map_items": ratio(activities, issued),
        "ends": ratio(exits, actual),
        "trophies": named("TROPHY"),
        "other_script_sites": len(extra),
        "surface_backdrops_seen": sorted(
            {word for r in outcomes for word in r["surface_backdrops"] or []}
        ),
        "unchecked_texture_runs": sum(
            r["missing_texture_ids"] is None for r in outcomes
        ),
        "missing_texture_ids": sorted(
            {word for r in outcomes for word in r["missing_texture_ids"] or []}
        ),
        "hands_off_film_sites": sorted(
            {(p["slot"], p["offset"]) for r in outcomes for p in r["hands_off_films"]}
        ),
        "cases": outcomes,
    }
    table(
        "inputs",
        "slot pc kind value activity planned issued",
        (
            (
                sl,
                hex(pc),
                kind,
                n,
                int((sl, pc, kind, n) in activities) if kind == "map" else "-",
                int((sl, pc, kind, n) in planned) if planned else "-",
                int((sl, pc, kind, n) in issued),
            )
            for sl, pc, kind, n in sorted(options | points | issued | planned)
        ),
    )
    table(
        "unvisited",
        "slot pc opcode",
        ((sl, hex(pc), inv.index[sl, pc].name) for sl, pc in sorted(live - actual)),
    )
    table(
        "other",
        "slot pc opcode",
        ((sl, hex(pc), inv.index[sl, pc].name) for sl, pc in sorted(extra)),
    )
    (output / "summary.json").write_text(
        json.dumps(metrics, indent=2) + "\n", encoding="utf8"
    )
    if strict:
        require(
            issued == planned, "input plan coverage differs from actual issued actions"
        )
        require(
            not metrics["missing_texture_ids"]
            and not metrics["unchecked_texture_runs"],
            "missing or unchecked scene image words",
        )
        require(not activities & issued, "activity branch chosen")
    print(
        json.dumps(
            {k: v for k, v in metrics.items() if k != "cases"}, separators=(",", ":")
        )
    )


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    for name in ["exe", "pak", "out"]:
        p.add_argument("--" + name, required=True, type=Path)
    p.add_argument(
        "--case",
        metavar=("PLAN", "RESULT_DIR"),
        action="append",
        nargs=2,
        type=Path,
        required=True,
    )
    p.add_argument(
        "--all-endings",
        action="store_true",
        help="Require all awards and non-award exits",
    )
    p.add_argument(
        "--plan-dir",
        type=Path,
        action="append",
        default=[],
        help="Previous plan output to compare against the issued inputs",
    )
    p.add_argument(
        "--all-planned",
        action="store_true",
        help="Require equal input sets, no activity map entry and complete scene image checks",
    )
    args = p.parse_args()
    compare(
        args.exe,
        args.pak,
        args.case,
        args.out,
        args.all_endings,
        args.plan_dir,
        args.all_planned,
    )
