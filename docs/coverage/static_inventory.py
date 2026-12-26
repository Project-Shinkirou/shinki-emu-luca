"""Read-only, independent LUCA script inventory. This counts records and possible
control-flow edges, not actual player paths or the original executable's behavior."""

import argparse
import csv
import hashlib
import json
import re
import struct
from collections import Counter, defaultdict, deque
from dataclasses import dataclass
from pathlib import Path


def read16(b, pos=0):
    return struct.unpack_from("<H", b, pos)[0]


def read32(b, pos=0):
    return struct.unpack_from("<I", b, pos)[0]


def signed(b, pos=0):
    return struct.unpack_from("<h", b, pos)[0]


def label(b):
    count = signed(b)
    n = abs(count) * (2 if count > 0 else 1)
    end = 2 + n + (2 if count > 0 else int(count != 0))
    if end > len(b) or any(b[2 + n : end]):
        raise ValueError("malformed string operand")
    return b[2 : 2 + n].decode("utf-16-le" if count > 0 else "utf8"), b[end:]


def pak(path):
    b = path.read_bytes()
    data, n, _base, unit, sub, _, _, _, flags = struct.unpack_from("<9I", b)
    start = 36 + 4 * (1, 2, 4, 5, 7)[flags & 7]
    if not (flags & 1024 and 0 < n <= 65536 and start + 8 * n <= data < len(b)):
        raise ValueError("expected a named script PAK")
    begin = sub or read32(b, start - 4)
    names = b[begin:data].split(b"\0")[int(bool(sub)) :]
    if len(names) < n:
        raise ValueError("truncated index")
    for i in range(n):
        o, l = struct.unpack_from("<II", b, start + i * 8)
        if not data <= o * unit <= len(b) - l:
            raise ValueError("invalid PAK range")
        yield names[i].decode("utf8"), b[o * unit : o * unit + l]


def mnemonics(exe):
    """Find a contiguous PE32+ static mnemonic table. No code is mapped or run."""
    data = exe.read_bytes()
    nt = read32(data, 60)
    if data[nt : nt + 4] != b"PE\0\0" or read16(data, nt + 24) != 0x20B:
        raise ValueError("expected PE32+")
    base = struct.unpack_from("<Q", data, nt + 48)[0]
    count = read16(data, nt + 6)
    sections = nt + 24 + read16(data, nt + 20)
    runs = []
    for pos in range(sections, sections + 40 * count, 40):
        name, _vs, rva, size, raw = struct.unpack_from("<8sIIII", data, pos)
        if name.rstrip(b"\0") != b".rdata":
            continue
        b = data[raw : raw + size]
        for m in re.finditer(b"EQU\0", b):
            address = struct.pack("<Q", base + rva + m.start())
            for ptr in re.finditer(re.escape(address), b):
                names = []
                for i in range(ptr.start(), min(ptr.start() + 2048, len(b) - 7), 8):
                    c = struct.unpack_from("<Q", b, i)[0] - base - rva
                    if not 0 <= c < len(b):
                        break
                    raw_name = b[c : c + 48].split(b"\0")[0]
                    if not re.fullmatch(rb"[A-Z0-9_]+", raw_name):
                        break
                    names.append(raw_name.decode())
                if {"TASK", "MESSAGE", "FARCALL", "END", "IMAGELOAD"} <= set(names):
                    runs.append(names)
    return max(runs, key=len)


@dataclass(slots=True)
class Op:
    slot: int
    pc: int
    end: int
    name: str
    opcode: int
    flag: int
    body: bytes

    @property
    def key(self):
        return (self.slot, self.pc)

    @property
    def form(self):
        return (self.opcode, self.flag, len(self.body))


def stream(slot, data, names):
    pc = 0
    while pc < len(data):
        if len(data) - pc < 4:
            if not any(data[pc:]):
                break
            raise ValueError("truncated header")
        size, code, flag = struct.unpack_from("<hBB", data, pc)
        if size == 0:
            size = len(data) - pc
        if size < 4 or size > 65535 or pc + size > len(data):
            raise ValueError("record length")
        end = pc + size
        fixed = (0, 2, 4, 4)[flag] if flag < 4 else 0
        if code >= len(names) or flag > 3 or size < 4 + fixed:
            raise ValueError("unexpected opcode/flag")
        yield Op(
            slot,
            pc,
            end + (size & 1),
            names[code] if code < len(names) else "?",
            code,
            flag,
            data[pc + 4 + fixed : end],
        )
        pc = end + (size & 1)


