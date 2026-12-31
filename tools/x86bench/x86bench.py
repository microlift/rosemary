#!/usr/bin/env python3
"""Benchmark Rosemary's x86-64 emulation against Rosetta 2 (and native code).

    tools/x86bench/x86bench.py build
    tools/x86bench/x86bench.py list
    tools/x86bench/x86bench.py run   [-e ENGINE]... [-k GLOB]... [-g GROUP]... [-o out.json]
    tools/x86bench/x86bench.py real  [-e ENGINE]... [-k GLOB]... [-o out.json]
    tools/x86bench/x86bench.py report results.json [--baseline ENGINE]
    tools/x86bench/x86bench.py compare old.json new.json [--engine NAME | --engines OLD:NEW]
    tools/x86bench/x86bench.py codegen [--fex DIR] [--rosetta] [-k GLOB]... [-o out.json]

See README.md beside this file. Engines are `rosetta`, `native`, `rosemary`,
`rosemary-final`, `rosemary-aot`, `rosemary-arm64` and `rosemary-arm64-final`,
or a variant of one:

    -e NAME=BASE[,VAR=VALUE...][,rosemary=PATH]

for example `-e notso=rosemary-final,ROSEMARY_TSO=0` or
`-e old=rosemary,rosemary=/tmp/old/target/release/rosemary`.

Only the standard library is used; run with `python3 -I`.
"""
import argparse
import concurrent.futures
import datetime
import fnmatch
import hashlib
import importlib.util
import json
import math
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
SRC = os.path.join(HERE, "src")
BUILD = os.environ.get("X86BENCH_BUILD", os.path.join(REPO, "target", "x86bench"))
BIN_X86 = os.path.join(BUILD, "x86bench")
BIN_ARM = os.path.join(BUILD, "x86bench-arm64")
DEFAULT_ROSEMARY = os.path.join(REPO, "target", "release", "rosemary")

# Every Rosemary engine starts from these: no AOT cache (unless the engine is about
# AOT) and no background `rosemary aot` competing for the CPU.
ROSEMARY_BASE_ENV = {"ROSEMARY_AOT_CACHE": "0", "ROSEMARY_AOT_BACKGROUND": "0"}
BASE_ENGINES = {
    "rosetta": {"kind": "rosetta", "env": {}},
    "native": {"kind": "native", "env": {}},
    "rosemary": {"kind": "rosemary", "env": dict(ROSEMARY_BASE_ENV)},
    "rosemary-final": {"kind": "rosemary", "env": dict(ROSEMARY_BASE_ENV, ROSEMARY_NO_JIT_TIERS="1")},
    "rosemary-aot": {"kind": "rosemary-aot", "env": {"ROSEMARY_AOT_BACKGROUND": "0"}},
    # The arm64 build of the kernels, emulated. Compare with `native`.
    "rosemary-arm64": {"kind": "rosemary-arm64", "env": dict(ROSEMARY_BASE_ENV)},
    "rosemary-arm64-final": {"kind": "rosemary-arm64", "env": dict(ROSEMARY_BASE_ENV, ROSEMARY_NO_JIT_TIERS="1")},
}
# Variables that change what a run measures; any set in the caller's environment
# is reported, since it silently applies to every Rosemary engine.
LEAKY_PREFIXES = ("ROSEMARY_", "DYLD_")


# ----------------------------------------------------------------------------- engines

class Engine:
    def __init__(self, name, base, env, rosemary):
        self.name, self.base = name, base
        self.kind = BASE_ENGINES[base]["kind"]
        self.env = dict(BASE_ENGINES[base]["env"])
        self.env.update(env)
        self.rosemary = rosemary
        if self.kind == "rosemary-aot":
            self.env["ROSEMARY_AOT_CACHE"] = os.path.join(BUILD, "aot-cache", name)

    def describe(self):
        d = {"base": self.base, "env": self.env}
        if self.kind.startswith("rosemary"):
            d["rosemary"] = self.rosemary
            d["rosemary_rev"] = git_rev(os.path.dirname(self.rosemary))
        return d

    def command(self, argv, x86_binary):
        """The command that runs `argv` (argv[0] an x86-64 or universal binary)."""
        if self.kind == "rosetta":
            return ["arch", "-x86_64"] + argv
        if self.kind == "native":
            if x86_binary == BIN_X86:
                return [BIN_ARM] + argv[1:]
            return ["arch", "-arm64e"] + argv if is_universal(argv[0]) else None
        if self.kind == "rosemary-arm64":
            if x86_binary == BIN_X86:
                argv = [BIN_ARM] + argv[1:]
            elif not is_universal(argv[0]):
                return None
            return [self.rosemary, "run", "--emulated=arm64"] + argv
        return [self.rosemary, "run", "--emulated"] + argv

    def arch(self):
        return "arm64" if self.kind in ("native", "rosemary-arm64") else "x86_64"

    def environ(self):
        e = dict(os.environ)
        e.update(self.env)
        return e

    def prepare(self, binaries):
        if self.kind != "rosemary-aot":
            return
        for b in binaries:
            print(f"[{self.name}] building the AOT cache for {b}", file=sys.stderr)
            subprocess.run([self.rosemary, "aot", "--no-progress", b], env=self.environ(), check=True,
                           stdout=subprocess.DEVNULL)


def parse_engine(spec, rosemary):
    name, _, rest = spec.partition("=")
    if not rest:
        if name not in BASE_ENGINES:
            sys.exit(f"unknown engine {name!r}; known: {', '.join(BASE_ENGINES)}")
        return Engine(name, name, {}, rosemary)
    parts = rest.split(",")
    base, env, path = parts[0], {}, rosemary
    if base not in BASE_ENGINES:
        sys.exit(f"engine {name!r}: unknown base {base!r}")
    for p in parts[1:]:
        k, _, v = p.partition("=")
        if k == "rosemary":
            path = os.path.abspath(v)
        else:
            env[k] = v
    return Engine(name, base, env, path)


def is_universal(path):
    out = subprocess.run(["lipo", "-archs", path], capture_output=True, text=True).stdout.split()
    return any(a.startswith("arm64") for a in out)


# ----------------------------------------------------------------------------- metadata

