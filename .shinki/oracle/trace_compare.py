#!/usr/bin/env python3
"""Normalize and compare LUCA oracle JSONL traces.

Trace records are line-delimited JSON objects with numeric IDs, lengths,
digests, and normalized event names only. Paths, wall-clock timestamps, and
raw game text are intentionally excluded from comparison.
"""

from __future__ import annotations

import argparse
import json
from collections import Counter
from pathlib import Path
from typing import Any


REQUIRED_KEYS = ("seq", "ms", "kind", "hook", "call_id", "checkpoint", "fields", "data_ref")
IGNORED_COMPARE_FIELDS = {"ms"}


def read_trace(path: Path) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    if not path.is_file():
        return records
    with path.open("r", encoding="utf-8") as handle:
        for line_number, raw in enumerate(handle, 1):
            raw = raw.strip()
            if not raw:
                continue
            try:
                value = json.loads(raw)
            except json.JSONDecodeError as error:
                raise ValueError(f"{path.name}:{line_number}: invalid JSON: {error}") from error
            if not isinstance(value, dict):
                raise ValueError(f"{path.name}:{line_number}: trace line is not an object")
            records.append(value)
    return records


def normalize(record: dict[str, Any]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key in REQUIRED_KEYS:
        value = record.get(key)
        if key == "fields":
            if not isinstance(value, dict):
                value = {}
            result[key] = {k: v for k, v in value.items() if k not in IGNORED_COMPARE_FIELDS}
        else:
            result[key] = value
    return result


def summarize(records: list[dict[str, Any]]) -> dict[str, Any]:
    kinds = Counter(str(record.get("kind")) for record in records)
    hooks = Counter(
        str(record.get("hook"))
        for record in records
        if record.get("hook") is not None
    )
    checkpoints = sorted(
        {
            str(record.get("checkpoint"))
            for record in records
            if record.get("checkpoint") is not None
        }
    )
    return {
        "events": len(records),
        "kinds": dict(sorted(kinds.items())),
        "hooks": dict(sorted(hooks.items())),
        "checkpoints": checkpoints,
    }


def compare_traces(original: list[dict[str, Any]], core: list[dict[str, Any]]) -> dict[str, Any]:
    orig_summary = summarize(original)
    core_summary = summarize(core)
    original_normalized = [normalize(record) for record in original]
    core_normalized = [normalize(record) for record in core]

    # Checkpoint groups are the primary alignment boundary. Events are grouped
    # by the most recent checkpoint event in each trace.
    def groups(records: list[dict[str, Any]]) -> dict[str, list[dict[str, Any]]]:
        result: dict[str, list[dict[str, Any]]] = {"_pre": []}
        current = "_pre"
        for record in records:
            if record.get("checkpoint") is not None:
                current = str(record.get("checkpoint"))
                result.setdefault(current, [])
            result.setdefault(current, []).append(normalize(record))
        return result

    orig_groups = groups(original)
    core_groups = groups(core)
    mismatches: list[dict[str, Any]] = []
    if len(original_normalized) != len(core_normalized):
        mismatches.append(
            {
                "kind": "event_count",
                "original": len(original_normalized),
                "core": len(core_normalized),
            }
        )
    common_checkpoints = sorted(set(orig_groups) & set(core_groups))
    for checkpoint in common_checkpoints:
        o = orig_groups[checkpoint]
        c = core_groups[checkpoint]
        if len(o) != len(c):
            mismatches.append(
                {
                    "kind": "checkpoint_event_count",
                    "checkpoint": checkpoint,
                    "original": len(o),
                    "core": len(c),
                }
            )
            continue
        for index, (left, right) in enumerate(zip(o, c)):
            if left != right:
                mismatches.append(
                    {
                        "kind": "checkpoint_event_diff",
                        "checkpoint": checkpoint,
                        "index": index,
                        "original_kind": left.get("kind"),
                        "core_kind": right.get("kind"),
                    }
                )
                break
    return {
        "original": orig_summary,
        "core": core_summary,
        "matched_checkpoints": common_checkpoints,
        "only_original_checkpoints": sorted(set(orig_groups) - set(core_groups) - {"_pre"}),
        "only_core_checkpoints": sorted(set(core_groups) - set(orig_groups) - {"_pre"}),
        "mismatch_count": len(mismatches),
        "mismatches": mismatches,
    }


def find_trace(directory: Path, names: list[str]) -> Path | None:
    for name in names:
        candidate = directory / name
        if candidate.is_file():
            return candidate
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original", required=True, type=Path)
    parser.add_argument("--core", required=True, type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--strict", action="store_true")
    args = parser.parse_args()
    original_trace = find_trace(args.original, ["original-trace.jsonl", "trace.jsonl", "core-trace.jsonl"])
    core_trace = find_trace(args.core, ["core-trace.jsonl", "trace.jsonl", "original-trace.jsonl"])
    if original_trace is None:
        raise SystemExit(f"original trace not found in {args.original}")
    if core_trace is None:
        raise SystemExit(f"core trace not found in {args.core}")
    original = read_trace(original_trace)
    core = read_trace(core_trace)
    report = {
        "schema": "luca.oracle.trace_compare.v1",
        "original_trace_events": len(original),
        "core_trace_events": len(core),
        **compare_traces(original, core),
    }
    if args.strict and report["mismatch_count"]:
        report["status"] = "mismatch"
    else:
        report["status"] = "baseline_recorded" if not report["mismatch_count"] else "differences_recorded"
    text = json.dumps(report, indent=2, ensure_ascii=True, sort_keys=True) + "\n"
    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(text, encoding="utf-8")
    else:
        print(text, end="")
    return 3 if args.strict and report["mismatch_count"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
