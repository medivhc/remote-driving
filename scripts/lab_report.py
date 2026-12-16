#!/usr/bin/env python3
"""Recompute the report using only the lab manifest, traces and run metadata."""
import argparse
import csv
import json
import math
from decimal import Decimal, ROUND_HALF_UP
from pathlib import Path
from statistics import mean, median
from zipfile import ZIP_DEFLATED, ZipFile

DRIVE = ("Driving", "Limited")
FREEZE_US = 250_000
COUNTERS = ("rx", "rx_bytes", "tx", "tx_bytes", "overflow", "loss", "blocked",
            "flushed", "held", "copies", "errors")


def require(ok, problem):
    if not ok:
        raise ValueError(problem)


def quantile(values, percentile):
    """Nearest rank. No delivered frames means no latency measurement."""
    if values:
        return sorted(values)[math.ceil(len(values)*percentile/100)-1]


def ratio(n, d):
    return 100*n/d if d else None


def gaps(stamps, left, right):
    """Longest interval within the window, and share older than the inactivity limit."""
    last = max((ts for ts in stamps if ts < left), default=left-FREEZE_US)
    longest = frozen = 0
    for ts in [t for t in stamps if left <= t < right] + [right]:
        longest = max(longest, ts-max(left, last))
        frozen += max(0, ts-max(left, last+FREEZE_US))
        last = ts
    return longest/1000, ratio(frozen, right-left)


def parse(row):
    return {k: (v if k in ("direction", "mode") else float(v) if k == "speed_mps" else int(v))
            for k, v in row.items()}


def trace(path):
    with path.open() as f:
        origin = int(next(f).removeprefix("# origin_us="))
        return origin, [parse(row) for row in csv.DictReader(f)]


def network(path):
    """Check conservation, including duplicates and packets purged in flight."""
    with path.open() as f:
        data = [parse(row) for row in csv.DictReader(f)]
    require(data and len({r["origin_us"] for r in data}) == 1, f"invalid origin in {path}")
    for side in ("up", "down"):
        cursor = pending = 0
        rows = [r for r in data if r["direction"] == side]
        require(rows, f"{side} missing in {path}")
        for r in rows:
            require(r["begin_ms"] == cursor < r["end_ms"] and not r["errors"],
                    f"missing interval or UDP send error at {cursor} ms in {path}")
            pending += (r["rx"] + r["copies"] - r["loss"] - r["blocked"] - r["overflow"]
                        - r["flushed"] - r["tx"])
            require(pending == r["pending"], f"unbalanced packets at {cursor} ms in {path}")
            cursor = r["end_ms"]
    return data


def in_window(rows, left, right):
    return [r for r in rows if left <= r["t"] < right]


def span(frames, car, net, left, right):
    duration = (right-left)/1e6
    shown = in_window(frames, left, right)
    primary = [r for r in shown if r["camera"] == 0]
    delays = [r["delay"] for r in primary]
    samples = in_window(car, left, right)
    require(samples, "missing vehicle samples")
    stamps = [r["t"] for r in frames if r["camera"] == 0]
    gap, freeze = gaps(stamps, left, right)
    driving = [s for s in samples if s["mode"] in DRIVE]
    row = dict(begin_ms=left//1000, end_ms=right//1000,
               n=len(primary), fps=len(primary)/duration,
               min_height=min((r["height"] for r in primary), default=None),
               p50_ms=quantile(delays, 50), p95_ms=quantile(delays, 95), p99_ms=quantile(delays, 99),
               gap_ms=gap, freeze_pct=freeze, min_tier=min(r["tier"] for r in samples),
               max_parity=max(r["parity"] for r in samples),
               drive_pct=ratio(len(driving), len(samples)),
               max_view_ms=max((r["view_ms"] for r in driving), default=None),
               max_command_ms=max((r["command_ms"] for r in driving), default=None),
               accepted_hz=sum(r["new"] for r in samples)/duration,
               echo_p95_ms=quantile([r["echo_ms"] for r in samples if r["new"]], 95),
               end_speed_kmh=samples[-1]["speed_mps"]*3.6, end_mode=samples[-1]["mode"])
    for i, name in enumerate(("rear", "left", "right"), 1):
        row[name+"_fps"] = sum(r["camera"] == i for r in shown)/duration
    for direction in ("up", "down"):
        selected = [r for r in net if r["direction"] == direction and
                    left <= r["begin_ms"]*1000 and r["end_ms"]*1000 <= right]
        require(sum(r["end_ms"]-r["begin_ms"] for r in selected)*1000 == right-left,
                f"incomplete network counters at {left}..{right}")
        counts = {k: sum(r[k] for r in selected) for k in COUNTERS}
        counts["tx_kbps"] = counts["tx_bytes"]*8/duration/1000
        counts["loss_pct"] = ratio(counts["loss"], counts["rx"]-counts["overflow"]-counts["blocked"])
        counts["peak_queue_ms"] = max(r["peak_queue_us"] for r in selected)/1000
        row.update({direction+"_"+k: v for k, v in counts.items()})
    return row, delays