def git_rev(path):
    try:
        top = subprocess.run(["git", "-C", path, "rev-parse", "--show-toplevel"], capture_output=True, text=True,
                             check=True).stdout.strip()
        rev = subprocess.run(["git", "-C", top, "rev-parse", "--short=12", "HEAD"], capture_output=True, text=True,
                             check=True).stdout.strip()
        dirty = subprocess.run(["git", "-C", top, "status", "--porcelain", "--untracked-files=no"],
                               capture_output=True, text=True).stdout.strip()
        return rev + ("-dirty" if dirty else "")
    except (subprocess.CalledProcessError, FileNotFoundError):
        return None


def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def sysctl(name):
    return subprocess.run(["sysctl", "-n", name], capture_output=True, text=True).stdout.strip()


def machine_info():
    info = {
        "cpu": sysctl("machdep.cpu.brand_string"),
        "cores": sysctl("hw.ncpu"),
        "perf_cores": sysctl("hw.perflevel0.physicalcpu"),
        "macos": platform.mac_ver()[0],
        "build": subprocess.run(["sw_vers", "-buildVersion"], capture_output=True, text=True).stdout.strip(),
        "low_power_mode": subprocess.run(["pmset", "-g"], capture_output=True, text=True).stdout.count(
            "lowpowermode         1") > 0,
        "on_battery": "Battery Power" in subprocess.run(["pmset", "-g", "batt"], capture_output=True,
                                                         text=True).stdout,
        "load_average": os.getloadavg(),
    }
    leaky = {k: v for k, v in os.environ.items() if k.startswith(LEAKY_PREFIXES)}
    if leaky:
        info["inherited_env"] = leaky
    return info


def warn_about_machine(info):
    if info["low_power_mode"]:
        print("warning: Low Power Mode is on; timings will be slow and noisy", file=sys.stderr)
    if info["on_battery"]:
        print("warning: running on battery; plug in for stable clocks", file=sys.stderr)
    if info["load_average"][0] > 2:
        print(f"warning: load average {info['load_average'][0]:.1f}; close other work", file=sys.stderr)
    if info.get("inherited_env"):
        print(f"warning: inherited {sorted(info['inherited_env'])} applies to every engine", file=sys.stderr)


# ----------------------------------------------------------------------------- build

COLD_FUNCTIONS = 2000


def write_cold_source(path):
    """A deterministic program of many small distinct functions, each run once per
    pass: first-pass time is translation cost, later passes steady state."""
    lines = ['#include "harness.h"', "typedef uint64_t (*cold_fn)(uint64_t);"]
    for i in range(COLD_FUNCTIONS):
        k1, sh, add = (i * 2654435761) & 0xFFFFFFFF | 1, i % 31 + 1, (i * 40503) & 0xFFFF
        lines.append(
            f"NOINLINE static uint64_t cold_{i}(uint64_t x) {{\n"
            f"    static const uint16_t t[8] = {{{', '.join(str((i * 7 + j * 13) & 0xFFFF) for j in range(8))}}};\n"
            f"    switch ((x + {i}) & 3) {{\n"
            f"    case 0: x = x * {k1}u + {add}; break;\n"
            f"    case 1: x ^= x >> {sh}; break;\n"
            f"    case 2: x += t[x & 7]; break;\n"
            f"    default: x = (x << 3) - {i}; break;\n    }}\n"
            f"    for (int j = 0; j < {i % 5 + 1}; j++) x = x * 0x9e37u + (uint64_t)j;\n"
            f"    return x ^ {i}u;\n}}")
    lines.append("static cold_fn const cold_table[%d] = {%s};" % (
        COLD_FUNCTIONS, ", ".join(f"cold_{i}" for i in range(COLD_FUNCTIONS))))
    lines.append(
        f'KERNEL(cold_code, "startup", 1, 0, "{COLD_FUNCTIONS} distinct functions, each called once per pass '
        '(cold_ns = translation)") {\n'
        "    uint64_t a = 1;\n"
        "    for (uint64_t p = 0; p < n; p++)\n"
        f"        for (int i = 0; i < {COLD_FUNCTIONS}; i++) a = cold_table[i](a);\n"
        "    return a;\n}")
    text = "\n".join(lines) + "\n"
    if not os.path.exists(path) or open(path).read() != text:
        with open(path, "w") as f:
            f.write(text)


def compiler():
    cc = os.environ.get("CC", "cc")
    version = subprocess.run([cc, "--version"], capture_output=True, text=True).stdout.splitlines()[0]
    return cc, version


def build(quiet=False):
    os.makedirs(BUILD, exist_ok=True)
    cold = os.path.join(BUILD, "cold.c")
    write_cold_source(cold)
    cc, _ = compiler()
    sources = sorted(os.path.join(SRC, f) for f in os.listdir(SRC) if f.endswith((".c", ".cpp"))) + [cold]
    stamp = os.path.join(BUILD, "stamp")
    newest = max(os.path.getmtime(p) for p in sources + [os.path.join(SRC, "harness.h"), __file__])
    if os.path.exists(BIN_X86) and os.path.exists(BIN_ARM) and os.path.exists(stamp) \
            and os.path.getmtime(stamp) >= newest:
        return
    for arch, out in (("x86_64", BIN_X86), ("arm64", BIN_ARM)):
        objs = []
        for s in sources:
            obj = os.path.join(BUILD, f"{arch}-{os.path.basename(s)}.o")
            lang = ["-std=c++17", "-fexceptions"] if s.endswith(".cpp") else ["-std=gnu17"]
            # No FMA contraction: arm64 would fuse a*b+c where x86-64 without FMA
            # cannot, and the native checksums would no longer match.
            cmd = [cc, "-arch", arch, "-O2", "-ffp-contract=off", "-I", SRC, "-Wall", "-Wno-unused-function", "-mmacosx-version-min=11.0",
                   "-c", s, "-o", obj] + lang
            if not quiet:
                print(" ".join(cmd), file=sys.stderr)
            subprocess.run(cmd, check=True)
            objs.append(obj)
        # No identical-code folding: kernels must keep distinct functions.
        subprocess.run([cc, "-arch", arch, "-mmacosx-version-min=11.0", "-o", out] + objs +
                       ["-lc++", "-lobjc", "-Wl,-no_deduplicate"], check=True)
    open(stamp, "w").close()


