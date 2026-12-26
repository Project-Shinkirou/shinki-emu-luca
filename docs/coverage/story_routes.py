"""Build SSA constraints for the story from instruction operands only.
No bytecode runs. Neither the native executable nor the emulator is loaded.
"""

import argparse
import ast
import csv
import hashlib
import json
import re
import time
from collections import Counter, defaultdict
from pathlib import Path

import z3 as z
from delta_inventory import load_profile, require
from static_inventory import (
    Inventory,
    edges,
    exprs,
    label,
    map_cases,
    mnemonics,
    read16,
    signed,
)
from story_inventory import assign, closure, returns, route_links

# Arcs to these optional systems are reported instead of supplying results.
SIDE = {2, 3, 278, 279, 280, 414, 415}


def string_values(op):
    b = op.body
    if read16(b, 2) != 1:
        return None
    fields = []
    i = 4
    for lang in range(3):
        end = i
        while end < len(b) and read16(b, end) != 0:
            end += 2
        fields.append(b[i:end].decode("utf-16-le"))
        i = end + 2
    require(i == len(b), "literal assignments")
    return fields


def lottery_calls(inv, live, profile):
    """Check that the shrine draw rejoins the caller independently of its value.

    Do not choose a random number or completion. Only collapse the three
    callers for routing, and still require the VM to run the whole scene.
    """
    writes = {6033, 6797, 6798, 10001, 10002, 10003, 10004}
    array = set(range(367, 398))
    draws = set()
    for key in live:
        op = inv.index[key]
        if op.slot == 256:
            require(
                op.name
                in {
                    "EQU",
                    "EQUN",
                    "ADD",
                    "SUB",
                    "MESSAGE",
                    "GOSUB",
                    "FARRETURN",
                    "IFN",
                    "IFY",
                    "GOTO",
                    "TASK",
                },
                "unexpected lottery action",
            )
            if op.name in ("EQU", "EQUN", "ADD", "SUB"):
                dest, _ = assign(op)
                if dest is None:
                    expr, tail = label(op.body[2:])
                    require(
                        op.name == "EQUN"
                        and signed(op.body) == -367
                        and expr == "#6033"
                        and signed(tail) == 1,
                        "changed lottery history",
                    )
                else:
                    require(dest in writes, "global lottery effect")
            elif op.name == "TASK":
                require(
                    inv.tasks[read16(op.body)] == profile["records"]["task"],
                    "unexpected lottery UI",
                )
            continue
        for _, text in exprs(op):
            for v in re.findall(r"#([0-9]+)", text):
                word = int(v)
                if word in writes or word in array:
                    require(
                        word == 10001
                        and op.slot == inv.root_slot
                        and text in ("(#10001==1000)", "(#10001==2000)"),
                        "lottery state feeds a route condition",
                    )
        if op.name == "FARCALL":
            links = dict(edges(op, inv.symbols))
            if links["far"][0] == 256:
                require(
                    links["far"][1] == 24 and links["resume"] in live,
                    "lottery call has no resume",
                )
                draws.add(key)
    require(
        len(draws) == 3 and {k[0] for k in draws} == {253, 254, 255},
        "unknown lottery callers",
    )
    return draws


def constrain_visits(constraints, visits):
    for entry in visits:
        target, sep, decision = entry.partition("=")
        slot, pc = target.split("+")
        key = int(slot, 0), int(pc, 0)
        if sep:
            tests = [
                z.And(live, value == int(decision, 0))
                for place, live, _, value in constraints.inputs
                if place == key
            ]
        else:
            tests = [live for node, live in constraints.tags.items() if node[0] == key]
        require(tests, f"no routing node for {target}")
        constraints.s.add(z.Or(*tests))


def uncovered_blocks(inv, live, sha, archive, folder):
    """Identify unvisited runs of records split at control transfers.

    The receipt contributes only addresses. Use the static program for
    all semantics and both source digests for provenance. Random draws
    inside the optional interlude have no guaranteed path witness.
    """
    baseline = json.loads((folder / "summary.json").read_text(encoding="utf8"))
    require(
        baseline["image"] == sha
        and baseline["package"] == hashlib.sha256(archive.read_bytes()).hexdigest(),
        "coverage source does not match the program",
    )
    missing = set()
    with (folder / "unvisited.tsv").open(encoding="utf8", newline="") as stream:
        for row in csv.DictReader(stream, delimiter="\t"):
            key = int(row["slot"]), int(row["pc"], 0)
            require(
                key in live
                and key not in missing
                and inv.index[key].name == row["opcode"],
                "invalid coverage address",
            )
            missing.add(key)
    check = baseline["instructions"]
    require(
        len(live) == check["static"] and len(live) - len(missing) == check["visited"],
        "coverage counts differ",
    )

    heads = set()
    for key in live:
        op = inv.index[key]
        for kind, child in edges(op, inv.symbols):
            if child in missing and (key not in missing or kind != "next"):
                heads.add(child)
    heads.add((inv.root_slot, 0))
    # Every block is entered at its first unvisited record. A numeric
    # weight can prioritize a longer span, never count it as observed.
    blocks = {}
    for slot, stream in inv.scripts.items():
        if slot == 256:
            continue
        run = None
        for op in stream:
            if op.key not in missing:
                run = None
                continue
            if op.key in heads or run is None:
                run = op.key
                blocks[run] = 0
            blocks[run] += 1
    return blocks


