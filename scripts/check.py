#!/usr/bin/env python3
"""Run reproducible black-box checks with actual QUIC, H.264 and SDL2 offscreen."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import time
from contextlib import contextmanager

ROOT = Path(__file__).resolve().parent.parent
os.chdir(ROOT)
BIN = Path("bin") if Path("bin/cloud").exists() else Path("target/release")
BASE = Path("logs") / time.strftime("check-%Y%m%d-%H%M%S", time.gmtime())
ENV = dict(os.environ, SDL_VIDEODRIVER="dummy", RUST_LOG="info")
ENV.pop("RD_ADDRESS", None)


def expect(condition, message):
    if not condition:
        raise RuntimeError(f"{message} (logs in {BASE})")


@contextmanager
def scenario(label, profile="normal"):
    directory = BASE / label
    directory.mkdir(parents=True)
    children = []

    def start(program, *args, log=None, proxy=False):
        file = directory / ((log or program) + ".log")
        env = dict(ENV)
        if label == "slow_observer" and program == "cloud":
            env["RD_OBSERVER_PREVIEW"] = "1"
        if proxy:
            env["RD_ADDRESS"] = "127.0.0.1:5543" if proxy is True else proxy
        with file.open("w") as output:
            process = subprocess.Popen([BIN / program, *args], stdout=output,
                                       stderr=subprocess.STDOUT, env=env)
        children.append(process)
        return process

    try:
        start("cloud", "configs/cloud.toml")
        start("netem", f"configs/{profile}.toml")
        time.sleep(.25)
        start("vehicle", "configs/vehicle.toml", proxy=True)
        time.sleep(.65)
        expect(all(p.poll() is None for p in children), "startup failed or port busy")
        yield directory, start
        expect(all(p.poll() is None for p in children[:3]), "background process stopped")
    finally:
        for child in children:
            if child.poll() is None:
                child.terminate()
        for child in children:
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()


def check(label, profile, seconds, *args):
    with scenario(label, profile) as (path, launch):
        primary = launch("console", "configs/console.toml", "--demo", "--seconds",
                         str(seconds), "--screenshot", path / "panel.bmp", *args)
        if label == "slow_observer":
            proxy = launch("netem", "configs/slow-observer.toml", log="slow-net")
            time.sleep(1.9)
            observer = launch("console", "configs/observer.toml", "--headless", "--seconds",
                              "5", log="slow-viewer", proxy="127.0.0.1:5553")
            expect(observer.wait(timeout=8) == 0 and proxy.poll() is None, "observer failed")
            other = (path / "slow-viewer.log").read_text()
            preview = next(line for line in other.splitlines() if line.startswith("SUMMARY"))
            print("  slow link", preview, flush=True)
            expect("stream ready" in other and "lease acquired" not in other
                   and "observer preview enabled" in (path / "cloud.log").read_text()
                   and int(re.search(r"frames=\[(\d+)", preview)[1]) >= 5,
                   "slow observer did not display preview frames")
            expect(primary.poll() is None and "mode=Stopping" not in (path / "vehicle.log").read_text(),
                   "driver stopped while the observer was attached")
        if label == "exclusive":
            time.sleep(1.9)
            observer = launch("console", "configs/observer.toml", "--headless",
                              "--seconds", "3", "--demo", log="observer")
            expect(observer.wait(timeout=6) == 0, "second controller failed")
            other = (path / "observer.log").read_text()
            expect("lease busy" in other and "lease acquired" not in other, "two owners")
        if label == "identity":
            bad = (Path("configs/observer.toml").read_text()
                   .replace('name = "observer"', 'name = "console"'))
            (path / "identity.toml").write_text(bad)
            rejected = launch("console", path / "identity.toml", "--headless",
                              "--seconds", "2", log="denied")
            expect(rejected.wait(timeout=5) == 0, "identity test failed")
            expect("certificate mismatch" in (path / "cloud.log").read_text()
                   and "stream ready" not in (path / "denied.log").read_text(),
                   "mismatched client pin accepted")
        expect(primary.wait(timeout=seconds+4) == 0, "console error")
        output = (path / "console.log").read_text()
        vehicle = (path / "vehicle.log").read_text()
        summary = next(line for line in output.splitlines() if line.startswith("SUMMARY"))
        print(label, summary, flush=True)
        expect("mode=Driving" in output and output.count("lease acquired") == 1,
               "expected one driving session")
        if label == "slow_observer":
            expect("mode=Driving" in summary
                   and float(re.search(r"main_fps=([0-9.]+)", summary)[1]) >= 25,
                   "slow observer degraded the driver")
        if label in ("identity", "exclusive"):
            expect("mode=Driving" in summary, "primary drive was interrupted")
        if label == "baseline":
            fps = float(re.search(r"main_fps=([0-9.]+)", summary)[1])
            p95 = int(re.search(r"p95_ms=(\d+)", summary)[1])
            views = list(map(int, re.search(r"frames=\[(.*?)\]", summary)[1].split(",")))
            expect(fps >= 28 and min(views) >= 90 and 0 < p95 <= 180
                   and "mode=Driving" in summary, "baseline below target")
        elif label in ("freeze", "outage", "weak", "reconnect"):
            expect("mode=Stopping speed_cms=0" in summary, "failed to stop")
            detail = next(line for line in vehicle.splitlines() if "mode=Stopping" in line)
            print(" ", detail, flush=True)
            if label == "freeze":
                expect("freeze display" in output and
                       int(re.search(r"view_ms=(\d+)", detail)[1]) >= 350, "bad freeze stop")
            if label == "outage":
                age = int(re.search(r"command_age_ms=(\d+)", detail)[1])
                view = int(re.search(r"view_ms=(\d+)", detail)[1])
                expect(age <= 260 and (age >= 250 or view >= 350),
                       "neither watchdog nor display deadline met")
            if label in ("weak", "outage", "reconnect"):
                expect("live=false" in output, "blackout missing")
                # Offline samples contain the last known telemetry, not a new state.
                after = output.rsplit("live=false", 1)[1].partition("\n")[2]
                counts = [int(v) for v in re.findall(r"frames=\[(\d+)", after)]
                expect("live=true" in after and len(counts)>1 and counts[-1]>counts[0],
                       "video did not resume")
                vehicle_after_stop = vehicle.partition("mode=Stopping")[2]
                expect("mode=Driving" not in after and "mode=Driving" not in vehicle_after_stop
                       and "lease granted" not in vehicle_after_stop, "automatic restart")
            if label == "reconnect":
                epochs = re.findall(r"stream ready epoch=(\d+)", output)
                expect(len(set(epochs)) >= 2, "expected a new QUIC session")
                expect("vehicle offline" in output and "mode=Stopping" in after,
                       "vehicle did not reconnect in the stopped state")
            if label == "weak":
                expect("tier=1" in vehicle and "parity=2" in vehicle, "no downgrade or FEC")
                samples = [(int(ms), int(n)) for ms, n in
                           re.findall(r"sample ms=(\d+).*?frames=\[(\d+)", output)]
                for low, high in [(10500, 14400), (15000, 18400)]:
                    seen = [n for ms,n in samples if low <= ms <= high]
                    expect(len(seen) >= 2 and seen[-1] > seen[0],
                           f"main view stalled between {low} and {high} ms")
                    print(f"  {low}..{high} ms: {seen[-1]-seen[0]} new primary frames")
                stage_time = re.search(r"elapsed=(\d+) stage=Stage \{ at_ms: 6500",
                                       (path / "netem.log").read_text())
                cuts = [int(s) for s in re.findall(r"adapt now=(\d+) tier=[0-3]", vehicle)]
                expect(stage_time and any(0<=t-int(stage_time[1])<=1000 for t in cuts),
                       "did not reduce tier within one second")
        elif label == "emergency":
            event = next(line for line in vehicle.splitlines() if "mode=Emergency" in line)
            moving = float(re.search(r"speed_mps=([0-9.]+)", event)[1]) > 0.5
            expect(moving and "mode=Stopping" not in vehicle.partition("mode=Emergency")[0],
                   "emergency command must interrupt a moving car")
            expect("emergency confirmed" in output and "mode=Emergency" in output
                   and "mode=Monitor speed_cms=0" in summary, "reset failed")


if __name__ == "__main__":
    cases = {
        "baseline": ("normal", 12),
        "freeze": ("normal", 7, "--freeze-after", "4"),
        "emergency": ("normal", 7, "--stop-after", "3", "--reset-after", "6"),
        "exclusive": ("normal", 6),
        "identity": ("normal", 4),
        "slow_observer": ("normal", 8),
        "outage": ("outage", 12),
        "weak": ("netem", 29),
        "reconnect": ("reconnect", 21),
    }
    parser = argparse.ArgumentParser()
    parser.add_argument("cases", nargs="*", help=", ".join(cases))
    opts = parser.parse_args()
    if BIN != Path("bin"):
        subprocess.run(["scripts/build.sh"], check=True)
    if not Path("certs/ca.pem").exists():
        subprocess.run(["scripts/certs.sh"], check=True)
    print("Evidence:", BASE, flush=True)
    for label in opts.cases or cases:
        check(label, *cases[label])
    print("PASS", flush=True)