def list_kernels():
    """Kernels of both builds. `arches` says which: x86-only ones use x86 assembly
    or intrinsics, and the `hostcost` group is AArch64 assembly for `native`."""
    kernels = {}
    for arch, binary in (("x86_64", BIN_X86), ("arm64", BIN_ARM)):
        out = subprocess.run([binary, "list"], capture_output=True, text=True, check=True).stdout
        for line in out.splitlines():
            name, group, n, features, what = line.split("\t")
            k = kernels.setdefault(name, {"name": name, "group": group, "n": int(n), "features": features,
                                          "what": what, "arches": []})
            k["arches"].append(arch)
    kernels = list(kernels.values())
    order = ["calls", "dispatch", "flags", "memory", "strings", "sync", "integer", "fp", "x87", "simd", "crypto",
             "runtime", "jit", "startup", "hostcost"]
    kernels.sort(key=lambda k: (order.index(k["group"]) if k["group"] in order else 99, k["name"]))
    return kernels


def select(items, globs, groups):
    out = []
    for it in items:
        if groups and it["group"] not in groups:
            continue
        if globs and not any(fnmatch.fnmatch(it["name"], g) for g in globs):
            continue
        out.append(it)
    return out


# ----------------------------------------------------------------------------- running

RESULT = re.compile(r"^(RESULT|UNSTABLE) (\S+) (.*)$", re.M)
SKIP = re.compile(r"^SKIP (\S+) (.*)$", re.M)


def run_kernel(engine, kernel, scale, reps, timeout):
    cmd = engine.command([BIN_X86, "run", kernel["name"], str(scale), str(reps)], BIN_X86)
    t0 = time.perf_counter()
    try:
        p = subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=timeout, env=engine.environ())
    except subprocess.TimeoutExpired:
        return {"status": "timeout", "wall_ms": timeout * 1000}
    wall = (time.perf_counter() - t0) * 1000
    m = RESULT.search(p.stdout)
    if m:
        fields = dict(f.split("=", 1) for f in m.group(3).split())
        r = {"status": "ok" if m.group(1) == "RESULT" else "unstable", "wall_ms": wall, "sum": fields["sum"],
             "n": int(fields["n"])}
        for k in ("cold_ns", "median_ns", "min_ns", "max_ns"):
            r[k] = int(fields[k])
        return r
    s = SKIP.search(p.stdout)
    if s:
        return {"status": "skip", "reason": s.group(2)}
    tail = (p.stderr.strip().splitlines() or [""])[-1][:200]
    return {"status": "fail", "exit": p.returncode, "wall_ms": wall, "reason": tail}


def summarize(samples):
    """Fold the per-process results of one kernel on one engine into one row."""
    ok = [s for s in samples if s["status"] in ("ok", "unstable")]
    if not ok:
        first = samples[0]
        return {k: v for k, v in first.items() if k in ("status", "reason", "exit")}
    meds = [s["median_ns"] for s in ok]
    sums = sorted({s["sum"] for s in ok})
    row = {
        "status": "ok" if all(s["status"] == "ok" for s in ok) and len(sums) == 1 else "unstable",
        "median_ns": statistics.median(meds),
        "min_ns": min(s["min_ns"] for s in ok),
        "cold_ns": statistics.median(s["cold_ns"] for s in ok),
        "wall_ms": statistics.median(s["wall_ms"] for s in ok),
        # Spread of the per-process medians: run-to-run noise, the yardstick for
        # deciding whether a difference is real.
        "spread": (max(meds) - min(meds)) / statistics.median(meds) if statistics.median(meds) else 0,
        "runs": len(ok),
        "sums": sums,
    }
    if len(ok) < len(samples):
        row["failed_runs"] = len(samples) - len(ok)
    return row


def check_sums(results, engines):
    """Every engine must compute what the reference engine computes."""
    ref = next((e.name for e in engines if e.kind == "rosetta"), engines[0].name)
    for name, per in results.items():
        want = per.get(ref, {}).get("sums")
        for e in engines:
            row = per.get(e.name, {})
            if "sums" in row and want and row["sums"] != want:
                row["status"] = "mismatch"
                row["expected"] = want
    return ref


def cmd_run(args):
    build(quiet=True)
    engines = [parse_engine(e, args.rosemary) for e in (args.engine or ["rosetta", "rosemary"])]
    kernels = select(list_kernels(), args.kernel, args.group)
    if not kernels:
        sys.exit("no kernel matches")
    info = machine_info()
    warn_about_machine(info)
    for e in engines:
        e.prepare([BIN_X86])
        # Rosetta translates a binary it has not seen on its first launch.
        subprocess.run(e.command([BIN_X86, "run", "noop"], BIN_X86), stdin=subprocess.DEVNULL,
                       capture_output=True, env=e.environ())
    raw = {k["name"]: {e.name: [] for e in engines} for k in kernels}
    total = sum(e.arch() in k["arches"] for k in kernels for e in engines) \
        * args.runs
    done = 0
    for r in range(args.runs):
        for k in kernels:
            # Rotate the engine order each run, so slow drift (thermal, background
            # work) does not always favour the same engine.
            order = engines[r % len(engines):] + engines[:r % len(engines)]
            for e in order:
                if e.arch() not in k["arches"]:
                    continue
                res = run_kernel(e, k, args.scale, args.reps, args.timeout)
                raw[k["name"]][e.name].append(res)
                done += 1
                if not args.quiet:
                    t = f"{res['median_ns'] / 1e6:9.2f} ms" if "median_ns" in res else res["status"]
                    print(f"[{done}/{total}] run {r + 1} {k['name']:<24} {e.name:<16} {t}", file=sys.stderr)
    results = {}
    for k in kernels:
        results[k["name"]] = {name: summarize(s) for name, s in raw[k["name"]].items() if s}
    ref = check_sums(results, engines)
    doc = {
        "kind": "kernels",
        "date": datetime.datetime.now().isoformat(timespec="seconds"),
        "machine": info,
        "compiler": compiler()[1],
        "binary_sha256": sha256(BIN_X86),
        "repo_rev": git_rev(REPO),
        "settings": {"runs": args.runs, "reps": args.reps, "scale": args.scale},
        "engines": {e.name: e.describe() for e in engines},
        "reference": ref,
        "kernels": {k["name"]: k for k in kernels},
        "results": results,
    }
    write_output(doc, args.output)
    print(report(doc, args.baseline or ref))