def syntax(inv, live, boundaries, profile, markers=()):
    assignments = {"EQUN", "EQU", "ADD", "SUB"}
    controls = {
        "IFN",
        "IFY",
        "GOTO",
        "GOSUB",
        "FARCALL",
        "FARRETURN",
        "RETURN",
        "TROPHY",
        "END",
        "SELECT",
    }
    read = set()
    tests = {}
    predicates = {}
    string_ids = set()
    aliases = {v: k for k, v in inv.vars.items()}
    ids = profile["startup_model"]
    # The domains of integer and
    # string symbols are represented separately.
    for key in live:
        op = inv.index[key]
        if op.name == "SELECT":
            # The first language slot owns the original choice ids. Empty
            # leading conditionals suppress a row without changing its id.
            labels = label(op.body[8:])[0].split("$d")
            require(len(labels) == inv.choices[key][2], "selector count")
            gates = []
            for text in labels:
                expr = []
                while test := re.match(r"^\[\(([^][]+?)\),\]", text):
                    expr.append(test[1])
                    read.update(int(n) for n in re.findall(r"#([0-9]+)", test[1]))
                    text = text[test.end() :]
                gates.append(expr)
            predicates[key] = gates
        for role, exp in exprs(op):
            read.update(int(n) for n in re.findall(r"#([0-9]+)", exp))
            if role == "test":
                tests[key] = exp
                string_ids.update(int(n) for n in re.findall(r"\$([0-9]+)", exp))
    read.update(ids["completion_counter"])
    read.update(
        k
        for point in profile["scenario_map"]["points"].values()
        for name in ["require", "exclude"]
        for k in point.get(name, [])
    )
    rows = {}
    for k in sorted(live):
        op = inv.index[k]
        name = op.name
        b = op.body
        if name in assignments:
            dest, rhs = assign(op)
            if dest not in read:
                continue
            rows[k] = ("write", name, dest, rhs)
        elif name in controls:
            if name in ("IFN", "IFY"):
                rows[k] = ("test", name, tests[k])
            elif name == "TROPHY":
                rows[k] = ("award", read16(b))
            elif name == "SELECT":
                rows[k] = ("choice", *inv.choices[k][::2], predicates[k])
            elif k in boundaries:
                # These three call targets all have an early return
                # when the side activity has not been entered.
                t = boundaries[k]
                body = inv.index[t]
                test = label(body.body)[0] if body.name == "IFN" else ""
                flag = aliases["島モンファイトに参加している"]
                direct = inv.index.get((t[0], body.end))
                empty = (
                    t[0] == 278
                    and test.startswith(f"(#{flag}==0")
                    and direct
                    and direct.name == "FARRETURN"
                )
                rows[k] = ("gate", t, flag if empty else None)
            else:
                rows[k] = (name,)
        elif name == "VARSTR" and read16(b) in string_ids:
            val = string_values(op)
            require(val is not None, "unknown string form")
            rows[k] = ("string", -read16(b), val[0])
        elif name == "TASK":
            tid = read16(b)
            t = inv.tasks[tid]
            if t == profile["scenario_map"]["task"]:
                rows[k] = ("map", read16(b, 2), read16(b, 6))
            elif t == "PrologueDialog":
                rows[k] = (
                    "dialog",
                    ids["prologue_result_var"],
                    [c["result"] for c in profile["prologue_dialog_model"]["options"]],
                )
            elif t in profile["prompts"]:
                p = profile["prompts"][t]
                var = p["style"].get("output") or read16(b, 2)
                rows[k] = ("dialog", var, [c["result"] for c in p["options"]])
            elif t == profile["shop"]["task"]:
                rows[k] = ("shop",)
            elif t == profile["island"]["feed"]["task"]:
                rows[k] = ("stop",)
    for site in markers:
        # Preserve the actual routing operation whenever there is one.
        rows.setdefault(site, ("marker",))
    compress = {}
    for ops in inv.scripts.values():
        dest = None
        for op in reversed(ops):
            if op.key not in live:
                dest = None
                continue
            if op.key in rows:
                dest = op.key
            require(dest is not None, "unmapped continuation")
            compress[op.key] = dest
    menus = defaultdict(list)
    for pos, _, val, kind in map_cases(inv):
        if pos in live and kind == "has-call":
            menus[pos].append(val)
    return rows, compress, menus, aliases


