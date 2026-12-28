#!/usr/bin/env python3
"""Before/after evaluation of ccmem binaries on the pilot-shaped synthetic corpus.

Everything runs under a scratch directory with HOME / CCMEM_HOME redirected there and
launchctl routed to a no-op fake. No live store, settings, hooks or LaunchAgents are touched.
No model or network calls are made.

Usage: run_eval.py --work /tmp/ccmem-eval --old <old-ccmem> --new <new-ccmem> [--days 90]

Scenarios:
  old      old binary ingests and searches (the state before deployment)
  new      new binary ingests and searches (fresh install)
  upgrade  store ingested by the old binary, then `rebuild` by the new binary
           (the actual deployment path for an existing pilot store)
Outputs <work>/results.json and a Markdown summary on stdout.
"""
import argparse
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
PRIMARY_ROLES = {"decision", "restatement", "observation"}
NOISE_ROLES = {"recap", "ccmem_command", "ccmem_result", "retrieval_answer", "question"}


def sh_time(cmd, env, cwd, stdin=None):
    """Run under /usr/bin/time -l; return (stdout, wall_s, cpu_s, peak_rss_mib, rc)."""
    t0 = time.perf_counter()
    p = subprocess.run(["/usr/bin/time", "-l"] + cmd, env=env, cwd=cwd, input=stdin, capture_output=True, text=True)
    wall = time.perf_counter() - t0
    err = p.stderr
    user = float(re.search(r"([\d.]+) user", err).group(1)) if re.search(r"([\d.]+) user", err) else 0.0
    sys_ = float(re.search(r"([\d.]+) sys", err).group(1)) if re.search(r"([\d.]+) sys", err) else 0.0
    m = re.search(r"(\d+)\s+maximum resident set size", err)
    rss = int(m.group(1)) / 1048576 if m else 0.0
    return p.stdout, wall, user + sys_, rss, p.returncode


class Ctx:
    def __init__(self, work, name, binary):
        self.name, self.bin = name, binary
        self.data = os.path.join(work, f"data-{name}")
        self.store = os.path.join(work, f"store-{name}")
        self.home = os.path.join(work, "corpus", "home")
        self.proj = os.path.realpath(os.path.join(work, "corpus", "proj"))

    def env(self, extra=None):
        e = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": self.home, "CCMEM_HOME": self.data}
        e.update(extra or {})
        return e

    def run(self, args, extra=None, timed=False):
        cmd = [self.bin] + args
        if timed:
            return sh_time(cmd, self.env(extra), self.proj)
        p = subprocess.run(cmd, env=self.env(extra), cwd=self.proj, capture_output=True, text=True)
        if p.returncode != 0:
            sys.exit(f"[{self.name}] {' '.join(args)} failed: {p.stdout[-2000:]} {p.stderr[-2000:]}")
        return p.stdout

    def j(self, args, extra=None):
        return json.loads(self.run(["--json"] + args, extra))["data"]

    def db(self):
        # Read-only use (SELECT only); a WAL database needs its -shm file, so not mode=ro.
        return sqlite3.connect(os.path.join(self.store, "memory.sqlite3"))


def setup_data(c, fake):
    os.makedirs(c.data, mode=0o700, exist_ok=True)
    with open(os.path.join(c.data, "config.toml"), "w") as f:
        f.write(f'[scheduler]\nlaunchctl_path = "{fake}"\n')
    c.run(["init", "--store", c.store], {"CCMEM_NOW": "2026-09-30T00:00:00Z"})


def search_eval(c, cases, roles, false_excl):
    db = c.db()
    uuid_of = {}
    for eid, uid in db.execute("SELECT event_id, record_uuid FROM events WHERE record_uuid IS NOT NULL"):
        uuid_of[eid] = uid
    rows = []
    for cs in cases:
        rel = set(u for g in cs["relevant_groups"] for u in g)
        out, wall, cpu, rss, rc = c.run(["--json", "search", cs["query"]], timed=True)
        d = json.loads(out)["data"]
        hs = d["hits"]
        uids = [uuid_of.get(h.get("event_id")) for h in hs]
        first = next((i + 1 for i, u in enumerate(uids) if u in rel), None)
        prim = next((i + 1 for i, u in enumerate(uids) if roles.get(u) in PRIMARY_ROLES), None)
        noise = sum(1 for u in uids if roles.get(u) in NOISE_ROLES)
        rows.append({"case_id": cs["case_id"], "split": cs["split"], "critical": cs.get("critical", False), "query": cs["query"],
                     "returned": len(hs), "first_relevant": first, "first_primary": prim, "noise_hits": noise,
                     "tokens": d["estimated_tokens"], "wall_ms": wall * 1000, "cpu_ms": cpu * 1000, "rss_mib": rss,
                     "roles": [roles.get(u, "filler") for u in uids], "evidence": [h.get("evidence") for h in hs]})
    fx = []
    for f in false_excl:
        out = c.run(["--json", "search", f["query"]], {"CLAUDECODE": "1", "CLAUDE_CODE_SESSION_ID": f["session_id"]})
        d = json.loads(out)["data"]
        got = [uuid_of.get(h.get("event_id")) for h in d["hits"]]
        fx.append({"split": f["split"], "query": f["query"], "found": any(u in f["relevant"] for u in got), "excluded_current_turn": d.get("excluded_current_turn")})
    return rows, fx