def exprs(op):
    b = op.body
    if op.name in ("IFN", "IFY"):
        yield "test", label(b)[0]
    elif op.name in ("EQU", "EQUN", "ADD", "SUB"):
        p = signed(b)
        tail = b[2:]
        if p < 0:
            value, tail = label(tail)
            yield "index", value
        if op.name != "EQUN" and signed(tail) < 0:
            value, tail = label(tail)
            yield "rhs", value
    elif op.name == "FARCALL":
        tail = label(b[2:])[1][4:]
        while tail:
            value, tail = label(tail)
            yield "arg", value


def edges(op, symbols):
    b = op.body
    fall = (op.slot, op.end)
    match op.name:
        case "IFN" | "IFY":
            yield "taken", (op.slot, read32(b, len(b) - 4))
            yield "fall", fall
        case "GOTO":
            yield "jump", (op.slot, read32(b))
        case "GOSUB":
            yield "call", (op.slot, read32(b, 2))
            yield "resume", fall
        case "JUMP" | "FARCALL":
            name, tail = label(b if op.name == "JUMP" else b[2:])
            yield (
                "tail" if op.name == "JUMP" else "far",
                (
                    symbols.get(name, 0) if name else op.slot,
                    read32(tail) if tail else 0,
                ),
            )
            if op.name == "FARCALL":
                yield "resume", fall
        case "RETURN" | "FARRETURN" | "END":
            return
        case _:
            yield "next", fall


class Inventory:
    def __init__(self, path, names, root_slot):
        self.root_slot = root_slot
        self.names = names
        self.payload = list(pak(path))
        self.symbols = {name: i for i, (name, _) in enumerate(self.payload, 1)}
        self.index = {}
        self.scripts = {}
        self.tables = {}
        self.gaps = []
        for i, (name, data) in enumerate(self.payload, 1):
            try:
                seq = list(stream(i, data, names))
            except ValueError:
                seq = []
            if not seq:
                self.tables[i] = name
            else:
                self.scripts[i] = seq
                for op in seq:
                    self.index[op.key] = op
        self.tasks = {
            i: s.decode().removeprefix("task::")
            for i, s in enumerate(self.entry("_task").rstrip(b"\0").split(b"\0"), 1)
        }
        self.vars = {}
        raw = self.entry("_varname")
        pos = 0
        while pos + 2 < len(raw):
            end = raw.index(0, pos + 2)
            self.vars[read16(raw, pos)] = raw[pos + 2 : end].decode("utf8")
            pos = end + 1
        self.calls = defaultdict(list)
        self.refs = defaultdict(list)
        self.assignments = set()
        for k, op in self.index.items():
            if op.name in ("EQU", "EQUN", "ADD", "SUB", "SELECT"):
                self.assignments.add(read16(op.body))
            for role, expr in exprs(op):
                for m in re.finditer(r"@([^\s()+\-*/%,&|!=<>]+)", expr):
                    self.calls[m[1]].append((k, role))
                for v in re.findall(r"#(\d+)", expr):
                    self.refs[int(v)].append(k)
        self.graph = defaultdict(list)
        self.targets = []
        self.edge_types = Counter()
        for k, op in self.index.items():
            for kind, t in edges(op, self.symbols):
                if t not in self.index:
                    if kind == "next" and op.end >= len(self.payload[op.slot - 1][1]):
                        continue
                    self.gaps.append((k, kind, t))
                else:
                    self.graph[k].append(t)
                if kind not in ("next", "resume"):
                    self.targets.append((k, kind, t))
                self.edge_types[kind] += 1
        self.reach = self.expand([(root_slot, 0)])
        self.debug = self.expand([(1, 0)])
        self.setup = self.expand(
            [
                (self.symbols[name], 0)
                for name in [
                    "_arflag",
                    "_varstr",
                    "_shakelist",
                    "_scissor_trianglelist",
                ]
                if name in self.symbols
            ]
        )
        self.conditional = {
            k for k, op in self.index.items() if op.name in ("IFY", "IFN")
        }
        self.choices = {}
        for k, op in self.index.items():
            if op.name == "SELECT":
                text = op.body[8:]
                counts = []
                for _ in range(3):
                    slot, text = label(text)
                    counts.append(slot.count("$d") + 1 if slot else 0)
                self.choices[k] = (read16(op.body), tuple(counts), read16(text, 2))
        self.task_rows = defaultdict(list)
        for key, op in self.index.items():
            if op.name == "TASK":
                self.task_rows[read16(op.body)].append((key, op.flag, op.body[2:]))

    def entry(self, name):
        return self.payload[self.symbols[name] - 1][1]

    def expand(self, seeds):
        todo = deque(seeds)
        seen = set()
        while todo:
            key = todo.popleft()
            if key not in self.index or key in seen:
                continue
            seen.add(key)
            todo.extend(self.graph.get(key, []))
        return seen

    def stats(self, keys):
        ops = [self.index[k] for k in keys]
        code = Counter(o.name for o in ops)
        Counter(o.opcode for o in ops)
        tasks = Counter(read16(o.body) for o in ops if o.name == "TASK")
        calls = Counter(
            {
                name: sum(k in keys for k, role in entries)
                for name, entries in self.calls.items()
            }
        )
        choices = Counter(v[2] for k, v in self.choices.items() if k in keys)
        return {
            "streams": len({o.slot for o in ops}),
            "records": len(ops),
            "opcodes": len(code),
            "flag_forms": len({(o.opcode, o.flag) for o in ops}),
            "length_forms": len({o.form for o in ops}),
            "task_names": len(tasks),
            "task_records": sum(tasks.values()),
            "native_names": sum(n > 0 for n in calls.values()),
            "native_sites": sum(calls.values()),
            "messages": code["MESSAGE"],
            "choices": sum(choices.values()),
            "options": sum(i * c for i, c in choices.items()),
            "conditions": code["IFN"] + code["IFY"],
            "ends": code["END"],
            "jumps": code["JUMP"],
            "far_calls": code["FARCALL"],
        }

    def groups(self):
        return {
            "all": self.index.keys(),
            "entry": self.reach,
            "setup": self.setup,
            "outside": set(self.index) - self.reach - self.setup,
            "debug": self.debug,
        }

    def print(self):
        print(
            "entry count",
            len(self.payload),
            "non-code slots",
            sorted(self.tables),
            "dispatch",
            len(self.names),
        )
        for group, keys in self.groups().items():
            print(group, self.stats(keys))
        print("edges", self.edge_types, "gaps", len(self.gaps), self.gaps[:6])
        print("choice forms", Counter(self.choices.values()))
        print("outside slots", sorted(set(self.scripts) - {k[0] for k in self.reach}))
        print("unicode native names", sum(not k.isascii() for k in self.calls))
        print(
            "startups",
            sum(
                any(o.name == "STARTUP_BETGIN" for o in seq)
                for seq in self.scripts.values()
            ),
        )


