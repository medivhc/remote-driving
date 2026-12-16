#!/usr/bin/env python3
"""Run a local five-process QUIC lab serially. Python 3.11+, no pip packages."""
import argparse
import json
import math
import os
import platform
import re
import shutil
import socket
import subprocess
import time
import radio
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = Path("bin") if (ROOT / "bin/cloud").exists() else Path("target/release")
SIDES = radio.SIDES


def now():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def port_addresses():
    with socket.socket(type=socket.SOCK_DGRAM) as a, socket.socket(type=socket.SOCK_DGRAM) as b, \
            socket.socket(type=socket.SOCK_DGRAM) as c:
        for sock in a, b, c:
            sock.bind(("127.0.0.1", 0))
        return {key: f"127.0.0.1:{sock.getsockname()[1]}"
                for key, sock in zip(("cloud", *SIDES), (a, b, c))}


def schedule(matrix, case, side):
    base = matrix[side]
    stages = [dict(base, at_ms=0)]
    if side == case.get("link", "vehicle"):
        start = matrix["warm_ms"]
        for phase in case["phases"]:
            duration = phase["ms"]
            if not isinstance(duration, int) or duration <= 0 or "at_ms" in phase:
                raise ValueError("phases need a positive ms duration and no at_ms")
            patch = {k: v for k, v in phase.items() if k != "ms"}
            stages.append(dict(base | patch, at_ms=start))
            start += duration
        stages.append(dict(base, at_ms=start))
    return stages


def proxy_config(stages, listen, upstream, seed, origin_us=None):
    text = f'listen = "{listen}"\nupstream = "{upstream}"\nseed = {seed}\n'
    if origin_us is not None:
        text += f"origin_us = {origin_us}\n"
    for stage in stages:
        text += "\n[[stages]]\n"
        for key, value in stage.items():
            if not re.fullmatch("[a-z_]+", key) or not isinstance(value, (bool, int, float)):
                raise ValueError(f"bad network parameter {key}")
            text += f"{key} = {json.dumps(value, allow_nan=False)}\n"
    return text


@contextmanager
def processes(path, *, replay=False, events=False):
    children = []
    env = dict(os.environ, SDL_VIDEODRIVER="dummy", RUST_LOG="info", NO_COLOR="1")
    for key in ("RD_ADDRESS", "RD_LAB_TRACE", "RD_LAB_EVENTS", "RD_REPLAY"):
        env.pop(key, None)

    def launch(name, program, cfg, *flags, address=None, ready=None):
        params = env.copy()
        if address:
            params["RD_ADDRESS"] = address
        if events and program in ("cloud", "vehicle", "console"):
            params["RD_LAB_EVENTS"] = str(path / f"{name}-events.csv")
        if replay and program == "vehicle":
            params["RD_REPLAY"] = "1"
        if program != "cloud":
            params["RD_LAB_TRACE"] = str(path / f"{name}.csv")
        log = path / f"{name}.log"
        with log.open("x") as stream:
            child = subprocess.Popen([BIN / program, cfg, *flags], stdout=stream,
                                     stderr=subprocess.STDOUT, env=params)
        children.append(child)
        deadline = time.monotonic()+5
        while ready and ready not in log.read_text(errors="replace"):
            if child.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError(f"{name} failed to start, see {log}")
            time.sleep(.02)
        return child

    try:
        yield launch
        if any(child.poll() is not None for child in children[:-1]):
            raise RuntimeError(f"background service exited in {path}")
    finally:
        for child in reversed(children):
            if child.poll() is None:
                child.terminate()
        for child in children:
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def run(matrix, case, seed, path, *, replay=False, events=False):
    path.mkdir()
    addresses = port_addresses()
    side = case.get("link", "vehicle")
    synchronized = matrix.get("synchronized", False)
    routes = (radio.schedules(matrix, case, seed) if synchronized else
              {hop: schedule(matrix, case, hop) for hop in SIDES})
    timeline = routes[side]
    post = case.get("post_ms", matrix["post_ms"])
    duration = math.ceil((timeline[-1]["at_ms"] + post) / 1000) + 1
    meta = dict(case=case, seed=seed, link=side, warm_ms=matrix["warm_ms"], post_ms=post,
                stages=timeline, started=now(), replay=replay, events=events)
    for app in ("cloud", *SIDES):
        # Avoid competing with other sessions for the fixed metrics ports.
        cfg = Path(f"configs/{app}.toml").read_text()
        (path / f"{app}.toml").write_text(re.sub(r"(?m)^metrics\s*=.*$", "", cfg))
    with processes(path, replay=replay, events=events) as start:
        start("cloud", "cloud", path / "cloud.toml", address=addresses["cloud"],
              ready="relay listening")
        origin_us = time.time_ns()//1000 if synchronized else None
        if synchronized:
            meta.update(routes=routes, origin_us=origin_us)
        for hop in SIDES:
            cfg = path / f"net-{hop}.toml"
            hop_seed = seed if hop == ("vehicle" if synchronized else side) else seed ^ 0x40000000
            cfg.write_text(proxy_config(routes[hop], addresses[hop],
                                        addresses["cloud"], hop_seed, origin_us))
            start("net-"+hop, "netem", cfg, ready="proxy ready")
        start("vehicle", "vehicle", path / "vehicle.toml", address=addresses["vehicle"],
              ready="vehicle online")
        console = start("console", "console", path / "console.toml", *([] if replay else ["--demo"]), "--seconds",
                        str(duration), address=addresses["console"])
        if console.wait(timeout=duration+6) != 0:
            raise RuntimeError(f"console failed in {path}")
    log = (path / "vehicle.log").read_text()
    if any("lab trace" in f.read_text() or "panicked" in f.read_text() for f in path.glob("*.log")):
        raise RuntimeError(f"vehicle trace incomplete in {path}")
    meta.update(grants=log.count("lease granted"), finished=now())
    (path / "run.json").write_text(json.dumps(meta, ensure_ascii=False, indent=2)+"\n")