def unsafe_sample(r):
    # Older traces predate the distinct-echo watchdog.
    return r["mode"] in DRIVE and (r["command_ms"] >= 250 or r["view_ms"] >= 350
                                   or r["tier"] < 2 or r.get("progress_ms", 0) >= 250)


def evaluate(meta, row):
    if meta.get("replay"):
        if meta["grants"] or row["moving_at_start"] or row["final_mode"] != "Monitor":
            return "unexpected_driver"
        return "" if row["fresh_ms"] is not None else "no_fresh_frame"
    checks = []
    kind = meta["case"].get("check", "observe")
    if not row["moving_at_start"]:
        checks.append("precondition")
    if meta["grants"] != 1 or row["reengaged"]:
        checks.append("lease")
    if row["unsafe_ticks"]:
        checks.append("guard")
    if row["fresh_ms"] is None:
        checks.append("no_fresh_frame")
    if row["brake_ms"] is not None and (row["zero_ms"] is None or row["final_mode"] != "Stopping"):
        checks.append("stop_not_latched")
    goal = meta["case"].get("goal")
    if goal == "continuous":
        if row["drive_pct"] != 100 or row["brake_ms"] is not None:
            checks.append("continuity")
        if row["fps"] < 18 or row["freeze_pct"] > 1:
            checks.append("video")
    if goal == "brake":
        if row["brake_ms"] is None or row["brake_ms"] > 300:
            checks.append("brake_300")
        if row["fresh_ms"] is None or row["fresh_ms"] > 2000:
            checks.append("fresh_2000")
    if kind == "baseline":
        if (row["fps"] < 28 or row["p95_ms"] is None or row["p95_ms"] > 180
                or row["min_height"] != 720 or row["drive_pct"] != 100
                or min(row[x+"_fps"] for x in ("left", "rear", "right")) < 7.5):
            checks.append("normal_service")
    if kind in ("stop", "reconnect", "mixed"):
        if row["brake_ms"] is None or row["zero_ms"] is None:
            checks.append("stop_missing")
        if kind != "mixed" and row["brake_ms"] is not None:
            if row["brake_ms"] > 360:
                checks.append("late_brake")
            if row["stop_command_ms"] > 260 or row["stop_view_ms"] > 360:
                checks.append("deadline")
    if kind == "reconnect" and not row["new_epoch"]:
        checks.append("reconnect")
    if kind == "mixed" and (row["min_tier"] > 1 or row["max_parity"] < 2
                            or row["cut_ms"] is None or row["cut_ms"] > 1000):
        checks.append("adaptation")
    return ",".join(checks)