def body_mode(op):
    """Distinguish observed operand alternatives without inventing handler behavior."""
    b = op.body
    n = op.name
    if n in ("EQU", "ADD", "SUB"):
        return (
            "signed-constant"
            if b[2:4] == b"\xfe\x7f"
            else (
                "random"
                if b[4:].startswith(b"@math.rand(")
                else ("call-discard" if read16(b) == 0 else "call-assign")
                if b"@" in b[4:]
                else "expression"
            )
        )
    if n == "EQUN":
        return "indexed" if signed(b) < 0 else "direct"
    if n == "VARSTR":
        return ("reference-" if read16(b) < 101 else "text-") + str(read16(b, 2))
    if n in ("IFY", "IFN"):
        test = label(b)[0]
        if "@" in test:
            return "native"
        if "$" in test:
            return "string"
        if "[" in test:
            return "indexed"
        if "&&" in test or "||" in test:
            return "logical"
        if "&" in test or "|" in test:
            return "bitwise"
        if any(ch in test for ch in "<>=!"):
            return "comparison"
        return "truth"
    if n in ("JUMP", "FARCALL"):
        dest, tail = label(b[2:] if n == "FARCALL" else b)
        return ("named" if dest else "current") + (
            "-arguments" if len(tail) > 4 else "-offset" if tail else "-start"
        )
    if n == "MESSAGE":
        tail = b[2:]
        mask = 0
        for bit in (1, 2, 4):
            value, tail = label(tail)
            if value:
                mask |= bit
        return ("voice" if read16(b) > 0 else "silent") + f"-text{mask}-tail{len(tail)}"
    if n == "SELECT":
        return f"choices-{read16(b, len(b) - 2)}"
    if n in ("IMAGELOAD", "IMAGEUPDATE"):
        tag = "high-word-" if read16(b, 2) >= 65000 else "asset-"
        return tag + str(len(b))
    if n in (
        "SCISSOR",
        "SEPIA",
        "MOVE",
        "QUAKE",
        "FADE",
        "SCALE",
        "ROT",
        "BMODE",
        "PRIORITY",
        "MASK",
        "DISP",
        "SWAP",
        "EVSCROLL",
        "CUSTOMMOVE",
    ):
        if n == "SEPIA":
            return ("negative" if b[0] >= 128 else "direct") + (
                "-clear" if b[2] == 0 else "-set"
            )
        if n == "MOVE":
            return (
                ("negative" if b[0] >= 128 else "direct")
                + "-flags"
                + str(read16(b, 3))
                + "-"
                + str(len(b))
            )
        if n == "BMODE":
            return "mode-" + str(b[2])
        return ("negative-" if b[0] >= 128 else "direct-") + str(len(b))
    if n == "DRAW":
        if not b:
            return "empty"
        return (
            ("instant" if read16(b) == 0 else "timed")
            + ("-style" + str(read16(b, 2)) if len(b) > 2 else "")
            + "-"
            + str(len(b))
        )
    if n == "WIPE":
        return "style-" + str(read16(b))
    if n in ("WAIT", "WAIT_COUNT"):
        if not b:
            return "empty"
        return (
            ("negative" if signed(b) < 0 else "zero" if signed(b) == 0 else "positive")
            + "-"
            + str(len(b))
        )
    if n == "TASK":
        return "task"  # task-specific formats have a separate table
    if n == "BGM":
        return (
            ("no-arg" if not b else "stop" if read32(b) == 0 else "play")
            + "-"
            + str(len(b))
        )
    if n == "SE":
        return (
            (
                "no-arg"
                if not b
                else "channel"
                if len(b) < 5
                else "stop"
                if read32(b, 1) == 0
                else "play"
            )
            + "-"
            + str(len(b))
        )
    if n == "VOLUME":
        return "bus" + str(b[0]) + "-" + str(len(b))
    if n in ("LOG_BEGIN", "VARSTR_SET", "PRINTF", "DIALOG"):
        return "text"
    if n == "MOVIE":
        return "tail-" + str(len(label(b)[1]))
    if n == "INIT":
        return "group" if b[1] == 255 else "single"
    return "bytes-" + str(len(b))


