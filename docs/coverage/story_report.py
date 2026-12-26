"""Build a local, offline review of numeric acceptance receipts and open sites."""

import argparse
import csv
import json
from pathlib import Path


def build(results, inventory, output):
    def data(folder):
        return json.loads((folder / "summary.json").read_text(encoding="utf8"))

    def rows(folder, name):
        with (folder / (name + ".tsv")).open(encoding="utf8", newline="") as source:
            return list(csv.DictReader(source, delimiter="\t"))

    coverage, static = data(results), data(inventory)
    if coverage["image"] != static["image"]:
        raise ValueError("different program editions")
    if coverage["instructions"]["static"] != static["returning"]["records"]:
        raise ValueError("different story scope")

    # Keep paths, filenames, dialog strings and the saved progress outside
    # the report. Only numeric instruction locations are linked across files.
    pending = rows(inventory, "pending")
    unvisited = {(int(r["slot"]), int(r["pc"], 0)) for r in rows(results, "unvisited")}
    payload = {
        "summary": {k: v for k, v in coverage.items() if k != "cases"},
        "cases": [
            {
                "language": case["language"],
                "award": case["goal"],
                "replay": case["revisit"],
                "end": case["terminal"],
                "steps": case["input_actions"],
                "renders": case["rendered"],
                "messages": case["message_stops"],
                "sites": case["story_sites"],
                "provisional": sum(case["provisional"].values()),
                "hostGaps": len(case["host_gaps_ms"]),
                "missing": case["missing_texture_ids"],
                "errors": sum(
                    case[name]
                    for name in (
                        "unknown",
                        "unresolved",
                        "media_failures",
                        "missing_voice",
                    )
                ),
                "films": [
                    {
                        "done": clip["eof"],
                        "frames": clip["frames"],
                        "changes": clip["frame_changes"],
                        "starved": clip.get("starved_audio_frames"),
                        "pcm": clip["audio_end_us"],
                        "video": clip["video_end_us"],
                    }
                    for clip in case["playback"] or []
                ],
            }
            for case in coverage["cases"]
        ],
        "inputs": rows(results, "inputs"),
        "scripts": rows(results, "scripts"),
        "opcodes": rows(results, "opcodes"),
        "tasks": rows(results, "tasks"),
        "pending": [
            [
                r["slot"],
                r["pc"],
                r["name"],
                r["reasons"],
                (int(r["slot"]), int(r["pc"], 0)) not in unvisited,
            ]
            for r in pending
        ],
    }
    template = Path(__file__).with_name("story_report.html").read_text(encoding="utf8")
    encoded = json.dumps(payload, ensure_ascii=True, separators=(",", ":"))
    if template.count("%%DATA%%") != 1:
        raise ValueError("missing report template slot")
    output.write_text(
        template.replace("%%DATA%%", encoded.replace("<", "\\u003c")), encoding="utf8"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for flag in ["results", "inventory", "out"]:
        parser.add_argument("--" + flag, required=True, type=Path)
    args = parser.parse_args()
    build(args.results, args.inventory, args.out)