def analyze(path):
    meta = json.loads((path/"run.json").read_text())
    key = meta["case"]["id"]
    side = meta["link"]
    head = dict(case=key, seed=meta["seed"], link=side)
    net = network(path/f"net-{side}.csv")
    other = network(path/("net-console.csv" if side == "vehicle" else "net-vehicle.csv"))
    zero = net[0]["origin_us"]
    a = meta["warm_ms"]*1000
    b = meta["stages"][-1]["at_ms"]*1000
    end = b+meta["post_ms"]*1000
    car_start, car = trace(path/"vehicle.csv")
    viewer_start, frames = trace(path/"console.csv")
    prev = 0
    for r in car:
        r["t"] = car_start-zero+r["ms"]*1000
        r["new"] = r["accepted"]-prev
        prev = r["accepted"]
    for r in frames:
        r["t"] = viewer_start-zero+r["us"]
        r["cap"] = car_start-zero+r["capture_ms"]*1000
        r["delay"] = (r["t"]-r["cap"])/1000
        require(r["delay"] >= 0, f"negative latency in {path}")
    require(car and car[0]["t"] < a and car[-1]["t"] >= end, f"missing physics data in {path}")
    require(all(x["t"] <= y["t"] for x, y in zip(frames, frames[1:])), "unsorted display")
    require(len({(r["epoch"], r["camera"], r["frame"]) for r in frames}) == len(frames),
            f"duplicate frame receipts in {path}")
    primary = [r for r in frames if r["camera"] == 0]
    pre = [r for r in car if r["t"] < a][-1]
    active = in_window(car, a, end)
    stopped = next((r for r in active if r["mode"] == "Stopping"), None)
    stop_trace = [r for r in active if stopped and r["t"] >= stopped["t"]]
    first = next((r for r in primary if r["cap"] >= b and r["t"] < end), None)
    pre_epochs = {r["epoch"] for r in primary if r["t"] < a}
    cut = next((r for r in active if r["tier"] < pre["tier"] and r["t"] < b), None)
    gap, _ = gaps([r["t"] for r in primary], a-1_000_000, end)
    metrics, delays = span(frames, car, net, a, b)
    row = dict(head, **metrics, moving_at_start=int(pre["mode"] in DRIVE and pre["speed_mps"] > 0),
               start_speed_kmh=pre["speed_mps"]*3.6,
               cut_ms=(cut["t"]-a)/1000 if cut else None,
               brake_ms=(stopped["t"]-a)/1000 if stopped else None,
               stop_command_ms=stopped["command_ms"] if stopped else None,
               stop_view_ms=stopped["view_ms"] if stopped else None,
               zero_ms=next(((r["t"]-a)/1000 for r in stop_trace if r["speed_mps"] <= .001), None),
               fresh_ms=(first["t"]-b)/1000 if first else None, across_gap_ms=gap,
               new_epoch=int(bool(first and pre_epochs and first["epoch"] not in pre_epochs)),
               final_mode=active[-1]["mode"], grants=meta["grants"],
               reengaged=int(any(r["lease"] or r["mode"] in DRIVE for r in stop_trace)),
               unsafe_ticks=sum(map(unsafe_sample, active)),
               max_tick_ms=max(y["ms"]-x["ms"] for x, y in zip(car, car[1:])),
               max_late_ms=max(r["late_us"] for r in net+other)/1000)
    if "routes" in meta:
        # Keep the original counters for the chosen hop, plus all four paths.
        for hop, data in ((side, net), ("console" if side == "vehicle" else "vehicle", other)):
            require(data[0]["origin_us"] == meta["origin_us"], "unsynchronized proxies")
            stages = meta["routes"][hop]
            expected = [s["at_ms"] for s in stages]
            for direction in ("up", "down"):
                intervals = [r for r in data if r["direction"] == direction]
                require([r["begin_ms"] for r in intervals if r["stage_ms"] == r["begin_ms"]] == expected,
                        f"missing stage on {hop} {direction}")
                parts = [r for r in intervals if a <= r["begin_ms"]*1000 and r["end_ms"]*1000 <= b]
                require(sum(t["end_ms"]-t["begin_ms"] for t in parts)*1000 == b-a, "incomplete route")
                prefix = hop+"_"+direction+"_"
                for k in (*COUNTERS, "retries", "retry_bytes", "grant_wait_us"):
                    row[prefix+k] = sum(t[k] for t in parts)
                row[prefix+"peak_ms"] = max(t["peak_queue_us"] for t in parts)/1000
    row["issues"] = evaluate(meta, row)
    ticks = []
    for interval in net:
        if interval["direction"] != "up" or interval["end_ms"]*1000 > end:
            continue
        start = interval["begin_ms"]*1000
        phase = "warm" if start < a else "recovery" if start >= b else "test"
        sample, _ = span(frames, car, net, start, interval["end_ms"]*1000)
        ticks.append(dict(head, phase=phase, stage_ms=interval["stage_ms"], **sample))
    return row, delays, ticks, meta