def native_occurrences(inv):
    for k, op in inv.index.items():
        for role, expr in exprs(op):
            for m in re.finditer(r"@([^\s()+\-*/%,&|!=<>]+)", expr):
                rest = expr[m.end() :]
                kind = "bare"
                if rest.startswith("("):
                    depth = 0
                    args = 0
                    for i, ch in enumerate(rest):
                        if ch == "(":
                            depth += 1
                        elif ch == ")":
                            depth -= 1
                            if depth == 0:
                                args += int(i > 1)
                                break
                        elif ch == "," and depth == 1:
                            args += 1
                    kind = "arity-" + str(args)
                yield k, role, m[1], kind


def map_cases(inv):
    for idx, records in inv.task_rows.items():
        if inv.tasks[idx].lower() != "mapselectrb":
            continue
        for key, f, args in records:
            var = read16(args)
            seq = inv.scripts[key[0]]
            pos = next(j for j, v in enumerate(seq) if v.pc == key[1])
            for row in seq[pos + 1 :]:
                if row.name in ["TASK", "END", "FARRETURN", "RETURN"]:
                    break
                if row.name != "IFN":
                    continue
                cond, tail = label(row.body)
                match = re.fullmatch(
                    r"#([0-9]+)==([0-9]+)", re.sub(r"[\s()]", "", cond)
                )
                if not match or int(match[1]) != var:
                    continue
                limit = read32(tail)
                guarded = [op for op in seq if row.pc < op.pc < limit]
                kind = "other"
                if any(op.name in ["GOSUB", "FARCALL", "JUMP"] for op in guarded):
                    kind = "has-call"
                elif any(op.name in ["ADD", "SUB"] for op in guarded):
                    kind = "counter"
                elif any(
                    op.name == "GOTO" and read32(op.body) <= key[1] for op in guarded
                ):
                    kind = "return-to-picker"
                yield key, row.key, int(match[2]), kind


def static_rows(inv):
    cases = defaultdict(list)
    for k, op in inv.index.items():
        cases[op.opcode, op.flag, body_mode(op)].append(k)
    return cases


def digest_sources(project):
    roots = ["Source/Families/shinki-emu-luca", "Source/Cores/shinki.emu.luca"]
    paths = {
        project / p
        for p in [
            "Cargo.lock",
            "Cargo.toml",
            ".shinki/runtime.json",
            ".shinki/core.toml",
            "Assets/Profiles.json",
        ]
    }
    for r in roots:
        paths.update((project / r).rglob("*.rs"))
        paths.add(project / r / "Cargo.toml")
    h = hashlib.sha256()
    for p in sorted(paths, key=lambda p: p.relative_to(project).as_posix()):
        if not p.is_file():
            continue
        h.update(p.relative_to(project).as_posix().encode() + b"\0")
        h.update(hashlib.sha256(p.read_bytes().replace(b"\r\n", b"\n")).digest())
    return h.hexdigest()