def cyclic_regions(arc):
    """Use intra-procedure SCCs. A patched block at the end of a stream
    can jump back to its continuation without forming a loop at all.
    """
    graph = {
        key: [point for kind, point in targets.items() if kind not in ("call", "far")]
        for key, targets in arc.items()
    }
    reverse = defaultdict(list)
    for key, targets in graph.items():
        for target in targets:
            reverse[target].append(key)
    postorder = []
    marked = set()
    for root in graph:
        stack = [(root, False)]
        while stack:
            key, done = stack.pop()
            if done:
                postorder.append(key)
            elif key not in marked:
                marked.add(key)
                stack.append((key, True))
                stack.extend((n, False) for n in graph[key])
    assigned = set()
    result = {}
    for root in reversed(postorder):
        todo = [root]
        component = []
        while todo:
            key = todo.pop()
            if key in assigned:
                continue
            assigned.add(key)
            component.append(key)
            todo.extend(reverse.get(key, ()))
        if len(component) > 1 or root in graph[root]:
            result.update(dict.fromkeys(component, root))
    return result


def graph(inv, rows, compress):
    # For a conservative witness, avoid the random shrine lottery and
    # require the exact shop total. Unsupported branches have no witnesses.
    # One vertex per static location and return-site context. Bound only
    # backward jumps. In particular no possible route needs an unlimited
    # number of cancelled menus, shop retries or stage repetitions.
    arc = {}
    for k in rows:
        v = inv.index[k]
        d = {j: compress[t] for j, t in edges(v, inv.symbols) if t in compress}
        arc[k] = d
    ranges = cyclic_regions(arc)
    root = (compress[inv.root_slot, 0], 0, ())
    todo = [root]
    after = {}
    preds = defaultdict(list)
    while todo:
        node = todo.pop()
        if node in after:
            continue
        key, iteration, stack = node
        sl, pc = key

        def local(k, mode, *, iteration=iteration, key=key, sl=sl, pc=pc):
            if k not in ranges or ranges.get(key) != ranges[k]:
                return k, 0
            count = iteration
            if mode in ("taken", "jump") and k[0] == sl and k[1] <= pc:
                count += 1
                # The supplementary script has a counter-tested sequence
                # of ten visits in S15. Do not prune its ninth back edge.
                limit = {5: 0, 6: 8, 7: 1, 15: 10, 97: 4, 141: 5, 256: 0, 281: 0}.get(
                    sl, 2
                )
                if count > limit:
                    return None
            return k, count

        op = rows[key]
        links = arc[key]
        out = {}
        if sl == 256:
            out = {}
        elif op[0] in ("gate", "draw-interlude"):
            out = (
                {"normal": (*local(links["resume"], "resume"), stack)}
                if "resume" in links
                else {}
            )
        elif op[0] in ("FARCALL", "GOSUB"):
            resume = local(links["resume"], "resume") if "resume" in links else None
            callee = links["far" if op[0] == "FARCALL" else "call"]
            out = {"normal": (callee, 0, (*stack, resume))}
        elif op[0] in ("FARRETURN", "RETURN"):
            if stack and stack[-1]:
                out = {"normal": (*stack[-1], stack[:-1])}
        elif op[0] not in ("stop", "END"):
            for kind, k in links.items():
                ref = local(k, kind)
                if ref is not None:
                    out[kind] = (*ref, stack)
        require(len(stack) <= 12, "unbounded call expansion")
        after[node] = out
        for kind, nxt in out.items():
            preds[nxt].append((node, kind))
            todo.append(nxt)
    remaining = Counter({k: len(v) for k, v in preds.items()})
    ordered = []
    todo = [root]
    while todo:
        n = todo.pop()
        ordered.append(n)
        for nxt in after[n].values():
            remaining[nxt] -= 1
            if remaining[nxt] == 0:
                todo.append(nxt)
    require(len(ordered) == len(after), "unmodelled loop")
    return ordered, after, preds, ranges