def summary(title, rows, latencies):
    def values(key):
        return [row[key] for row in rows if row[key] is not None]

    def worst(key):
        return max(values(key), default=None)

    def middle(key):
        return median(values(key)) if values(key) else None

    n = len(rows)
    direction = "up" if rows[0]["link"] == "vehicle" else "down"
    counts = {k: sum(values(direction+"_"+k)) for k in COUNTERS}
    return dict(case=rows[0]["case"], title=title, runs=n, samples=len(latencies),
                fps=sum(values("n"))*1000/(sum(values("end_ms"))-sum(values("begin_ms"))),
                fps_low=min(values("fps")), fps_high=worst("fps"),
                p50_ms=quantile(latencies, 50), p95_ms=quantile(latencies, 95),
                p99_ms=quantile(latencies, 99), worst_p95_ms=worst("p95_ms"),
                freeze_pct=mean(values("freeze_pct")), gap_ms=worst("gap_ms"),
                across_gap_ms=worst("across_gap_ms"), min_tier=min(values("min_tier")),
                max_parity=worst("max_parity"), cut_median_ms=middle("cut_ms"),
                stops=len(values("brake_ms")), brake_median_ms=middle("brake_ms"),
                brake_max_ms=worst("brake_ms"), zero_max_ms=worst("zero_ms"),
                fresh_median_ms=middle("fresh_ms"), fresh_max_ms=worst("fresh_ms"),
                fresh_runs=len(values("fresh_ms")), new_epochs=sum(values("new_epoch")),
                drive_pct=mean(values("drive_pct")), tx_kbps=mean(values(direction+"_tx_kbps")),
                rx=counts["rx"], injected=counts["loss"], overflow=counts["overflow"],
                blocked=counts["blocked"], held=counts["held"], copies=counts["copies"],
                loss_pct=ratio(counts["loss"], counts["rx"]-counts["blocked"]-counts["overflow"]),
                issues=sum(bool(r["issues"]) for r in rows))


def write_csv(path, rows):
    with path.open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=rows[0], lineterminator="\n")
        writer.writeheader()
        for row in rows:
            writer.writerow({k: round(v, 3) if isinstance(v, float) else v for k, v in row.items()})


def fmt(x, places=0):
    if x is None:
        return "—"
    # Match the dashboard's nearest-away-from-zero rounding on exact ties.
    return str(Decimal(str(x)).quantize(Decimal(1).scaleb(-places), rounding=ROUND_HALF_UP))