def class_counts(inv):
    result = {}
    for group, keys in inv.groups().items():
        if group == "debug":
            continue
        stat = inv.stats(keys)
        events = Counter()
        names = Counter()
        for key in keys:
            op = inv.index[key]
            name = op.name
            b = op.body
            names[name] += 1
            if name == "TASK":
                events["task." + inv.tasks[read16(b)]] += 1
            if name in ("EQU", "ADD", "SUB") and b[2:4] == b"\xfe\x7f":
                events["immediate_rhss"] += 1
            if name == "EQU" and signed(b, 2) < 0 and not label(b[2:])[1]:
                events["equ_no_offset"] += 1
            if name in ("IFN", "IFY", "EQU") and any(
                "@" in expr for role, expr in exprs(op)
            ):
                events["native_instructions." + name] += 1
            if (
                name
                in ["SEPIA", "SCISSOR", "MOVE", "QUAKE", "FADE", "CUSTOMMOVE", "INIT"]
                and b[0] >= 128
            ):
                events["negative_group." + name] += 1
            if name == "MESSAGE":
                if read16(b):
                    events["message_voice"] += 1
                rest = b[2:]
                any_slot = False
                for j in range(3):
                    msg, rest = label(rest)
                    any_slot |= bool(msg)
                    for m in re.finditer(r"\$\(([0-9]+)\)", msg):
                        events["text_var." + m[1]] += 1
                if not any_slot:
                    events["message_no_text"] += 1
            if name == "WAIT" and b and signed(b) < 0:
                events["negative_wait"] += 1
            if name in ["IFN", "IFY"]:
                events["condition." + body_mode(op)] += 1
            if name == "SCALE" and len(b) > 12:
                events["scale_extra"] += 1
            if name == "FADE" and len(b) > 5:
                events["fade_extra"] += 1
            if name == "MOVIE":
                events[body_mode(op)] += 1
        result[group] = {
            "counts": stat,
            "opcodes": dict(names),
            "details": dict(events),
        }
    return result


def return_sensitive(inv, policy="all"):
    """Static graph refinement. Require at least one matching return path in a
    callee before adding the call's continuation. This never evaluates game state.
    'baseline' and 'candidate' are counterfactual edge filters, not traces.
    """
    graph = inv.graph
    # The first successor of a call is the callee. The second is its continuation.
    can_return = set()
    parents = defaultdict(list)
    gates = set()
    for key, targets in graph.items():
        op = inv.index[key]
        if op.name in ("GOSUB", "FARCALL"):
            gates.add(key)
        for t in targets:
            parents[t].append(key)
    blocked = set()
    linear = set()
    if policy in ("baseline", "candidate"):
        for key in inv.conditional:
            mode = body_mode(inv.index[key])
            if mode == "native" or (
                policy == "baseline" and mode in ("indexed", "string")
            ):
                linear.add(key)
    if policy == "baseline":
        for key, op in inv.index.items():
            if (
                op.name == "EQU"
                and signed(op.body, 2) < 0
                and not label(op.body[2:])[1]
            ):
                blocked.add(key)
    todo = deque(k for k, o in inv.index.items() if o.name in ("RETURN", "FARRETURN"))
    can_return.update(todo)
    while todo:
        here = todo.popleft()
        for parent in parents.get(here, ()):
            if parent in can_return or parent in blocked:
                continue
            if parent in gates and not all(
                child in can_return for child in graph[parent]
            ):
                continue
            if parent in linear and here != graph[parent][-1]:
                continue
            can_return.add(parent)
            todo.append(parent)
    walk = deque([(inv.root_slot, 0)])
    seen = set()
    lost = set()
    while walk:
        k = walk.popleft()
        if k in seen:
            continue
        seen.add(k)
        targets = graph.get(k, ())
        if k in blocked:
            continue
        if k in linear:
            targets = targets[-1:]
        if k in gates and targets[0] not in can_return:
            lost.add(k)
            targets = targets[:1]
        walk.extend(targets)
    return seen, lost, linear & seen, blocked & seen


def closure_summary(inv):
    out = {}
    reference = None
    for policy in ("all", "baseline", "candidate"):
        keys, lost, linear, blocked = return_sensitive(inv, policy)
        if reference is None:
            reference = keys
        removed = reference - keys

        def refs(candidates):
            return [f"S{i}+{pc:#x}" for i, pc in sorted(candidates)]

        stat = inv.stats(keys)
        stat.update(
            calls_without_return=len(lost),
            linearized=len(linear),
            blocked_at_rhs=len(blocked),
            no_return_calls=refs(lost),
            terminal_sites=refs(k for k in keys if inv.index[k].name == "END"),
            missing_choices=refs(removed & inv.choices.keys()),
            missing_tasks=sorted(
                {
                    i
                    for i, group in inv.task_rows.items()
                    if any(k in reference for k, _, _ in group)
                    and not any(k in keys for k, _, _ in group)
                }
            ),
            missing_slots=sorted({k[0] for k in reference} - {k[0] for k in keys}),
            lost_by_slot=dict(sorted(Counter(k[0] for k in removed).items())),
        )
        out[policy] = stat
    return out