class Expressions:
    def __init__(self):
        self.strings = {"": 0}
        self.ast = {}

    def intern(self, text):
        return self.strings.setdefault(text, len(self.strings))

    def test(self, s, env):
        if s not in self.ast:
            # No side activity, inventory or related title is assumed.
            # Restrict this substitution to the three observer functions.
            norm = re.sub(
                r"@(?:エサを所持している|エサを過去に手に入れたことがある|称号を獲得したことがある)\(\d+\)",
                "0",
                s,
            )
            norm = re.sub(r"#(\d+)", r"v\1", norm)
            norm = re.sub(r"\$(\d+)", r"s\1", norm)
            norm = norm.replace("&&", " and ").replace("||", " or ")
            self.ast[s] = ast.parse(norm, mode="eval").body

        def parse(t):
            if isinstance(t, ast.Constant):
                if isinstance(t.value, str):
                    return self.intern(t.value)
                require(type(t.value) is int, "not a constant")
                return t.value
            if isinstance(t, ast.Name):
                require(re.fullmatch("[vs][0-9]+", t.id), "not a variable")
                return env.get(int(t.id[1:]) * (-1 if t.id[0] == "s" else 1), 0)
            if isinstance(t, ast.UnaryOp) and isinstance(t.op, ast.USub):
                return -parse(t.operand)
            if isinstance(t, ast.BoolOp):
                items = [truth(parse(v)) for v in t.values]
                mode = isinstance(t.op, ast.And)
                if all(isinstance(v, bool) for v in items):
                    return all(items) if mode else any(items)
                return (z.And if mode else z.Or)(*items)
            if isinstance(t, ast.Compare):
                require(len(t.ops) == 1, "composite comparison")
                op = t.ops[0]
                a, b = parse(t.left), parse(t.comparators[0])
                if isinstance(op, ast.Eq):
                    return a == b
                if isinstance(op, ast.NotEq):
                    return a != b
                if isinstance(op, ast.Lt):
                    return a < b
                if isinstance(op, ast.Gt):
                    return a > b
                if isinstance(op, ast.GtE):
                    return a >= b
                if isinstance(op, ast.LtE):
                    return a <= b
            if isinstance(t, ast.BinOp):
                a, b = parse(t.left), parse(t.right)
                if isinstance(t.op, ast.Add):
                    return a + b
                if isinstance(t.op, ast.Sub):
                    return a - b
                if isinstance(t.op, ast.Mult):
                    return a * b
            raise ValueError(ast.dump(t)[:100])

        return truth(parse(self.ast[s]))


def truth(v):
    if type(v) == bool or z.is_bool(v):
        return v
    return v != 0


class Variety:
    """Prefer unexplored branches within the same initial state and ending.

    All goals below are soft. Keep only simultaneous SAT witnesses, stop
    improving on timeout and never relax any gameplay or ending constraint.
    """

    def __init__(self, folders, sha, constraints, blocks=None):
        self.blocks = None
        self.weights = blocks or {}
        if blocks is not None:
            by_site = defaultdict(list)
            for (key, _, _), on in constraints.tags.items():
                if key in blocks:
                    by_site[key].append(on)
            self.blocks = {k: z.Or(*by_site[k]) for k in sorted(by_site)}

        self.seen = defaultdict(set)
        for folder in folders:
            plans = sorted(folder.glob("route-*.json"))
            require(plans, "no plans in coverage input")
            for path in plans:
                plan = json.loads(path.read_text(encoding="utf8"))
                require(plan["image"] == sha, "mixed editions in coverage input")
                for step in plan["actions"]:
                    self.seen[step["slot"], step["pc"]].add(step["value"])
        self.choices = defaultdict(list)
        for key, live, kind, value in constraints.inputs:
            if kind in ("choice", "map", "dialog"):
                self.choices[key].append((live, value))

    def novel_input(self, inv, menus):
        if self.blocks is not None:
            return z.Or(*self.blocks.values())
        # The same location may have several call contexts. An unseen
        # result must be issued by a context on the chosen execution.
        clauses = []
        for key, sites in sorted(self.choices.items()):
            if key in inv.choices:
                domain = range(inv.choices[key][2])
            elif key in menus:
                domain = menus[key]
            else:
                continue
            todo = sorted(set(domain) - self.seen.get(key, set()))
            if todo:
                clauses.extend(
                    z.And(on, z.Or(*(v == n for n in todo))) for on, v in sites
                )
        return z.Or(*clauses)

    def improve(self, solver, model):
        attempts, extra = 0, 0
        solver.set(timeout=12_000)

        def selected(expression):
            return z.is_true(model.eval(expression, model_completion=True))

        def include_new(terms):
            nonlocal model, attempts, extra
            # Each successful solve adds at least one new site or option
            # constraint. One request per location keeps repetition cheap.
            while terms:
                active = [key for key, v in terms.items() if selected(v)]
                if active:
                    for key in active:
                        solver.add(terms.pop(key))
                        extra += 1
                    continue
                if attempts >= 48:
                    break
                attempts += 1
                if solver.check(z.Or(*terms.values())) != z.sat:
                    break
                model = solver.model()

        if self.blocks is not None:
            # First try to fit previously unentered scenes together, then
            # include any smaller branches left along that path.
            include_new(
                {k: on for k, on in self.blocks.items() if self.weights[k] >= 32}
            )
            include_new(self.blocks.copy())
            self.last = {
                "covered_block_preferences": extra,
                "preference_queries": attempts,
            }
            return model
        include_new(
            {
                key: z.Or(*(on for on, _ in self.choices[key]))
                for key in sorted(self.choices)
                if key not in self.seen
            }
        )
        include_new(
            {
                key: z.Or(
                    *(
                        z.And(on, *[v != n for n in sorted(self.seen[key])])
                        for on, v in self.choices[key]
                    )
                )
                for key in sorted(self.choices)
                if key in self.seen
            }
        )
        self.last = {"feasible_preferences": extra, "preference_queries": attempts}
        return model

    def update(self, plan, reached):
        if self.blocks is not None:
            selected = sorted(self.blocks.keys() & set(reached))
            self.last["target_sites"] = selected
            self.last["projected_size"] = sum(self.weights[k] for k in selected)
            for k in selected:
                del self.blocks[k]
        for key, _, value in plan:
            self.seen[key].add(value)