def write_output(doc, path):
    if not path:
        stamp = datetime.datetime.now().strftime("%Y%m%d-%H%M%S")
        os.makedirs(os.path.join(BUILD, "results"), exist_ok=True)
        path = os.path.join(BUILD, "results", f"{doc['kind']}-{stamp}.json")
    with open(path, "w") as f:
        json.dump(doc, f, indent=1)
    print(f"wrote {path}", file=sys.stderr)


# ----------------------------------------------------------------------------- reports

def fmt_ms(ns):
    ms = ns / 1e6
    return f"{ms:.1f}" if ms >= 10 else f"{ms:.2f}"


def geomean(values):
    values = [v for v in values if v > 0]
    return math.exp(sum(math.log(v) for v in values) / len(values)) if values else float("nan")


def cell(row, field="median_ns"):
    st = row.get("status", "missing")
    if st in ("ok", "unstable", "mismatch") and field in row:
        v = fmt_ms(row[field]) if field.endswith("_ns") else f"{row[field]:.0f}"
        mark = {"ok": "", "unstable": " (unstable)", "mismatch": " **WRONG**"}[st]
        return v + mark
    return {"skip": "skip", "fail": "FAIL", "timeout": "TIMEOUT", "missing": "-"}.get(st, st)


def report(doc, baseline):
    engines = list(doc["engines"])
    others = [e for e in engines if e != baseline]
    field = "median_ns" if doc["kind"] == "kernels" else "wall_ns"
    lines = [f"# x86bench: {doc['kind']} ({doc['date']})", "",
             f"Machine: {doc['machine']['cpu']}, macOS {doc['machine']['macos']} ({doc['machine']['build']}). "
             f"Rosemary {doc.get('repo_rev')}. Baseline: `{baseline}`. "
             "Times are medians of per-process medians, in ms; ratios are engine / baseline (lower is better).",
             ""]
    head = ["kernel"] + [f"{e} ms" for e in engines] + [f"{e} / {baseline}" for e in others] + ["spread"]
    if doc["kind"] == "kernels":
        head.insert(len(engines) + 1, f"cold {' / '.join(engines)}")
    groups = {}
    for name, per in doc["results"].items():
        groups.setdefault(doc["kernels"][name]["group"] if name in doc.get("kernels", {}) else "real", []).append(name)
    ratios_all = {e: [] for e in others}
    for group, names in groups.items():
        lines += [f"## {group}", "", "| " + " | ".join(head) + " |", "|" + "---|" * len(head)]
        ratios = {e: [] for e in others}
        for name in names:
            per = doc["results"][name]
            row = [f"`{name}`"] + [cell(per.get(e, {}), field) for e in engines]
            if doc["kind"] == "kernels":
                row.append(" / ".join(cell(per.get(e, {}), "cold_ns") for e in engines))
            base = per.get(baseline, {})
            for e in others:
                r = per.get(e, {})
                if base.get("status") in ("ok", "unstable") and r.get("status") in ("ok", "unstable") \
                        and field in r and base.get(field):
                    ratio = r[field] / base[field]
                    ratios[e].append(ratio)
                    ratios_all[e].append(ratio)
                    row.append(f"{ratio:.2f}x")
                else:
                    row.append("-")
            row.append(" / ".join(f"{per[e]['spread'] * 100:.0f}%" for e in engines if "spread" in per.get(e, {})))
            lines.append("| " + " | ".join(row) + " |")
        if any(ratios.values()):
            lines.append("| **geomean** | " + " | ".join("" for _ in range(len(head) - 2 - len(others))) + " | " +
                         " | ".join(f"**{geomean(ratios[e]):.2f}x**" if ratios[e] else "-" for e in others) +
                         " | |")
        lines.append("")
    if others:
        lines.append("Overall geomean: " + ", ".join(
            f"`{e}` {geomean(ratios_all[e]):.2f}x of `{baseline}` over {len(ratios_all[e])} items"
            for e in others if ratios_all[e]))
    skipped = {}
    for n, per in doc["results"].items():
        for e, r in per.items():
            if r.get("status") == "skip":
                skipped.setdefault(e, []).append(f"`{n}` ({r.get('reason', '')})")
    if skipped:
        lines += ["", "## Skipped: the engine's CPUID does not advertise the extension", ""]
        lines += [f"* `{e}`: " + ", ".join(v) for e, v in skipped.items()]
    # A steady state much slower than the first call means something degrades while
    # it runs (tier-up producing worse code, repeated invalidation): worth a look.
    slow = [(n, e, r) for n, per in doc["results"].items() for e, r in per.items()
            if r.get("cold_ns") and r.get("median_ns", 0) > 1.5 * r["cold_ns"] and r["median_ns"] > 5e6]
    if slow:
        lines += ["", "## Steady state slower than the first call", ""]
        lines += [f"* `{n}` on `{e}`: first call {fmt_ms(r['cold_ns'])} ms, then {fmt_ms(r['median_ns'])} ms"
                  for n, e, r in slow]
    bad = [(n, e, r) for n, per in doc["results"].items() for e, r in per.items()
           if r.get("status") in ("mismatch", "fail", "timeout", "unstable")]
    if bad:
        lines += ["", "## Problems", ""]
        for n, e, r in bad:
            detail = r.get("reason") or (f"sum {r.get('sums')} expected {r.get('expected')}"
                                         if r["status"] == "mismatch" else f"sums {r.get('sums')}")
            lines.append(f"* `{n}` on `{e}`: {r['status']} ({detail})")
    return "\n".join(lines)


def cmd_report(args):
    doc = json.load(open(args.results))
    print(report(doc, args.baseline or doc.get("reference") or next(iter(doc["engines"]))))