def emit_tables(inv, output):
    output.mkdir(parents=True, exist_ok=True)

    def table(filename, header, rows):
        with (output / filename).open("w", encoding="utf8", newline="") as f:
            w = csv.writer(f, delimiter="\t", lineterminator="\n")
            w.writerow(header.split())
            for row in rows:
                w.writerow(row)

    def counts(keys):
        return (
            len(keys),
            sum(x in inv.reach for x in keys),
            sum(x in inv.setup for x in keys),
        )

    forms = defaultdict(list)
    for k, v in inv.index.items():
        forms[v.form].append(k)
    table(
        "widths.tsv",
        "opcode mnemonic flag body_bytes total entry tables",
        (
            (op, inv.names[op], fl, length, *counts(keys))
            for (op, fl, length), keys in sorted(forms.items())
        ),
    )
    table(
        "cases.tsv",
        "opcode mnemonic flag form total entry tables slot pc",
        (
            (op, inv.names[op], fl, case, *counts(keys), keys[0][0], hex(keys[0][1]))
            for (op, fl, case), keys in sorted(static_rows(inv).items())
        ),
    )
    table(
        "edges.tsv",
        "slot pc mnemonic edge to_slot to_pc from_entry",
        (
            (
                k[0],
                hex(k[1]),
                inv.index[k].name,
                kind,
                t[0],
                hex(t[1]),
                int(k in inv.reach),
            )
            for k, kind, t in inv.targets
        ),
    )
    table(
        "selectors.tsv",
        "slot pc variable slots declared entry",
        (
            (k[0], hex(k[1]), v[0], "/".join(map(str, v[1])), v[2], int(k in inv.reach))
            for k, v in inv.choices.items()
        ),
    )
    table(
        "calls.tsv",
        "slot pc owner role name syntax entry",
        (
            (k[0], hex(k[1]), inv.index[k].name, role, name, shape, int(k in inv.reach))
            for k, role, name, shape in native_occurrences(inv)
        ),
    )
    table(
        "tasks.tsv",
        "slot pc id name flag payload_bytes entry",
        (
            (k[0], hex(k[1]), i, inv.tasks[i], flag, len(b), int(k in inv.reach))
            for i, rows in sorted(inv.task_rows.items())
            for k, flag, b in rows
        ),
    )
    table(
        "maps.tsv",
        "slot task_pc test_pc selector_value structure",
        (
            (k[0], hex(k[1]), hex(test[1]), result, kind)
            for k, test, result, kind in map_cases(inv)
        ),
    )
    table(
        "scripts.tsv",
        "slot instructions entry tables conditions entry_conditions choices calls end_sites entry_end_sites",
        (
            (
                i,
                *counts([op.key for op in rows]),
                sum(op.key in inv.conditional for op in rows),
                sum(op.key in inv.conditional and op.key in inv.reach for op in rows),
                sum(op.name == "SELECT" for op in rows),
                sum(op.name in ["GOSUB", "FARCALL"] for op in rows),
                sum(op.name == "END" for op in rows),
                sum(op.name == "END" and op.key in inv.reach for op in rows),
            )
            for i, rows in sorted(inv.scripts.items())
        ),
    )
    stat = class_counts(inv)
    stat["return_sensitive"] = closure_summary(inv)
    (output / "inventory.json").write_text(
        json.dumps(stat, ensure_ascii=False, indent=2, sort_keys=True) + "\n",
        encoding="utf8",
    )


