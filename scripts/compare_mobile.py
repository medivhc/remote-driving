#!/usr/bin/env python3
"""Compare two closed-loop campaigns after verifying the actual radio schedules."""
import argparse
import json
from pathlib import Path
from statistics import mean

from lab_audit import audit, jobs
from lab_report import DRIVE, require, trace, write_csv


def paired(a, b):
    require(all(k in a and a[k] == b.get(k)
                for k in ("case", "seed", "link", "warm_ms", "post_ms", "routes", "stages")),
            "different seeds, time windows or injected traces")
    require(a.get("events") and b.get("events"), "both runs need --events")


def samples(path, meta):
    # One point per 100 ms: latest budget, maximum driving view age.
    origin, car = trace(path/"vehicle.csv")
    window = meta["stages"][-1]["at_ms"]-meta["warm_ms"]
    bins = [[None,None] for _ in range((window+99)//100)]
    for r in car:
        t = (origin-meta["origin_us"])//1000+r["ms"]-meta["warm_ms"]
        if 0 <= t < window:
            point = bins[t//100]
            point[0] = r["budget_kbps"]
            if r["mode"] in DRIVE:
                point[1] = max(point[1] or 0,r["view_ms"])
    return bins


def capacities(meta):
    def rate(s, key):
        if s.get("blackout") or s.get(key+"_blackout"):
            return 0
        return s[key+"_kbps"] - s.get(key+"_cross_kbps", 0)
    return [[v["at_ms"]-meta["warm_ms"], rate(v,"up"), rate(c,"down")]
            for v,c in zip(meta["routes"]["vehicle"][1:-1],
                           meta["routes"]["console"][1:-1], strict=True)]


def page(summary, plots):
    template = Path(__file__).with_name("mobile.html").read_text()
    data = json.dumps(dict(cases=summary, plots=plots), ensure_ascii=False,
                      allow_nan=False, separators=(",", ":"))
    return template.replace("__RADIO__",data.replace("<", r"\u003c"))


def compare(before, after, dest):
    old, new = dict(jobs(before, False)), dict(jobs(after, False))
    require(old.keys() == new.keys(), "missing paired runs")
    rows, groups, plots = [], {}, []
    metrics = ("fps", "p95_ms", "gap_ms", "freeze_pct", "drive_pct", "min_tier",
               "max_view_ms", "brake_ms", "fresh_ms", "reasons", "target_issues")
    for name in old:
        a, b = [json.loads((path/name/"run.json").read_text()) for path in (before, after)]
        paired(a, b)
        case = a["case"]["id"]
        row = dict(case=case, seed=a["seed"], goal=a["case"]["goal"])
        for prefix, folder in (("before", old[name]), ("after", new[name])):
            r, p = audit(folder)
            row.update({prefix+"_"+k: r[k] for k in metrics})
            row[prefix+"_accepted"] = p["commands_accepted"]
            row[prefix+"_unmatched"] = p["unmatched"]
            for direction in ("vehicle_up", "vehicle_down", "console_up", "console_down"):
                for key in ("overflow", "loss", "blocked", "retries", "peak_ms"):
                    column = direction+"_"+key
                    row[prefix+"_"+column] = r[column]
        plots.append(dict(row=row, title=a["case"]["title"], duration=a["stages"][-1]["at_ms"]-a["warm_ms"],
                          capacities=capacities(a), before=samples(old[name],a), after=samples(new[name],b)))
        rows.append(row)
        groups.setdefault(case, []).append(row)
    summary = []
    for case, group in groups.items():
        s = dict(case=case, runs=len(group), goal=group[0]["goal"])
        for prefix in ("before_", "after_"):
            for field in ("fps", "drive_pct", "freeze_pct"):
                s[prefix+field] = mean(r[prefix+field] for r in group)
            for field in ("p95_ms", "gap_ms", "fresh_ms", "brake_ms"):
                s[prefix+"worst_"+field] = max((r[prefix+field] for r in group
                                                if r[prefix+field] is not None), default=None)
            s[prefix+"stops"] = sum(r[prefix+"brake_ms"] is not None for r in group)
            s[prefix+"misses"] = sum(bool(r[prefix+"target_issues"]) for r in group)
        summary.append(s)
    dest.mkdir(parents=True, exist_ok=True)
    write_csv(dest/"pairs.csv", rows)
    write_csv(dest/"comparison.csv", summary)
    (dest/"index.html").write_text(page(summary, plots))
    for row in rows:
        for arm in ("before", "after"):
            if issues := row[arm+"_target_issues"]:
                print(arm, row["case"], row["seed"], issues)
    print(f"{len(rows)} matched schedules, {len(groups)} cases")
    return any(row["after_target_issues"] for row in rows)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    raise SystemExit(int(compare(args.before, args.after, args.out)))