def agg(rows, split=None):
    r = [x for x in rows if split is None or x["split"] == split]
    n = len(r) or 1
    lat = sorted(x["wall_ms"] for x in r)
    return {"cases": len(r),
            "hit_in_default": sum(x["first_relevant"] is not None for x in r) / n,
            "mrr_default": sum(1 / x["first_relevant"] for x in r if x["first_relevant"]) / n,
            "critical_miss": [x["case_id"] for x in r if x["critical"] and x["first_relevant"] is None],
            "primary_at_1": sum(x["first_primary"] == 1 for x in r) / n,
            "noise_share": sum(x["noise_hits"] for x in r) / max(1, sum(x["returned"] for x in r)),
            "avg_returned": sum(x["returned"] for x in r) / n,
            "avg_tokens": sum(x["tokens"] for x in r) / n,
            "p50_ms": lat[len(lat) // 2] if lat else 0, "p95_ms": lat[min(len(lat) - 1, int(len(lat) * 0.95))] if lat else 0,
            "avg_cpu_ms": sum(x["cpu_ms"] for x in r) / n, "max_rss_mib": max((x["rss_mib"] for x in r), default=0)}


def replay(c, ds, snap, strategy, out):
    if os.path.exists(out):
        shutil.rmtree(out)
    c.run(["replay", "--dataset", ds, "--snapshot", snap, "--strategy", strategy, "--k", "5", "--repeat", "3", "--out", out])
    m = json.load(open(os.path.join(out, "metrics.json")))["metrics"]
    per = [json.loads(l) for l in open(os.path.join(out, "case_results.jsonl"))]
    return m, per


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work", required=True)
    ap.add_argument("--old", required=True)
    ap.add_argument("--new", required=True)
    ap.add_argument("--days", type=int, default=90)
    ap.add_argument("--sessions-per-day", type=int, default=5)
    a = ap.parse_args()
    work = os.path.realpath(a.work)
    if os.path.exists(work):
        shutil.rmtree(work)
    os.makedirs(os.path.join(work, "corpus", "proj"))
    fake = os.path.join(work, "fake-launchctl")
    with open(fake, "w") as f:
        f.write("#!/bin/sh\nexit 0\n")
    os.chmod(fake, 0o755)
    ds = os.path.join(work, "corpus", "dataset")
    gen = subprocess.run([sys.executable, "-I", os.path.join(HERE, "gen_corpus.py"), "--home", os.path.join(work, "corpus", "home"), "--root", os.path.join(work, "corpus", "proj"),
                          "--dataset", ds, "--days", str(a.days), "--sessions-per-day", str(a.sessions_per_day)], capture_output=True, text=True, check=True)
    corpus = json.loads(gen.stdout)
    cases = [json.loads(l) for l in open(os.path.join(ds, "cases.jsonl"))]
    roles = json.load(open(os.path.join(work, "corpus", "aux", "roles.json")))
    false_excl = json.load(open(os.path.join(work, "corpus", "aux", "false_exclusion.json")))
    res = {"corpus": corpus, "binaries": {}, "scenarios": {}}
    for name, b in (("old", a.old), ("new", a.new)):
        res["binaries"][name] = {"path": b, "version": subprocess.run([b, "--version"], capture_output=True, text=True).stdout.strip(),
                                 "sha256": subprocess.run(["shasum", "-a", "256", b], capture_output=True, text=True).stdout.split()[0]}
    # Seal once with the new binary (the dataset digest is binary-independent).
    tmp = Ctx(work, "seal", a.new)
    setup_data(tmp, fake)
    tmp.run(["dataset", "seal", "--dataset", ds])
    shutil.rmtree(tmp.data)
    shutil.rmtree(tmp.store, ignore_errors=True)

    plan = [("old", a.old, None), ("new", a.new, None), ("upgrade", a.new, "old")]
    for name, b, base in plan:
        c = Ctx(work, name, b)
        s = {}
        if base is None:
            setup_data(c, fake)
            _, w, cpu, rss, rc = c.run(["--quiet", "sync", "--all"], timed=True)
            s["initial_sync"] = {"wall_s": w, "cpu_s": cpu, "rss_mib": rss, "rc": rc}
            _, w, cpu, rss, rc = c.run(["--quiet", "sync", "--all"], timed=True)
            s["noop_sync"] = {"wall_s": w, "cpu_s": cpu, "rss_mib": rss, "rc": rc}
        else:
            src = Ctx(work, base, b)
            # Consistent copy of the old store (WAL checkpointed by sqlite3 .backup).
            shutil.copytree(src.store, c.store, ignore=shutil.ignore_patterns("memory.sqlite3*", "sync.lock"))
            subprocess.run(["sqlite3", os.path.join(src.store, "memory.sqlite3"), f".backup '{os.path.join(c.store, 'memory.sqlite3')}'"], check=True)
            shutil.copytree(src.data, c.data)
            reg = os.path.join(c.data, "registry.sqlite3")
            with sqlite3.connect(reg) as r:
                n = r.execute("UPDATE projects SET store=? WHERE store=?", (c.store, src.store)).rowcount
                assert n == 1, "registry store path not rewritten"
        _, w, cpu, rss, rc = c.run(["--quiet", "rebuild"], timed=True)
        s["rebuild"] = {"wall_s": w, "cpu_s": cpu, "rss_mib": rss, "rc": rc}
        db = c.db()
        s["counts"] = dict(zip(["raw_records", "events", "search_docs", "internal"],
                               db.execute("SELECT (SELECT count(*) FROM raw_records),(SELECT count(*) FROM events),(SELECT count(*) FROM search_docs),(SELECT count(*) FROM events WHERE internal=1)").fetchone()))
        s["store_mib"] = sum(os.path.getsize(os.path.join(c.store, f)) for f in os.listdir(c.store)) / 1048576
        c.run(["dataset", "validate", "--dataset", ds])
        snap = c.j(["snapshot", "create"])["snapshot"]["snapshot_id"]
        strategies = ["hybrid-v1"] if name == "old" else ["hybrid-v1", "hybrid-evidence-v1"]
        s["replay"] = {}
        for st in strategies:
            m, per = replay(c, ds, snap, st, os.path.join(work, "runs", f"{name}-{st}"))
            s["replay"][st] = {"metrics": m, "per_case": per}
        rows, fx = search_eval(c, cases, roles, false_excl)
        s["search_rows"] = rows
        s["search"] = {"all": agg(rows), "dev": agg(rows, "dev"), "held_out": agg(rows, "held_out")}
        s["false_exclusion"] = {"checked": len(fx), "found_with_session": sum(x["found"] for x in fx), "rows": fx}
        res["scenarios"][name] = s
        print(f"[{name}] done", file=sys.stderr)
    json.dump(res, open(os.path.join(work, "results.json"), "w"), ensure_ascii=False, indent=1)
    # Markdown summary
    print(f"corpus: {corpus}")
    for name, s in res["scenarios"].items():
        print(f"\n## {name}")
        for k in ("initial_sync", "noop_sync", "rebuild"):
            if k in s:
                v = s[k]
                print(f"- {k}: wall {v['wall_s']:.2f}s cpu {v['cpu_s']:.2f}s rss {v['rss_mib']:.1f}MiB rc={v['rc']}")
        print(f"- counts: {s['counts']} store {s['store_mib']:.1f}MiB")
        for sp in ("dev", "held_out"):
            g = s["search"][sp]
            print(f"- search default [{sp}] n={g['cases']} hit={g['hit_in_default']:.3f} mrr={g['mrr_default']:.3f} primary@1={g['primary_at_1']:.3f} noise={g['noise_share']:.3f} "
                  f"returned={g['avg_returned']:.2f} tokens={g['avg_tokens']:.0f} p50={g['p50_ms']:.0f}ms p95={g['p95_ms']:.0f}ms cpu={g['avg_cpu_ms']:.0f}ms rss={g['max_rss_mib']:.1f}MiB critical_miss={g['critical_miss']}")
        print(f"- false exclusion: found {s['false_exclusion']['found_with_session']}/{s['false_exclusion']['checked']} with the decision session as caller")
        for st, r in s["replay"].items():
            print(f"- replay {st}: {json.dumps(r['metrics'], ensure_ascii=False)[:600]}")


if __name__ == "__main__":
    main()