def asset_inventory(root, inv):
    """Read fixed header and bounded entry prefixes. No image or audio is decoded."""
    packages = {}
    domains = defaultdict(set)
    images = {}
    for path in sorted(
        p for p in root.rglob("*") if p.suffix.lower() == ".pak" and p.is_file()
    ):
        size = path.stat().st_size
        with path.open("rb") as f:
            header = f.read(36)
            end, count, first, unit, _, _, _, _, flags = struct.unpack("<9I", header)
            if flags & 7 > 4:
                raise ValueError("unsupported PAK header")
            stride = 36 + 4 * (1, 2, 4, 5, 7)[flags & 7]
            if not 0 < unit <= 65536 or not stride + count * 8 <= end <= min(
                size, 16777216
            ):
                raise ValueError("index outside the supported header range")
            f.seek(0)
            data = f.read(end)
            kind = Counter()
            audio = Counter()
            modes = Counter()
            domain = path.parent.name.lower()
            if path.stem.casefold() == "sysse":
                domain = "sysse"
            for idx, (start, length) in enumerate(
                struct.iter_unpack("<II", data[stride : stride + count * 8])
            ):
                if not length:
                    kind["empty"] += 1
                    continue
                if not end <= start * unit <= size - length:
                    kind["invalid-range"] += 1
                    continue
                f.seek(start * unit)
                prefix = f.read(min(length, 1536 if domain == "music" else 72))
                if prefix.startswith(b"MVT\0"):
                    fmt = "MVT"
                    if (
                        len(prefix) < 34
                        or 34 + read32(prefix, 30) != length
                        or not all(struct.unpack_from("<4H", prefix, 4))
                    ):
                        kind["bad-mvt"] += 1
                        continue
                    modes["packing-" + str(prefix[23])] += 1
                elif prefix[:3] in [b"CZ0", b"CZ1", b"CZ2", b"CZ3", b"CZ4"]:
                    fmt = prefix[:3].decode("ascii")
                elif prefix.startswith((b"OggS", b"OGGPAK\0")):
                    fmt = "Ogg"
                    domains[domain].add(first + idx)
                    pos = prefix.find(b"\x01vorbis")
                    if pos >= 0 and len(prefix) >= pos + 16:
                        channels, rate = struct.unpack_from("<BI", prefix, pos + 11)
                        audio[f"{channels}x{rate}"] += 1
                    if b"LOOPSTART=" in prefix:
                        audio["loopstart-tag"] += 1
                    if b"LOOPEND=-1" in prefix:
                        audio["loopend-EOF"] += 1
                else:
                    fmt = "other"
                kind[fmt] += 1
                if domain == "image":
                    images[first + idx] = fmt
            packages[path.relative_to(root).as_posix()] = {
                "count": count,
                "types": kind,
                "first": first,
                "block": unit,
                "audio": audio,
                "mvt": modes,
            }
    webm = Counter()
    for file in root.rglob("*"):
        if not file.is_file() or file.suffix.casefold() != ".webm":
            continue
        with file.open("rb") as f:
            prefix = f.read(4096)
        webm["loose"] += 1
        for marker in (b"V_VP9", b"A_VORBIS", b"A_OPUS"):
            if marker in prefix:
                webm[marker.decode("ascii")] += 1
    result = {
        "packages": packages,
        "loose_movies": webm,
        "intersecting_voice_effect_words": len(domains["sysse"] & domains["voice"]),
    }
    voice_only = set()
    for name, keys in [("all", inv.index.keys()), ("entry", inv.reach)]:
        refs = Counter()
        exceptions = []
        movie_words = set()
        for k in sorted(keys):
            op = inv.index[k]
            b = op.body
            if op.name in ("IMAGELOAD", "IMAGEUPDATE"):
                word = read16(b, 2)
                filetype = images.get(word, "unresolved")
                if word in (65000, 65001):
                    filetype = "movie-target"
                if word == 32767:
                    filetype = "stored"
                if filetype == "MVT":
                    movie_words.add(word)
                if filetype == "unresolved":
                    exceptions.append((k[0], hex(k[1]), op.name, word))
                refs[op.name + "." + filetype] += 1
            elif op.name == "MESSAGE":
                word = read16(b)
                if word:
                    refs[
                        "voice-or-effect"
                        if word in domains["sysse"] & domains["voice"]
                        else "voice"
                        if word in domains["voice"]
                        else "voice-unresolved"
                    ] += 1
            elif op.name == "BGM" and len(b) >= 4 and read32(b) > 0:
                refs[
                    "music" if read32(b) in domains["music"] else "music-unresolved"
                ] += 1
            elif op.name == "SE" and len(b) >= 5 and read32(b, 1) > 0:
                word = read32(b, 1)
                if (
                    word in domains["voice"]
                    and word not in domains["se"]
                    and word not in domains["sysse"]
                ):
                    voice_only.add(word)
                if word not in domains["se"]:
                    exceptions.append((k[0], hex(k[1]), op.name, word))
                refs[
                    "effect"
                    if word in domains["se"]
                    else "effect-in-voice"
                    if word in domains["voice"]
                    else "effect-unresolved"
                ] += 1
        if name == "all":
            result["referenced_mvt_ids"] = sorted(movie_words)
            result["effect_ids_in_voice_only"] = sorted(voice_only)
        result[name] = {
            "refs": refs,
            "exceptions": exceptions,
            "distinct_mvt": len(movie_words),
        }
    return result