def cmd_compare(args):
    a, b = json.load(open(args.old)), json.load(open(args.new))
    if args.engines:
        ea, eb = args.engines.split(":")
    else:
        ea = eb = args.engine or next(e for e in b["engines"] if e in a["engines"])
    field = "median_ns" if a["kind"] == "kernels" else "wall_ns"
    if a.get("binary_sha256") != b.get("binary_sha256"):
        print("warning: the two runs used different benchmark binaries", file=sys.stderr)
    print(f"# {args.old} `{ea}` -> {args.new} `{eb}`\n")
    print("| item | old ms | new ms | change | noise | verdict |\n|---|---:|---:|---:|---:|---|")
    ratios = []
    for name in b["results"]:
        ra, rb = a["results"].get(name, {}).get(ea, {}), b["results"][name].get(eb, {})
        # A zero time (`noop` is below the timer's resolution) has no ratio.
        if not ra.get(field) or field not in rb:
            print(f"| `{name}` | {cell(ra, field)} | {cell(rb, field)} | | | |")
            continue
        ratio = rb[field] / ra[field]
        ratios.append(ratio)
        noise = max(ra.get("spread", 0), rb.get("spread", 0))
        change = ratio - 1
        verdict = "noise" if abs(change) <= max(noise, 0.02) else ("**faster**" if change < 0 else "**slower**")
        if rb.get("status") == "mismatch" and ra.get("status") != "mismatch":
            verdict = "**now WRONG**"
        print(f"| `{name}` | {fmt_ms(ra[field])} | {fmt_ms(rb[field])} | {change * 100:+.1f}% | "
              f"{noise * 100:.0f}% | {verdict} |")
    print(f"\nGeomean: {(geomean(ratios) - 1) * 100:+.1f}% over {len(ratios)} items")


# ----------------------------------------------------------------------------- real-world workloads

def real_workloads():
    """Whole programs whose own code runs translated. The system binaries are
    universal, so `native` runs their arm64e slice. Each prints a known answer."""
    bc = os.path.join(BUILD, "pi.bc")
    with open(bc, "w") as f:
        f.write("scale=2500; 4*a(1)\nquit\n")
    tcl = os.path.join(BUILD, "loop.tcl")
    with open(tcl, "w") as f:
        f.write("set s 0; for {set i 0} {$i < 1000000} {incr i} {set s [expr {$s + $i*$i%7}]}; puts $s\n")
    loop = "i=0; s=0; while ((i<150000)); do ((s+=i*i%7, i++)); done; echo $s"
    return [
        {"name": "startup_true", "argv": ["/usr/bin/true"], "expect": "",
         "what": "process start and exit: the fixed cost under every other row"},
        {"name": "startup_x86bench", "argv": [BIN_X86, "run", "noop", "1", "1"], "expect": "RESULT noop",
         "what": "the benchmark binary's own start-up and exit"},
        {"name": "bash_arith", "argv": ["/bin/bash", "-c", loop], "expect": "299999",
         "what": "bash arithmetic loop (interpreter: dispatch, malloc, string handling)"},
        {"name": "zsh_arith", "argv": ["/bin/zsh", "-fc", loop], "expect": "299999", "what": "zsh arithmetic loop"},
        {"name": "awk_loop", "argv": ["/usr/bin/awk", "BEGIN{for(i=0;i<4000000;i++)s+=i*i%7; print s}"],
         "expect": "7999999", "what": "one-true-awk numeric loop (doubles, interpreter)"},
        {"name": "bc_pi", "argv": ["/usr/bin/bc", "-l", bc], "expect": "3.14159265358979323846",
         "what": "bc computing pi to 2500 digits (bignum integer arithmetic)"},
        {"name": "sqlite_cte", "argv": ["/usr/bin/sqlite3", ":memory:",
                                        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<2000000) "
                                        "SELECT sum(x*x%7) FROM c;"],
         "expect": "4000001", "what": "SQLite (statically linked) recursive CTE"},
        {"name": "perl_loop", "argv": ["/usr/bin/perl", "-e", "$s=0; for $i (0..3999999){$s+=$i*$i%7} print \"$s\\n\""],
         "expect": "7999999", "what": "perl numeric loop"},
        {"name": "tcl_loop", "argv": ["/usr/bin/tclsh", tcl], "expect": "1999998", "what": "Tcl bytecode loop"},
        {"name": "ruby_loop", "argv": ["/usr/bin/ruby", "-e", "s=0; 3_000_000.times{|i| s+=i*i%7}; puts s"],
         "expect": "5999999", "what": "Ruby VM loop"},
    ]


def cmd_real(args):
    build(quiet=True)
    engines = [parse_engine(e, args.rosemary) for e in (args.engine or ["rosetta", "rosemary"])]
    work = select([dict(w, group="real") for w in real_workloads()], args.kernel, None)
    info = machine_info()
    warn_about_machine(info)
    for e in engines:
        e.prepare(sorted({w["argv"][0] for w in work}))
    raw = {w["name"]: {e.name: [] for e in engines} for w in work}
    # One untimed pass first: Rosetta translates a binary it has not seen on its first
    # launch (and caches it), which would otherwise land in the first sample.
    for w in work:
        for e in engines:
            cmd = e.command(w["argv"], w["argv"][0])
            if cmd:
                try:
                    subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=args.timeout,
                                   env=e.environ())
                except subprocess.TimeoutExpired:
                    pass
    for r in range(args.runs):
        for w in work:
            order = engines[r % len(engines):] + engines[:r % len(engines)]
            for e in order:
                cmd = e.command(w["argv"], w["argv"][0])
                if cmd is None:
                    continue
                t0 = time.perf_counter()
                try:
                    p = subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=args.timeout, env=e.environ())
                    wall = (time.perf_counter() - t0) * 1e9
                    out = p.stdout.replace("\\\n", "")
                    if p.returncode != 0:
                        tail = (p.stderr.strip().splitlines() or [""])[-1][:200]
                        res = {"status": "fail", "exit": p.returncode, "reason": tail}
                    elif w["expect"] not in out:
                        res = {"status": "mismatch", "reason": f"output {out.strip()[:60]!r}"}
                    else:
                        res = {"status": "ok", "wall_ns": wall}
                except subprocess.TimeoutExpired:
                    res = {"status": "timeout"}
                raw[w["name"]][e.name].append(res)
                if not args.quiet:
                    t = f"{res['wall_ns'] / 1e6:9.1f} ms" if "wall_ns" in res else res["status"]
                    print(f"run {r + 1} {w['name']:<18} {e.name:<16} {t}", file=sys.stderr)
    results = {}
    for w in work:
        results[w["name"]] = {}
        for name, samples in raw[w["name"]].items():
            ok = [s["wall_ns"] for s in samples if s["status"] == "ok"]
            if ok:
                med = statistics.median(ok)
                results[w["name"]][name] = {"status": "ok", "wall_ns": med, "min_ns": min(ok),
                                            "spread": (max(ok) - min(ok)) / med, "runs": len(ok)}
            elif samples:
                results[w["name"]][name] = samples[0]
    ref = next((e.name for e in engines if e.kind == "rosetta"), engines[0].name)
    doc = {"kind": "real", "date": datetime.datetime.now().isoformat(timespec="seconds"), "machine": info,
           "repo_rev": git_rev(REPO), "settings": {"runs": args.runs},
           "engines": {e.name: e.describe() for e in engines}, "reference": ref,
           "workloads": {w["name"]: {"argv": w["argv"], "what": w["what"]} for w in work}, "results": results}
    write_output(doc, args.output)
    print(report(doc, args.baseline or ref))