class Constraints:
    def __init__(self, rows, menus, aliases, profile, ordered, after):
        self.s = z.Solver()
        s = self.s
        codec = Expressions()
        self.dialogs = {k: v[1] for k, v in rows.items() if v[0] == "dialog"}
        self.inputs = []
        self.visible = {}
        self.award = {}
        self.terminals = []
        self.tags = {}
        self.forbidden = []
        # Assignments at each join are conditional on the incoming arcs.
        incoming = defaultdict(list)
        incoming[ordered[0]].append((True, self.initial(profile, aliases)))
        for index, node in enumerate(ordered):
            key, _turn, _stack = node
            op = rows[key]
            incoming_states = incoming.pop(node, [])
            if not incoming_states:
                continue
            live, env = self.merge(index, incoming_states)
            self.tags[node] = live
            dest = after[node]
            guards = {}
            kind = op[0]
            if kind == "gate":
                if op[2] is not None:
                    s.add(z.Implies(live, env.get(op[2], 0) == 0))
                else:
                    self.forbidden.append(live)
                    continue
            elif kind == "stop" or key[0] == 256:
                self.forbidden.append(live)
                continue
            elif kind == "award":
                self.award[op[1]] = live
            elif kind == "END":
                self.terminals.append((key, live))
            elif kind == "write":
                _, operator, k, v = op
                require(type(v) is int, "unexpected expression assignment")
                env = env.copy()
                if operator == "ADD":
                    v = env.get(k, 0) + v
                if operator == "SUB":
                    v = env.get(k, 0) - v
                env[k] = v
                if k in self.completion:
                    env[self.total] = sum(
                        z.If(env.get(flag, 0) != 0, 1, 0) for flag in self.completion
                    )
            elif kind == "string":
                env = env.copy()
                env[op[1]] = codec.intern(op[2])
            elif kind == "shop":
                # The static shop contract must be satisfied by a real
                # quantity choice, never by assuming the loop is taken.
                m = profile["shop"]
                found = next((i for i, v in enumerate(m["prices"]) if v == 100), None)
                require(
                    found is not None and m["limit"] == 300, "unsupported shop layout"
                )
                env = env.copy()
                env[m["quantity_base"] + found] = 3
                env[m["total_variable"]] = 300
                self.inputs.append((key, live, "shop", found))
            elif kind in ("choice", "map", "dialog"):
                env = env.copy()
                value = z.Int("input_" + str(index))
                if kind == "map":
                    points = profile["scenario_map"]["points"]
                    allowed = [
                        n for n in menus[key] if not points[str(n)].get("require")
                    ]
                    # Do not choose a game-only activity or a forced transfer.
                    s.add(z.Or(*[value == v for v in allowed]))
                elif kind == "choice":
                    s.add(value >= 0, value < op[2])
                    flags = [
                        z.And(*(codec.test(expression, env) for expression in group))
                        if group
                        else z.BoolVal(True)
                        for group in op[3]
                    ]
                    for i, flag in enumerate(flags):
                        if op[3][i]:
                            s.add(z.Implies(z.And(live, value == i), flag))
                    self.visible[value.get_id()] = flags
                else:
                    s.add(z.Or(*[value == v for v in op[2]]))
                env[op[1]] = value
                self.inputs.append((key, live, kind, value))
            elif kind == "test":
                v = codec.test(op[2], env)
                pos = "taken" if op[1] == "IFY" else "fall"
                no = "fall" if op[1] == "IFY" else "taken"
                guards = {pos: v, no: (not v if type(v) == bool else z.Not(v))}
                for k, expression in guards.items():
                    if k not in dest:
                        self.forbidden.append(z.And(live, expression))
            for k, nxt in dest.items():
                test = guards.get(k, True)
                if test is False:
                    continue
                if test is True:
                    reachable = live
                elif live is True:
                    reachable = test
                else:
                    reachable = z.And(live, test)
                incoming[nxt].append((reachable, env))
        s.add(z.Not(z.Or(*self.forbidden)))
        s.add(z.Or(*(expr for _, expr in self.terminals)))

    def merge(self, index, items):
        if len(items) == 1:
            return items[0]
        s = self.s
        active = z.Bool("reach_" + str(index))
        s.add(active == z.Or(*[x for x, _ in items]))
        out = {}
        keys = set().union(*(e.keys() for v, e in items))
        for k in keys:
            values = [e.get(k, 0) for _, e in items]
            if all(v is values[0] for v in values):
                out[k] = values[0]
                continue
            value = z.Int(f"p{index}_{k}")
            for (flag, _), v in zip(items, values):
                s.add(z.Implies(flag, value == v))
            out[k] = value
        return active, out

    def initial(self, profile, aliases):
        conf = profile["startup_model"]
        self.total, *self.completion = conf["completion_counter"]
        self.entry = profile["title_assets"]["pages"]["variable"]
        self.flags = {
            k
            for k in aliases.values()
            if 12001 <= k <= 14003
            and (
                k in self.completion
                or k < 12020
                or k >= 12573
                or k in (12513, 12514, 12515)
            )
        }
        self.initials = {
            k: z.Int("initial_" + str(k)) for k in sorted(self.flags | {self.entry})
        }
        self.skip = conf["prologue_result_var"]
        self.voice = conf["live_voice"]
        first = self.initials.copy()
        first[self.voice] = 1
        first[self.total] = sum(
            z.If(first[flag] != 0, 1, 0) for flag in self.completion
        )
        return first

    def select(self, initial, goal, skip=None, stop=None, variety=None):
        s = self.s
        s.push()
        s.add(*[self.initials[k] == initial.get(k, 0) for k in self.initials])
        if skip is not None:
            s.add(
                *[
                    z.Implies(on, v == skip)
                    for k, on, kind, v in self.inputs
                    if kind == "dialog" and self.dialogs.get(k) == self.skip
                ]
            )
        if stop is None and goal is not None:
            s.add(self.award[goal])
        elif stop is not None:
            s.add(z.Not(z.Or(*self.award.values())))
            s.add(z.Or(*(flag for loc, flag in self.terminals if loc == stop)))
        status = s.check()
        if status != z.sat:
            s.pop()
            return str(status), []
        m = s.model()
        if variety is not None:
            m = variety.improve(s, m)
        (terminal,) = {
            loc
            for loc, guard in self.terminals
            if guard is True or z.is_true(m.eval(guard))
        }
        self.terminal = terminal
        reached_awards = [
            n
            for n, guard in self.award.items()
            if guard is True or z.is_true(m.eval(guard))
        ]
        require(len(reached_awards) <= 1, "more than one award")
        self.result = reached_awards[0] if reached_awards else 0
        self.reached = sorted(
            {
                node[0]
                for node, e in self.tags.items()
                if e is True or z.is_true(m.eval(e))
            }
        )
        self.visible_plan = [
            [
                i
                for i, e in enumerate(self.visible[v.get_id()])
                if z.is_true(m.eval(e, model_completion=True))
            ]
            for _, on, kind, v in self.inputs
            if kind == "choice" and (on is True or z.is_true(m.eval(on)))
        ]
        result = [
            (
                k,
                kind,
                v if type(v) == int else m.eval(v, model_completion=True).as_long(),
            )
            for k, on, kind, v in self.inputs
            if on is True or z.is_true(m.eval(on))
        ]
        s.pop()
        return str(status), result