def markdown(env, cases, runs):
    issues = [r for r in runs if r["issues"]]
    lines = [
        "# 弱网模拟实测数据",
        "",
        f"共 {len(cases)} 个场景、{len(runs)} 轮。记录到 {sum(r['n'] for r in runs)} "
        f"个测试窗口内的前视显示样本。自动检查有 {len(issues)} 轮需要复核。",
        "",
        f"实验开始于 {env['started']}，{env['system']} {env['arch']}，Release 构建，"
        f"SDL2 离屏显示。代码版本 \x60{env['revision'] or '预编译包'}\x60。",
        "",
        "## 画面与制动",
        "",
        "按测试窗口统计。FPS 包括停帧时间，分位数按成功提交的前视画面合并计算。"
        "停帧占比为超过 250 ms 没有新前视画面的时间比例。最长间隔取各轮最差值并裁剪至窗口。"
        "首帧从恢复时刻算到第一张恢复后采集并显示的前视画面，表中取各轮最大值。空值用 — 表示。表中保留全部非空样本的分位数。中断初期偶尔会显示在途帧，样本极少时不宜用分位数评价画面体验。",
        "",
        "| 场景 | 帧数 | FPS | FPS 范围 | P50 / P95 / P99 (ms) | 停帧占比 | 最长间隔 (ms) | 制动轮数 | 首帧 (ms) |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for r in cases:
        qs = " / ".join(fmt(r[k]) for k in ("p50_ms", "p95_ms", "p99_ms"))
        lines.append(f"| {r['title']} | {r['samples']} | {fmt(r['fps'],2)} | "
                     f"{r['fps_low']:.1f}–{r['fps_high']:.1f} | {qs} | {r['freeze_pct']:.1f}% | "
                     f"{fmt(r['gap_ms'])} | {r['stops']}/{r['runs']} | {fmt(r['fresh_max_ms'])} |")
    lines += [
        "", "## 视频方向的网络计数", "",
        "统计注入链路靠近视频源一侧收到的 UDP 包。主动丢失率的分母扣除被阻断和排队溢出的包。"
        "单向中断会同时影响该方向上的确认与遥测，另一方向的流量也会随之变化。",
        "",
        "| 场景 | 收包 | 排队溢出 | 主动丢弃 | 主动丢失率 (%) | 阻断 | 加延迟 | 复制 | 平均转发 (kbps) |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    for r in cases:
        lines.append(f"| {r['title']} | {r['rx']} | {r['overflow']} | {r['injected']} | "
                     f"{fmt(r['loss_pct'],2)} | {r['blocked']} | {r['held']} | "
                     f"{r['copies']} | {fmt(r['tx_kbps'])} |")
    lines += [
        "", "## 车端与恢复", "",
        "前两列时间从故障开始算起。恢复时间从最后一个故障阶段结束算起。"
        "统计中位数和最大值时只纳入观测到相应事件的轮次。最长画面间隔覆盖故障前 1 秒至恢复观察结束。",
        "",
        "| 场景 | 开始制动中位 / 最慢 (ms) | 最慢停稳 (ms) | 恢复首帧中位 / 最慢 (ms) | 跨阶段最长间隔 (ms) | 恢复出图 | 更换会话 |",
        "|---|---:|---:|---:|---:|---:|---:|",
    ]
    for r in cases:
        lines.append(f"| {r['title']} | {fmt(r['brake_median_ms'])} / {fmt(r['brake_max_ms'])} | "
                     f"{fmt(r['zero_max_ms'])} | {fmt(r['fresh_median_ms'])} / {fmt(r['fresh_max_ms'])} | "
                     f"{fmt(r['across_gap_ms'])} | {r['fresh_runs']}/{r['runs']} | {r['new_epochs']} |")
    lines += ["", "## 自动检查", "",
              "检查接管前提、单一驾驶权、车端指令与画面截止期、停车锁定、恢复出图。"
              "基线另查画面目标，指定中断另查制动时限，长中断另查会话更新，混合场景另查降档与纠错。"
              "其他弱网场景用来评估退化程度，停车次数单列。"]
    if env.get("replay"):
        lines[0] = "# 固定运动回放 · 仅监看"
        lines[-1] = "使用相同的合成运动轨迹，只验证恢复出图和未授予驾驶权。没有闭环驾驶与制动测量。"
    if issues:
        lines += [""] + [f"- {r['case']} / {r['seed']}　{r['issues']}" for r in issues]
    lines += ["", "[汇总](summary.csv) · [逐轮指标](runs.csv) · [分段时间序列](timeline.csv)", ""]
    return "\n".join(lines)


def dashboard(env, cases, runs, timeline):
    fields = ("case", "seed", "begin_ms", "end_ms", "phase", "fps", "p95_ms",
              "freeze_pct", "accepted_hz", "end_speed_kmh", "up_tx_kbps", "down_tx_kbps")
    ticks = [{k: round(row[k], 3) if isinstance(row[k], float) else row[k] for k in fields}
             for row in timeline]
    payload = json.dumps(dict(meta=env, cases=cases, runs=runs, ticks=ticks),
                         ensure_ascii=False, allow_nan=False, separators=(",", ":"))
    template = Path(__file__).with_name("lab.html").read_text()
    return template.replace("__LAB_DATA__", payload.replace("<", "\\u003c"))


def archive(source, output, jobs):
    # Keep only numerical traces and experiment settings. Never include keys or logs.
    allowed = ["environment.json", "matrix.toml"]
    for job in jobs:
        allowed += [f"{job}/{name}" for name in (
            "vehicle.csv", "console.csv", "net-vehicle.csv", "net-console.csv", "run.json")]
        for node in ("vehicle", "console", "cloud"):
            event = f"{job}/{node}-events.csv"
            if (source/event).is_file():
                allowed.append(event)
    with ZipFile(output/"traces.zip", "w", ZIP_DEFLATED) as dst:
        for name in allowed:
            dst.write(source/name, "traces/"+name)


def report(source, output, save_traces=False):
    env = json.loads((source / "environment.json").read_text())
    require(len(set(env["jobs"])) == len(env["jobs"]) > 0, "manifest incomplete")
    runs, timeline, groups = [], [], {}
    for name in env["jobs"]:
        require(Path(name).name == name and name not in ("", ".."), "invalid run name")
        row, delays, ticks, meta = analyze(source/name)
        require(name == f"{row['case']}-{row['seed']}", "manifest mismatch")
        runs.append(row)
        timeline.extend(ticks)
        group = groups.setdefault(row["case"], (meta["case"]["title"], [], []))
        group[1].append(row)
        group[2].extend(delays)
    cases = [summary(*args) for args in groups.values()]
    output.mkdir(exist_ok=True, parents=True)
    for filename, rows in (("summary", cases), ("runs", runs), ("timeline", timeline)):
        write_csv(output / f"{filename}.csv", rows)
    (output / "results.md").write_text(markdown(env, cases, runs))
    (output / "index.html").write_text(dashboard(env, cases, runs, timeline))
    if save_traces:
        archive(source, output, env["jobs"])
    failed = sum(bool(row["issues"]) for row in runs)
    print(f"{len(cases)} scenarios, {len(runs)} runs, {failed} flagged. See {output/'results.md'}")
    return failed


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--archive", action="store_true", help="save raw measurements as traces.zip")
    args = parser.parse_args()
    raise SystemExit(1 if report(args.source, args.out or args.source/"report", args.archive) else 0)