def select(matrix, requested, seeds):
    cases = {c["id"]: c for c in matrix["case"]}
    if (len(cases) != len(matrix["case"]) or not cases or
            any(not re.fullmatch("[a-z][a-z0-9_]*", key) for key in cases)):
        raise ValueError("need distinct lower-case case identifiers")
    if not seeds or len(set(seeds)) != len(seeds) or any(not 0 <= s < 2**63 for s in seeds):
        raise ValueError("invalid or repeated seeds")
    if set(requested) - cases.keys() or len(set(requested)) != len(requested):
        raise ValueError(f"choose distinct cases from {', '.join(cases)}")
    chosen = [cases[k] for k in requested or cases]
    for c in chosen:
        if (c.get("link", "vehicle") not in SIDES or not c["phases"]
                or c.get("check", "observe") not in ("observe", "baseline", "stop", "reconnect", "mixed")
                or c.get("post_ms", matrix["post_ms"]) < 1000 or matrix["warm_ms"] < 2000):
            raise ValueError(f"invalid scenario {c['id']}")
        if matrix.get("synchronized"):
            if (c.get("goal") not in ("observe", "continuous", "brake", "baseline")
                    or c.get("goal") == "brake" and c.get("check") != "stop"
                    or c.get("goal") == "baseline" and c.get("check") != "baseline"):
                raise ValueError("missing or inconsistent radio goal")
            for stages in radio.schedules(matrix, c, seeds[0]).values():
                proxy_config(stages, "a", "b", seeds[0])
        else:
            for side in SIDES:
                proxy_config(schedule(matrix, c, side), "a", "b", seeds[0])
    return [(case, seed) for seed in seeds for case in chosen]


def environment():
    def read(name):
        file = Path("/sys/fs/cgroup") / name
        return file.read_text().strip() if file.exists() else None
    def get(*cmd):
        r = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
        return r.stdout.strip() if r.returncode == 0 else None
    git = (ROOT/".git").exists() and shutil.which("git")
    switches = ("RD_PACING", "RD_AUX_SHED", "RD_FEC", "RD_FAST_KEY", "RD_HOP_CC", "RD_CLOUD_SHAPE", "RD_INTERLEAVE", "RD_MOBILE_CC", "RD_IDR_PACING", "RD_IDR_FEC", "RD_OBSERVER_PREVIEW")
    return dict(started=now(), tuning={k: os.environ[k] for k in switches if k in os.environ}, system=platform.freedesktop_os_release().get("PRETTY_NAME"),
                arch=platform.machine(), python=platform.python_version(), cpu_max=read("cpu.max"),
                memory_max=read("memory.max"), build="release", sdl="dummy",
                rust=get("rustc", "--version") if shutil.which("rustc") else None,
                revision=get("git", "rev-parse", "HEAD") if git else None,
                dirty=bool(get("git", "status", "--porcelain")) if git else None)


def main():
    os.chdir(ROOT)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cases", nargs="*")
    parser.add_argument("--matrix", type=Path, default=Path("configs/lab.toml"))
    parser.add_argument("--seed", type=int, action="append")
    parser.add_argument("--out", type=Path)
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--replay", action="store_true", help="drive only the synthetic camera clock, never request control")
    parser.add_argument("--events", action="store_true", help="collect event traces from all endpoints")
    parser.add_argument("--archive", action="store_true", help="include raw traces.zip in report")
    opts = parser.parse_args()
    matrix = radio.read_matrix(opts.matrix)
    jobs = select(matrix, opts.cases, opts.seed or matrix["seeds"])
    if opts.list:
        for c in matrix["case"]:
            print(c["id"], c["title"])
        return
    if BIN != Path("bin"):
        subprocess.run(["scripts/build.sh"], check=True)
    if not Path("certs/ca.pem").exists():
        subprocess.run(["scripts/certs.sh"], check=True)
    dest = opts.out or Path("logs") / time.strftime("lab-%Y%m%d-%H%M%S", time.gmtime())
    dest.mkdir(parents=True)
    shutil.copyfile(opts.matrix, dest / "matrix.toml")
    names = [f"{c['id']}-{s}" for c, s in jobs]
    meta = dict(environment(), jobs=names, replay=opts.replay, events=opts.events)
    (dest / "environment.json").write_text(json.dumps(meta, indent=2)+"\n")
    print("Evidence:", dest, flush=True)
    for i, ((case, seed), name) in enumerate(zip(jobs, names), 1):
        print(f"{now()} [{i}/{len(jobs)}] {name}", flush=True)
        run(matrix, case, seed, dest / name, replay=opts.replay, events=opts.events)
    print("Completed at", now(), flush=True)
    from lab_report import report
    if report(dest, dest/"report", opts.archive):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