def review_reason(op, candidate, media):
    """Review rules for the two source snapshots, not an engine specification.

    A short circuit at the first applicable rule gives each script PC one reason.
    No negative result is evidence for correct execution.
    """
    name, body = op.name, op.body
    if name in ("SCISSOR_TRIANGLELIST_SET", "SHAKELIST", "MCSHAKE", "SEPIA_COLOR"):
        return "no-semantic"
    if name in (
        "CUSTOMMOVE",
        "EVSCROLL",
        "MASK",
        "STOP",
        "PRINTF",
        "DIALOG",
        "ADDCOLOR",
        "TROPHY",
    ):
        return name
    if name in ("SCISSOR", "SEPIA") and body[0] >= 128:
        return "negative-" + name
    if name == "TASK":
        task = media["task_names"][read16(body)]
        if task == "DateEyeCatch":
            return "date-model"
        if task != "PrologueDialog":
            return "ignored-task"
    if name in ("IFN", "IFY"):
        condition = label(body)[0]
        if "@" in condition:
            return "unresolved-test"
        if not candidate and any(c in condition for c in ("[", "$")):
            return "old-expression"
    if name in ("EQU", "ADD", "SUB"):
        if not candidate:
            if body[2:4] == b"\xfe\x7f":
                return "old-immediate"
            if signed(body, 2) < 0 and not label(body[2:])[1]:
                return "old-missing-offset"
        if name == "EQU" and signed(body, 2) < 0:
            rhs = label(body[2:])[0]
            if "@" in rhs and not rhs.startswith("@math.rand("):
                return "native-assignment"
    if not candidate and name == "BGM" and len(body) == 9:
        return "old-bgm-length"
    if not candidate and name == "IMAGELOAD" and read16(body, 2) in media["mvt"]:
        return "old-mvt"
    if (
        candidate
        and name == "SE"
        and len(body) >= 5
        and read32(body, 1) in media["voice_only"]
    ):
        return "typed-se"
    return None


def write_review(inv, assets, output):
    """Apply only to the audited fixture and to the code identified in README."""
    media = {
        "task_names": inv.tasks,
        "mvt": set(assets["referenced_mvt_ids"]),
        "voice_only": set(assets["effect_ids_in_voice_only"]),
    }
    with (output / "review.tsv").open("w", encoding="utf8", newline="") as f:
        w = csv.writer(f, delimiter="\t", lineterminator="\n")
        w.writerow(["slot", "pc", "opcode", "name", "entry", "baseline", "candidate"])
        for k, o in inv.index.items():
            before = review_reason(o, False, media)
            after = review_reason(o, True, media)
            if before or after:
                w.writerow(
                    [
                        o.slot,
                        hex(o.pc),
                        o.opcode,
                        o.name,
                        int(k in inv.reach),
                        before or "",
                        after or "",
                    ]
                )


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("exe", type=Path, help="PE32+ metadata source, never loaded")
    p.add_argument("pak", type=Path, help="named multilingual script package")
    p.add_argument(
        "--root-slot", type=int, required=True, help="one-based candidate scenario slot"
    )
    p.add_argument("--out", type=Path, help="new output directory for sanitized tables")
    p.add_argument(
        "--producer",
        type=Path,
        help="optional source root for a reproducible code fingerprint",
    )
    p.add_argument(
        "--assets",
        type=Path,
        help="optional resource root, inspect disk PAK and WebM headers only",
    )
    p.add_argument(
        "--snapshot-rules",
        action="store_true",
        help="apply only the fixed source review rules documented for A0 and A1",
    )
    opts = p.parse_args()
    if opts.snapshot_rules and not opts.assets:
        p.error("--snapshot-rules requires --assets")
    if opts.assets and not opts.out:
        p.error("--assets requires --out")
    if (
        opts.out
        and opts.assets
        and opts.out.resolve().is_relative_to(opts.assets.resolve())
    ):
        p.error("write evidence outside the sample tree")
    if opts.out and opts.out.exists():
        p.error("choose an unused output path")
    if opts.producer:
        print("source fingerprint", digest_sources(opts.producer))
    symbols = mnemonics(opts.exe)
    inv = Inventory(opts.pak, symbols, opts.root_slot)
    if (opts.root_slot, 0) not in inv.index:
        p.error("requested root is not a script")
    inv.print()
    if inv.gaps:
        raise SystemExit("unresolved control-flow edges")
    if opts.out:
        emit_tables(inv, opts.out)
        if opts.assets:
            asset_counts = asset_inventory(opts.assets, inv)
            if opts.snapshot_rules:
                write_review(inv, asset_counts, opts.out)
            (opts.out / "assets.json").write_text(
                json.dumps(asset_counts, ensure_ascii=False, indent=2, sort_keys=True)
                + "\n",
                encoding="utf8",
            )


if __name__ == "__main__":
    main()