# ----------------------------------------------------------------------------- codegen counts

CORPUS = os.path.join(HERE, "codegen", "corpus.asm")
LIFT_VA = 0x100002000


def parse_corpus(path):
    """`;; name | note` starts a snippet; NASM lines follow until the next one."""
    snippets, cur = [], None
    for line in open(path):
        line = line.rstrip("\n")
        if line.startswith(";; "):
            name, _, note = line[3:].partition("|")
            cur = {"name": name.strip(), "note": note.strip(), "source": "corpus", "insts": []}
            snippets.append(cur)
        elif cur is not None and line.strip() and not line.lstrip().startswith(";"):
            cur["insts"].append(line.strip())
    return snippets


def fex_snippets(fex_dir):
    """FEX's InstructionCountCI tests, with FEX's expected host instruction count."""
    root = os.path.join(fex_dir, "unittests", "InstructionCountCI")
    out = []
    for dirpath, _, files in os.walk(root):
        for f in sorted(files):
            if not f.endswith(".json"):
                continue
            path = os.path.join(dirpath, f)
            doc = json.load(open(path))
            feats = doc.get("Features", {})
            if feats.get("Bitness", 64) != 64:
                continue
            rel = os.path.relpath(path, root)
            for key, test in doc["Instructions"].items():
                insts = test.get("x86Insts") or [key]
                out.append({"name": f"fex:{rel}:{key}", "source": "fex", "insts": insts,
                            "fex_count": test.get("ExpectedInstructionCount"),
                            "fex_features": feats.get("EnabledHostFeatures", [])})
    return out


def assemble(snippets, workdir):
    """Assemble every snippet with NASM into one flat file, each followed by `ret`.
    A snippet NASM rejects is dropped (and reported) rather than failing the rest."""
    nasm = shutil.which("nasm") or sys.exit("codegen needs nasm (brew install nasm)")
    good = []
    for i, s in enumerate(snippets):
        src = os.path.join(workdir, "one.asm")
        with open(src, "w") as f:
            f.write("BITS 64\nDEFAULT REL\nsnippet:\n" + "\n".join(s["insts"]) + "\nret\n")
        out = os.path.join(workdir, "one.bin")
        p = subprocess.run([nasm, "-f", "bin", "-o", out, src], capture_output=True, text=True)
        if p.returncode:
            s["error"] = "nasm: " + (p.stderr.strip().splitlines() or ["?"])[0][:120]
            continue
        s["bytes"] = open(out, "rb").read()
        good.append(s)
    return good


HOST_INSN = re.compile(r"^0x[0-9a-f]+: (\S+)")


# `test esp, esp`: writes every flag, so the snippet's own flags are dead at the exit.
KILL_FLAGS = bytes.fromhex("85e4")


def count_liftdump(liftdump, s, env, kill_flags):
    body_bytes = s["bytes"][:-1]
    code = body_bytes + (KILL_FLAGS if kill_flags else b"") + b"\xc3"
    body_end = LIFT_VA + len(body_bytes)
    p = subprocess.run([liftdump, code.hex(), hex(LIFT_VA)], capture_output=True, text=True, env=env, timeout=120)
    if p.returncode:
        return {"error": (p.stderr.strip().splitlines() or ["?"])[-1][:160]}
    body = fences = calls = total = total_fences = pending = 0
    attributed = None
    region_bytes = None
    for line in p.stdout.splitlines():
        if line.startswith("; guest "):
            attributed = int(line.split()[2], 16)
            # Fences are emitted between instructions with no source location;
            # charge them to the instruction they guard.
            if attributed < body_end:
                body += pending
                fences += pending
            pending = 0
        elif line.startswith("; [no source]"):
            attributed = None
        elif line.startswith("; ") and "host byte" in line:
            region_bytes = int(line.split("-> ")[1].split()[0])
        else:
            m = HOST_INSN.match(line)
            if m:
                total += 1
                total_fences += m.group(1) == "dmb"
                if attributed is None:
                    pending = pending + 1 if m.group(1) == "dmb" else 0
                elif attributed < body_end:
                    body += 1
                    fences += m.group(1) == "dmb"
                    calls += m.group(1) in ("bl", "blr")
    return {"host": body, "host_no_fences": body - fences, "fences": fences, "calls": calls, "region_insns": total,
            "region_fences": total_fences, "region_bytes": region_bytes}


