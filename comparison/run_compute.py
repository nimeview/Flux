"""Runs every compute benchmark in every language; records the best of N
runs: wall time, CPU time, retired instructions, and peak memory (see
`measure.py`). Every program must print the same result as Flux's. Languages
that are not installed are skipped.

  python3 comparison/run_compute.py [--out FILE] [RUNS] [BENCH ...]

Without `--out` it replaces the published `results/compute.json`.
"""
import json, os, shutil, sys

from measure import run

ROOT = os.path.dirname(os.path.abspath(__file__))
COMPUTE = os.path.join(ROOT, "compute")
FLUX = os.path.join(ROOT, "..", "target", "release", "flux")
BENCHES = ["fib", "binary_trees", "spectral_norm", "nbody", "fannkuch", "strings", "maps"]

def commands(bench):
    c = COMPUTE
    lj = os.path.join(c, f"{bench}.luajit.lua")
    return {
        "Flux VM": [FLUX, "run", "--quiet", "--no-cache", "--vm", os.path.join(c, f"{bench}.fl")],
        "Flux JIT": [FLUX, "run", "--quiet", "--no-cache", "--jit", os.path.join(c, f"{bench}.fl")],
        "Python": ["python3", os.path.join(c, f"{bench}.py")],
        "Ruby (YJIT)": ["ruby", "--yjit", os.path.join(c, f"{bench}.rb")],
        "Lua": ["lua", os.path.join(c, f"{bench}.lua")],
        "LuaJIT": ["luajit", lj if os.path.exists(lj) else os.path.join(c, f"{bench}.lua")],
        "Node": ["node", os.path.join(c, f"{bench}.js")],
        "Bun": ["bun", os.path.join(c, f"{bench}.js")],
        "Go": [os.path.join(c, "bin", f"{bench}.go.bin")],
        "Rust": [os.path.join(c, "bin", f"{bench}.rs.bin")],
    }

def measure(cmd):
    m = run(cmd)
    return {
        "out": m["out"].strip(),
        "ok": m["code"] == 0,
        **{k: m[k] for k in ("wall", "cpu", "instructions", "rss")},
    }

def main():
    args = sys.argv[1:]
    out_path = os.path.join(ROOT, "results", "compute.json")
    if "--out" in args:
        at = args.index("--out")
        out_path = os.path.abspath(args[at + 1])
        del args[at:at + 2]
    runs = int(args[0]) if args else 3
    benches = args[1:] or BENCHES
    results = json.load(open(out_path)) if os.path.exists(out_path) else {}
    for bench in benches:
        cmds = commands(bench)
        expected = None
        results[bench] = {}
        for lang, cmd in cmds.items():
            if shutil.which(cmd[0]) is None:
                print(f"{bench:14} {lang:12} skipped: {cmd[0]} not found", flush=True)
                continue
            best = None
            for _ in range(runs):
                m = measure(cmd)
                if not m["ok"]:
                    best = m
                    break
                if best is None or m["wall"] < best["wall"]:
                    best = {**m, "instructions": min(filter(None, [m["instructions"], (best or {}).get("instructions")]), default=None)}
            if expected is None:
                expected = best["out"]
            best["matches"] = best["out"].split() == expected.split()
            results[bench][lang] = best
            print(f"{bench:14} {lang:12} {best['wall']:8.3f}s  rss {(best['rss'] or 0) / 1e6:7.1f} MB  {'ok' if best['matches'] else 'MISMATCH ' + best['out']}", flush=True)
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    json.dump(results, open(out_path, "w"), indent=1)

main()
