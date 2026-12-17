#!/usr/bin/env python3
"""Check the v2 acceptance criteria against independent traces from lab.py --events."""
import argparse
import csv
import json
import tomllib
from pathlib import Path

from lab_report import analyze, quantile, require, trace, write_csv

FOCUS = {"base", "cap3", "loss1"}
MOTION = {"cap15", "cap05", "viewer"}
INTERRUPTIONS = {"upcut", "downcut", "outage", "reconnect"}
REASONS = ("command", "view", "tier", "release", "disconnect", "emergency", "shift", "clearance", "telemetry")
STAGES = ("encoded", "submitted", "relay", "assembled", "decoded", "presented", "accepted")


def targets(row):
    """Keep previously failed checks. Never round before applying the stricter thresholds."""
    issues = list(filter(None, row["issues"].split(",")))
    name = row["case"]
    if name in FOCUS and (row["drive_pct"] != 100 or row["brake_ms"] is not None):
        issues.append("continuity")
    if name in ("cap3", "loss1"):
        if row["fps"] < (18 if name == "cap3" else 24):
            issues.append("fps")
        if row["freeze_pct"] > 1:
            issues.append("freeze")
        if name == "cap3" and (row["min_height"] or 0) < 480:
            issues.append("height")
    if name in MOTION and (row["min_tier"] > 1 or row["brake_ms"] is None):
        issues.append("monitor_only")
    # The two fixed-delay cases have a 135 ms RTT and no configured loss.
    # A tier stop on an uncongested path needs review even if braking worked.
    if name in ("slowup", "slowdown") and row["min_tier"] < 2 and not any(
            row[k] for k in ("up_overflow", "up_loss", "down_overflow", "down_loss")):
        issues.append("propagation")
    if name in INTERRUPTIONS:
        if row["brake_ms"] is None or row["brake_ms"] > 300:
            issues.append("brake_300")
        if name == "reconnect" and (row["fresh_ms"] is None or row["fresh_ms"] > 2000):
            issues.append("fresh_2000")
    return issues