def rosetta_counts(snippets, workdir, kill_flags):
    """Translate a Mach-O holding every snippet with Rosetta 2, dump the .aot with
    tools/rosetta-aot, and count ARM instructions per snippet (ret excluded)."""
    nasm = shutil.which("nasm")
    src = os.path.join(workdir, "all.asm")
    with open(src, "w") as f:
        f.write("BITS 64\nDEFAULT REL\nsection .text\nglobal _main\n_main:\n xor eax, eax\n ret\n")
        # After the end label, so it is not counted; as for liftdump, it kills the flags.
        kill = "test esp, esp\n" if kill_flags else ""
        for i, s in enumerate(snippets):
            f.write(f"align 16\nglobal _snip{i}\n_snip{i}:\n" + "\n".join(s["insts"]) + f"\n_snip{i}_ret:\n{kill}ret\n")
    obj, exe = os.path.join(workdir, "all.o"), os.path.join(workdir, "codegen-snippets")
    subprocess.run([nasm, "-f", "macho64", "-o", obj, src], check=True)
    subprocess.run(["cc", "-arch", "x86_64", "-o", exe, obj, "-Wl,-no_deduplicate"], check=True)
    dylib = os.path.join(workdir, "aotdump.dylib")
    subprocess.run(["cc", "-arch", "x86_64", "-O2", "-dynamiclib", "-o", dylib,
                    os.path.join(REPO, "tools", "rosetta-aot", "aotdump.c")], check=True)
    dump = os.path.join(workdir, "aotdump")
    shutil.rmtree(dump, ignore_errors=True)
    os.makedirs(dump)
    env = dict(os.environ, AOTDUMP_DIR=dump, DYLD_INSERT_LIBRARIES=dylib)
    # Not through arch(1): SIP strips DYLD_* from protected binaries. The
    # executable is x86-64 only, so it runs under Rosetta anyway.
    subprocess.run([exe], env=env, check=True)
    aot = os.path.join(workdir, "codegen-snippets.aot")
    subprocess.run([sys.executable, "-I", os.path.join(REPO, "tools", "rosetta-aot", "aot-rebuild.py"), dump, aot,
                    "codegen-snippets"], check=True)
    spec = importlib.util.spec_from_file_location("rosetta_aot", os.path.join(REPO, "tools", "rosetta-aot",
                                                                               "rosetta-aot.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    reader = mod.Aot(aot, exe)
    syms = {}
    for line in subprocess.run(["nm", exe], capture_output=True, text=True).stdout.splitlines():
        parts = line.split()
        if len(parts) == 3:
            syms[parts[2]] = int(parts[0], 16)
    for i, s in enumerate(snippets):
        start, ret = syms.get(f"_snip{i}"), syms.get(f"_snip{i}_ret")
        if start is None or ret is None:
            continue
        rows = reader.lookup(start, ret)
        s["rosetta"] = sum(r[3] for r in rows if r[0] < ret) if rows else None


def cmd_codegen(args):
    liftdump = os.path.join(REPO, "target", "release", "examples", "liftdump")
    if not args.no_build:
        subprocess.run(["cargo", "build", "--release", "-p", "rosemary", "--example", "liftdump"], cwd=REPO,
                       check=True)
    snippets = parse_corpus(CORPUS)
    if args.fex:
        snippets += fex_snippets(args.fex)
    snippets = [s for s in snippets if not args.kernel or any(fnmatch.fnmatch(s["name"], g) for g in args.kernel)]
    work = os.path.join(BUILD, "codegen")
    os.makedirs(work, exist_ok=True)
    good = assemble(snippets, work)
    env = dict(os.environ)
    for kv in args.env or []:
        k, _, v = kv.partition("=")
        env[k] = v
    with concurrent.futures.ThreadPoolExecutor(os.cpu_count()) as pool:
        for s, c in zip(good, pool.map(lambda s: count_liftdump(liftdump, s, env, args.kill_flags), good)):
            s["rosemary"] = c
    if args.rosetta:
        rosetta_counts(good, work, args.kill_flags)
    rows = []
    for s in snippets:
        row = {k: s.get(k) for k in ("name", "source", "note", "insts", "fex_count", "error", "rosemary", "rosetta")}
        row["guest_bytes"] = len(s["bytes"]) - 1 if "bytes" in s else None
        rows.append({k: v for k, v in row.items() if v is not None})
    doc = {"kind": "codegen", "date": datetime.datetime.now().isoformat(timespec="seconds"),
           "repo_rev": git_rev(REPO), "env": args.env or [], "kill_flags": args.kill_flags, "fex_rev": git_rev(args.fex) if args.fex else None,
           "machine": {"cpu": sysctl("machdep.cpu.brand_string"), "macos": platform.mac_ver()[0]},
           "snippets": rows}
    write_output(doc, args.output)
    print(codegen_report(doc, args.top))


def codegen_report(doc, top):
    rows = doc["snippets"]
    lines = [f"# x86bench codegen ({doc['date']}, Rosemary {doc['repo_rev']}, env {doc['env'] or 'default'}"
             f"{', flags killed before the exit' if doc.get('kill_flags') else ''})", "",
             "Rosemary: host instructions whose source location is one of the snippet's own guest instructions "
             "(the trailing `ret` excluded); a fence, which has no location, is charged to the instruction after "
             "it. `no dmb` drops TSO fences, which FEX's counts (non-TSO tests) and Rosetta (hardware TSO) do "
             "not have. `region` is the whole compiled region, exit code included: it depends on which "
             "registers the snippet writes, so it is context, not a score. Rosetta: ARM instructions its .aot "
             "maps to the snippet's x86 instructions. A Rosemary count marked `call` leaves compiled code "
             "(a runtime helper or the interpreter), so its real cost is far above the count.",
             ""]
    corpus = [r for r in rows if r["source"] == "corpus"]
    if corpus:
        lines += ["| snippet | x86 | Rosemary | no dmb | dmb | region | Rosetta | FEX | note |",
                  "|---|---|---:|---:|---:|---:|---:|---:|---|"]
        for r in corpus:
            m = r.get("rosemary", {})
            if "host" in m:
                mark = " call" if m.get("calls") else ""
                rm = (f'{m["host"]}{mark}', str(m["host_no_fences"]), str(m["fences"]), str(m["region_insns"]))
            else:
                rm = ("FAIL", "", "", "")
            x86 = "; ".join(r["insts"])
            x86 = x86 if len(x86) < 60 else x86[:57] + "..."
            lines.append(f"| `{r['name']}` | `{x86}` | {rm[0]} | {rm[1]} | {rm[2]} | {rm[3]} | {r.get('rosetta', '')} | "
                         f"{r.get('fex_count', '')} | {r.get('note', '')} |")
        lines.append("")
    fex = [r for r in rows if r["source"] == "fex"]
    if fex:
        ok = [r for r in fex if "host" in r.get("rosemary", {}) and r.get("fex_count")]
        failed = [r for r in fex if "rosemary" in r and "host" not in r["rosemary"]]
        unasm = [r for r in fex if "error" in r]
        def ratio(rs):
            return geomean([(r["rosemary"]["host_no_fences"] or 0.5) / r["fex_count"] for r in rs])
        inline = [r for r in ok if not r["rosemary"].get("calls")]
        lines += [f"## FEX InstructionCountCI corpus (FEX {doc.get('fex_rev')})", "",
                  f"{len(fex)} tests; {len(ok)} compared, {len(failed)} failed to lift or compile, "
                  f"{len(unasm)} NASM could not assemble. {len(ok) - len(inline)} compiled to a runtime call "
                  "(a runtime helper, or the interpreter for an unsupported instruction): their counts say nothing about speed, and "
                  "the inline geomean leaves them out.", "",
                  f"Geomean Rosemary (no dmb) / FEX: **{ratio(inline):.2f}x** inline, {ratio(ok):.2f}x all.", ""]
        by_file = {}
        for r in ok:
            by_file.setdefault(r["name"].split(":")[1], []).append(r)
        lines += ["| FEX file | tests | calls out | Rosemary / FEX (inline) | Rosemary total | FEX total |",
                  "|---|---:|---:|---:|---:|---:|"]
        for f, rs in sorted(by_file.items()):
            ins = [r for r in rs if not r["rosemary"].get("calls")]
            g = f"{ratio(ins):.2f}x" if ins else "-"
            lines.append(f"| {f} | {len(rs)} | {len(rs) - len(ins)} | {g} | "
                         f"{sum(r['rosemary']['host_no_fences'] for r in rs)} | {sum(r['fex_count'] for r in rs)} |")
        worst = sorted(inline, key=lambda r: r["rosemary"]["host_no_fences"] - r["fex_count"], reverse=True)[:top]
        lines += ["", f"### Largest inline excess over FEX (top {top})", "",
                  "| test | Rosemary (no dmb) | FEX | excess |", "|---|---:|---:|---:|"]
        for r in worst:
            lines.append(f"| `{r['name'][4:]}` | {r['rosemary']['host_no_fences']} | {r['fex_count']} | "
                         f"{r['rosemary']['host_no_fences'] - r['fex_count']:+d} |")
        if failed:
            lines += ["", f"### Failed to lift or compile ({len(failed)})", ""]
            reasons = {}
            for r in failed:
                reasons.setdefault(r["rosemary"]["error"], []).append(r["name"][4:])
            for reason, names in sorted(reasons.items(), key=lambda kv: -len(kv[1]))[:top]:
                lines.append(f"* {len(names)}x `{reason}`: e.g. `{names[0]}`")
    return "\n".join(lines)


def cmd_codegen_compare(args):
    a, b = json.load(open(args.old)), json.load(open(args.new))
    old = {r["name"]: r for r in a["snippets"]}
    print("| snippet | old | new | change |\n|---|---:|---:|---:|")
    more = fewer = 0
    for r in b["snippets"]:
        o = old.get(r["name"], {}).get("rosemary", {}).get("host")
        n = r.get("rosemary", {}).get("host")
        if o is None or n is None or o == n:
            continue
        more += n > o
        fewer += n < o
        print(f"| `{r['name']}` | {o} | {n} | {n - o:+d} |")
    print(f"\n{fewer} snippet(s) shorter, {more} longer")


# ----------------------------------------------------------------------------- main

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("build")
    sub.add_parser("list")
    for name in ("run", "real"):
        p = sub.add_parser(name)
        p.add_argument("-e", "--engine", action="append", help="engine (repeatable); default rosetta and rosemary")
        p.add_argument("-k", "--kernel", action="append", help="name glob (repeatable)")
        p.add_argument("-g", "--group", action="append", help="group (repeatable)")
        p.add_argument("--runs", type=int, default=3, help="processes per kernel and engine (default 3)")
        p.add_argument("--reps", type=int, default=5, help="timed calls per process (default 5)")
        p.add_argument("--scale", type=float, default=1.0, help="multiply every kernel's work")
        p.add_argument("--timeout", type=float, default=300, help="seconds per process")
        p.add_argument("--rosemary", default=os.environ.get("ROSEMARY", DEFAULT_ROSEMARY))
        p.add_argument("--baseline", help="engine the ratios divide by (default rosetta)")
        p.add_argument("-o", "--output")
        p.add_argument("-q", "--quiet", action="store_true")
    p = sub.add_parser("report")
    p.add_argument("results")
    p.add_argument("--baseline")
    p = sub.add_parser("compare")
    p.add_argument("old")
    p.add_argument("new")
    p.add_argument("--engine", help="engine name present in both files")
    p.add_argument("--engines", help="OLD:NEW engine names")
    p = sub.add_parser("codegen")
    p.add_argument("--fex", help="FEX checkout: also count its InstructionCountCI tests")
    p.add_argument("--rosetta", action="store_true", help="also count Rosetta 2's translation (needs llvm)")
    p.add_argument("-k", "--kernel", action="append", help="snippet name glob (repeatable)")
    p.add_argument("--env", action="append", help="VAR=VALUE for liftdump (repeatable), e.g. ROSEMARY_TSO=0")
    p.add_argument("--kill-flags", action="store_true",
                   help="write every flag before the ret, so exit-time flag work is not counted")
    p.add_argument("--top", type=int, default=30)
    p.add_argument("--no-build", action="store_true", help="use the liftdump already built")
    p.add_argument("-o", "--output")
    p = sub.add_parser("codegen-compare")
    p.add_argument("old")
    p.add_argument("new")
    args = ap.parse_args()
    if args.cmd == "build":
        build()
        print(BIN_X86)
        print(BIN_ARM)
    elif args.cmd == "list":
        build(quiet=True)
        for k in list_kernels():
            print(f"{k['group']:<9} {k['name']:<24} {k['features']:<14} {k['what']}")
    else:
        {"run": cmd_run, "real": cmd_real, "report": cmd_report, "compare": cmd_compare, "codegen": cmd_codegen,
         "codegen-compare": cmd_codegen_compare}[args.cmd](args)


if __name__ == "__main__":
    main()