def plan_routes(
    exe,
    archive,
    out,
    goals,
    early=False,
    extend=(),
    revisit=False,
    shrine=False,
    visits=(),
    discover=0,
    uncovered=None,
):
    project = Path(__file__).resolve().parents[2]
    sha = hashlib.sha256(exe.read_bytes()).hexdigest()
    profile = load_profile(project, sha)
    inv = Inventory(archive, mnemonics(exe), 6)
    scope, calls = closure(inv, SIDE)
    live = returns(inv, scope, calls)
    blocks = None
    if uncovered:
        require(discover, "uncovered blocks require --discover")
        blocks = uncovered_blocks(inv, live, sha, archive, uncovered)
    rows, compress, menus, aliases = syntax(inv, live, calls, profile, blocks or ())
    if shrine:
        for location in lottery_calls(inv, live, profile):
            rows[location] = ("draw-interlude",)
    results = {}
    layout = profile["title_assets"]["pages"]
    route_order = [7, 1, 2, 4, 5, 6, 8, 3, 9, 10]
    out.mkdir(exist_ok=False, parents=True)
    limits = goals or set(route_order)
    stamp = time.time()

    def info(*values):
        print(round(time.time() - stamp, 2), *values, flush=True)

    ordered, after, _, _ = graph(inv, rows, compress)
    info("graph", len(ordered))
    c = Constraints(rows, menus, aliases, profile, ordered, after)
    constrain_visits(c, visits)
    info("bounds", len(c.s.assertions()), len(c.award))
    variety = Variety(extend, sha, c, blocks) if extend or uncovered else None
    links = route_links(inv, live, profile)
    catalog = {q[0]: q[2] for q in links}
    award_at = {q[0]: int(q[1], 0) for q in links}
    prior = {}
    levels = [0, 0, 0, 0, 0, 1, 2, 3, 4, 4, 4]
    # Keep the two source-level exits that share a closing scene distinct.
    ordinary = set()
    reachable = {ordered[0]}
    for node in ordered:
        if node not in reachable:
            continue
        op = rows[node[0]]
        if op[0] == "END":
            ordinary.add(node[0])
        elif op[0] != "award":
            reachable.update(after[node].values())
    non_award = sorted(ordinary)
    if early:
        require(not goals and len(non_award) == 4, "non-award ending layout changed")
        limits = {f"early-{i + 1}" for i in range(len(non_award))}
        cases = [(0, f"early-{i + 1}", 0, loc) for i, loc in enumerate(non_award)]
    else:
        cases = [(i, goal, goal, None) for i, goal in enumerate(route_order)]
    saturated = {}
    if discover:
        require(
            revisit
            and (extend or uncovered)
            and not early
            and not goals
            and 1 <= discover <= 128,
            "discovery requires previous plans and an unlocked replay menu",
        )
        # Probe the three script entry arguments. The model must still produce
        # one complete route and preserve the existing award set.
        cases = [
            (len(route_order), f"more-{i + 1}-{mode}", mode, None)
            for i in range(discover)
            for mode in [1, 9, 10]
        ]
        limits = {v[1] for v in cases}
    for index, key, goal, stop in cases:
        if discover and (goal in saturated or len(results) >= discover):
            continue
        if revisit:
            index = len(route_order)
        prior[c.entry] = 0 if goal < 9 else (1 if goal == 9 else 2)
        prior[aliases["RBリスタートボタンレベル"]] = levels[index]
        prior[aliases["プロローグを見た"]] = int(index > 0)
        prior[aliases["初回起動"]] = int(index > 0)
        for code in route_order[:index]:
            prior[catalog[code]] = 1
        for n, j in [(2, 12010), (4, 12011), (6, 12012), (7, 12013)]:
            prior[j] = int(sum(prior.get(a, 0) for a in c.completion) >= n)
        if key not in limits:
            continue
        row = next(
            r["row"]
            for r in layout["rules"]
            if (not "equals" in r or prior.get(r["equals"][0], 0) == r["equals"][1])
            and sum(prior.get(f, 0) for f in c.completion) >= r.get("minimum", 0)
        )
        wanted = next(
            j
            for j, r in enumerate(layout["rows"][row])
            if (r == "Start" and goal < 9) or layout["entry"].get(r) == prior[c.entry]
        )
        c.s.set(timeout=90000)
        info("request", key, row, len(layout["rows"][row]))
        if discover:
            c.s.push()
            c.s.add(variety.novel_input(inv, menus))
            status, plan = c.select(prior, None, variety=variety)
            c.s.pop()
            if status != "sat":
                saturated[goal] = status
                info("replay entry", prior[c.entry], status)
                continue
            goal = c.result
        else:
            status, plan = c.select(
                prior, goal, 1 if not extend else None, stop, variety
            )
            if status == "unknown":
                c.s.set(timeout=240000)
                status, plan = c.select(prior, goal, stop=stop, variety=variety)
            elif status != "sat" and not extend:
                status, plan = c.select(prior, goal, stop=stop)
        info(key, status, len(plan), [v for k, t, v in plan if t == "map"])
        results[key] = {"status": status, "title_row": row, "actions": len(plan)}
        if status != "sat":
            continue
        if variety is not None:
            variety.update(plan, c.reached)
            results[key].update(variety.last)
        visible_choices = iter(c.visible_plan)
        ordered_actions = []
        for k, t, v in plan:
            action = {"slot": k[0], "pc": k[1], "input": t, "value": v}
            if t == "map":
                available = [
                    n
                    for n in menus[k]
                    if not profile["scenario_map"]["points"][str(n)].get("require")
                ]
                action.update(
                    allowed=available,
                    number=rows[k][2],
                    keys=["ArrowRight"] * available.index(v) + ["Enter"],
                )
            if t == "dialog":
                p = profile["prompts"].get(
                    inv.tasks[read16(inv.index[k].body)],
                    profile["prologue_dialog_model"],
                )
                idx = rows[k][2].index(v)
                action["keys"] = ["ArrowRight"] * (
                    (idx - p["style"]["initial"]) % len(p["options"])
                ) + ["Enter"]
            if t == "choice":
                available = next(visible_choices)
                require(v in available, "selected a hidden row")
                action.update(
                    allowed=available, choices=len(available), focus=available.index(v)
                )
                action["keys"] = ["ArrowDown"] * available.index(v) + ["Enter"]
            if t == "shop":
                action["keys"] = (
                    ["ArrowDown"] * v
                    + ["ArrowRight"] * 3
                    + ["ArrowDown"] * (9 - v)
                    + ["Enter", "Enter"]
                )
            ordered_actions.append(action)
        results[key].update(
            award=goal,
            choices=sum(t == "choice" for _, t, _ in plan),
            maps=sum(t == "map" for _, t, _ in plan),
            static_sites=len(c.reached),
            terminal=c.terminal,
        )
        payload = {
            "image": sha,
            "movies": sorted(k for k in live if inv.index[k].name == "MOVIE"),
            "goal": goal,
            "terminal": c.terminal,
            "title_index": wanted,
            "title_items": len(layout["rows"][row]),
            "title_row": row,
            "prior_trophies": route_order[:index],
            "revisit": revisit,
            "award_location": [inv.root_slot, award_at[goal]] if goal else None,
            "shrine_interlude": shrine,
            "target_sites": results[key].get("target_sites", []),
            "actions": ordered_actions,
        }
        (out / f"route-{key}.json").write_text(
            json.dumps(payload, indent=1, ensure_ascii=False), encoding="utf8"
        )
    (out / "summary.json").write_text(
        json.dumps(
            {
                "image": sha,
                "z3": z.get_version_string(),
                "scope": "bounded structural witnesses",
                "goals": results,
                "discovery": {"limit": discover, "stopped": saturated},
                "structural_choices_without_model_context": sorted(
                    set(inv.choices).intersection(live)
                    - {k for k, _, kind, _ in c.inputs if kind == "choice"}
                ),
            },
            indent=2,
        )
        + "\n",
        encoding="utf8",
    )
    require(
        (discover or set(results) == limits)
        and all(v["status"] == "sat" for v in results.values()),
        "missing witness",
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ["exe", "pak", "out"]:
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument(
        "--goal",
        action="append",
        type=int,
        choices=range(1, 11),
        help="Limit output to selected goals.",
    )
    parser.add_argument(
        "--early",
        action="store_true",
        help="Solve non-award returns from a clean start.",
    )
    parser.add_argument(
        "--extend",
        action="append",
        type=Path,
        default=[],
        help="Prefer other actions and branches than the plans in a previous output directory.",
    )
    parser.add_argument(
        "--after-pocket",
        action="store_true",
        help="Use the regular replay menu after all ten awards have been earned.",
    )
    parser.add_argument(
        "--shrine",
        action="store_true",
        help="Allow the self-contained fortune draw, without specifying its result.",
    )
    parser.add_argument(
        "--visit",
        action="append",
        default=[],
        metavar="SLOT+OFFSET[=VALUE]",
        help="Require a routing site, optionally with a particular player choice.",
    )
    parser.add_argument(
        "--discover",
        type=int,
        default=0,
        metavar="LIMIT",
        help="Seek additional complete replays until no new options remain or LIMIT is reached.",
    )
    parser.add_argument(
        "--uncovered",
        type=Path,
        help="Prefer unvisited blocks from an earlier story_results directory over input diversity.",
    )
    opts = parser.parse_args()
    plan_routes(
        opts.exe,
        opts.pak,
        opts.out,
        set(opts.goal or ()),
        opts.early,
        opts.extend,
        opts.after_pocket,
        opts.shrine,
        opts.visit,
        opts.discover,
        opts.uncovered,
    )