def parity_bytes(size, parity):
    """Payload in parity shards only. Excludes codec padding, QUIC and datagram headers."""
    total = 0
    while size > 0:
        group = min(size, 8 * 1040)
        k = (group + 1039) // 1040
        total += parity * ((group + k - 1) // k)
        size -= group
    return total


def events(folder, name):
    with (folder / f"{name}-events.csv").open() as source:
        for e in csv.DictReader(source):
            yield e["event"], (int(e["epoch"]), int(e["camera"]), int(e["frame"])), \
                int(e["unix_us"]), int(e["detail"]), int(e["bytes"]), int(e["parity"])


def pipeline(folder, origin, left, right, end):
    """Follow a capture cohort. Count only the first accepted command per frame for percentiles."""
    frames, commands, accepted = {}, {}, []
    for kind, key, at, detail, size, parity in events(folder, "vehicle"):
        if kind == "encoded":
            require(key not in frames, f"frame number reused in {folder}")
            frames[key] = dict(capture=origin + detail, encoded=at, size=size, parity=parity)
        elif kind == "accepted" and at < end:
            accepted.append((key, detail, at))
            frames[key].setdefault("accepted", at)
        elif kind == "submitted":
            frames[key].update(submitted=at, charged=size)
    for kind, key, at, *_ in events(folder, "cloud"):
        if kind == "relay":
            # Forwarding streams concurrently with submission. Last observed relay
            # packet may follow decoding because a parity packet can arrive late.
            frames[key]["relay"] = max(at, frames[key].get("relay", 0))
    for kind, key, at, detail, *_ in events(folder, "console"):
        if kind == "command":
            commands[key, detail] = at
        elif kind in ("assembled", "decoded", "presented"):
            frames[key][kind] = at
    unmatched = 0
    returns = []
    for key, seq, at in accepted:
        sent = commands.get((key, seq))
        shown = frames[key].get("presented")
        # "command" is emitted just after the nonblocking QUIC enqueue.
        if sent is None or shown is None or shown > sent or shown > at:
            unmatched += 1
        elif left <= at < right:
            returns.append((at - sent)/1000)
    main = [f for (_, cam, _), f in frames.items() if cam == 0 and left <= f["capture"] < right]
    submitted = [f for f in main if "submitted" in f]
    out = dict(commands_accepted=len(accepted), unmatched=unmatched,
               command_path_p95_ms=quantile(returns, 95),
               media_bytes=sum(f["size"] for f in submitted),
               fec_bytes=sum(parity_bytes(f["size"], f["parity"]) for f in submitted),
               charged_bytes=sum(f["charged"] for f in submitted))
    for label in STAGES:
        samples = [(f[label] - f["capture"])/1000 for f in main if label in f]
        out[label+"_n"] = len(samples)
        out[label+"_p95_ms"] = quantile(samples, 95)
    return out


def hd_recovery_ms(frames, car_origin, console_origin, recovery, end):
    """First new primary HD picture actually presented inside the recovery window."""
    return next(((console_origin+f["us"]-recovery)/1000 for f in frames
                 if f["camera"] == 0 and f["height"] >= 720
                 and car_origin + f["capture_ms"]*1000 >= recovery
                 and recovery <= console_origin+f["us"] < end), None)


def audit(folder):
    row, _, _, meta = analyze(folder)
    origin, car = trace(folder / "vehicle.csv")
    console_origin, frames = trace(folder / "console.csv")
    with (folder / f"net-{row['link']}.csv").open() as source:
        zero = int(next(csv.DictReader(source))["origin_us"])
    start = zero + row["begin_ms"]*1000
    recovery = zero + row["end_ms"]*1000
    end = recovery + meta["post_ms"]*1000
    selected = [s for s in car if start <= origin + s["ms"]*1000 < end]
    stop = next((s for s in selected if s["mode"] == "Stopping"), None)
    flags = stop["stop_flags"] if stop else 0
    reasons = "+".join(name for bit, name in enumerate(REASONS) if flags & (1 << bit))
    fresh = [f for f in frames if f["camera"] == 0 and origin + f["capture_ms"]*1000 >= recovery]
    fps = None
    if fresh and console_origin + fresh[0]["us"] + 2_000_000 <= end:
        fps = sum(1 for f in fresh if f["epoch"] == fresh[0]["epoch"]
                  and f["us"] < fresh[0]["us"] + 2_000_000)/2
    path = pipeline(folder, origin, start, recovery, end)
    issues = targets(row)
    if (stop and not flags) or path["unmatched"] or not path["commands_accepted"]:
        issues.append("receipt")
    if any(s["echo_ms"] > 200 for s in car):
        issues.append("echo")
    if row["case"] == "reconnect" and fps is None:
        issues.append("recovery_window")
    if row["case"] == "refresh" and hd_recovery_ms(
            frames, origin, console_origin, recovery, end) is None:
        issues.append("hd_recovery")
    metrics = dict(case=row["case"], seed=row["seed"], reasons=reasons, post_fps_2s=fps,
                   max_lock_us=max(s["lock_us"] for s in car),
                   max_step_us=max(s["step_us"] for s in car),
                   max_echo_ms=max(s["echo_ms"] for s in car),
                   target_issues=",".join(issues))
    return {**row, **metrics}, dict(case=row["case"], seed=row["seed"], **path)


def jobs(folder, replay):
    env = json.loads((folder / "environment.json").read_text())
    require(bool(env.get("replay")) == replay, f"wrong experiment type in {folder}")
    names = env["jobs"]
    require(names and len(names) == len(set(names)), "missing or repeated jobs")
    for name in names:
        require(Path(name).name == name and name not in (".", ".."), "invalid run name")
        meta = json.loads((folder / name / "run.json").read_text())
        require(name == f"{meta['case']['id']}-{meta['seed']}" and bool(meta["replay"]) == replay,
                f"manifest mismatch in {name}")
        yield name, folder / name


def motion(before, after):
    old, new = dict(jobs(before, True)), dict(jobs(after, True))
    require(old.keys() == new.keys(), "replay seeds must match")
    rows = []
    for name in old:
        a, _, _, left = analyze(old[name])
        b, _, _, right = analyze(new[name])
        require(all(left[k] == right[k] for k in ("case", "stages", "link", "warm_ms", "post_ms")),
                f"network schedule mismatch in {name}")
        require(a["gap_ms"] > 0, "missing reference gap")
        change = 100 * (1 - b["gap_ms"]/a["gap_ms"])
        failed = bool(a["issues"] or b["issues"] or b["gap_ms"]*10 > a["gap_ms"]*7)
        rows.append(dict(case=a["case"], seed=a["seed"], before_ms=a["gap_ms"],
                         after_ms=b["gap_ms"], shorter_pct=change, before_fps=a["fps"],
                         after_fps=b["fps"], target_issues="replay" if failed else ""))
    return rows


def review(rows, stages, replay, titles):
    template = Path(__file__).with_name("lab_review.html").read_text()
    payload = json.dumps(dict(rows=rows, stages=stages, replay=replay, titles=titles),
                         ensure_ascii=False, allow_nan=False, separators=(",", ":"))
    return template.replace("__REVIEW_DATA__", payload.replace("<", r"\u003c"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sources", type=Path, nargs="+", help="closed-loop experiment folders")
    parser.add_argument("--motion", type=Path, nargs=2, metavar=("BEFORE", "AFTER"))
    parser.add_argument("--complete", action="store_true", help="require all 75 driving and 9 paired replay runs")
    parser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    rows, stages, seen, titles = [], [], set(), {}
    for source in args.sources:
        for case in tomllib.loads((source/"matrix.toml").read_text())["case"]:
            titles[case["id"]] = case["title"]
        for name, folder in jobs(source, False):
            require(name not in seen, f"duplicate job {name}")
            seen.add(name)
            row, path = audit(folder)
            rows.append(row)
            stages.append(path)
    replay = motion(*args.motion) if args.motion else []
    if args.complete:
        matrix = tomllib.loads((Path(__file__).resolve().parent.parent/"configs/lab.toml").read_text())
        expected = {f"{c['id']}-{s}" for c in matrix["case"] for s in matrix["seeds"]}
        expected |= {f"{c}-{s}" for c in FOCUS for s in range(404, 1011, 101)}
        require(seen == expected, "missing or unexpected driving tests")
        require({(r["case"], r["seed"]) for r in replay} ==
                {(c, s) for c in MOTION for s in matrix["seeds"]}, "incomplete replay")
    args.out.mkdir(parents=True, exist_ok=True)
    write_csv(args.out/"assessment.csv", rows)
    write_csv(args.out/"pipeline.csv", stages)
    if replay:
        write_csv(args.out/"motion.csv", replay)
    (args.out/"review.html").write_text(review(rows, stages, replay, titles))
    failed = [r for r in rows+replay if r["target_issues"]]
    for r in failed:
        print(r["case"], r["seed"], r["target_issues"])
    print(f"{len(rows)} closed-loop runs, {len(replay)} paired replays, {len(failed)} failed")
    return int(bool(failed))


if __name__ == "__main__":
    raise SystemExit(main())
