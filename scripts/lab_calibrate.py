#!/usr/bin/env python3
"""Black-box calibration of the built Rust UDP proxy on loopback."""
import argparse
import csv
import os
import select
import socket
import struct
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from statistics import median

from lab import BIN, ROOT, port_addresses, processes, proxy_config


@contextmanager
def link(**settings):
    defaults = dict(at_ms=0, up_kbps=50000, down_kbps=50000, rtt_ms=0, loss_percent=0.)
    with tempfile.TemporaryDirectory() as folder, socket.socket(type=socket.SOCK_DGRAM) as src, \
            socket.socket(type=socket.SOCK_DGRAM) as dst:
        path = Path(folder)
        dst.bind(("127.0.0.1", 0))
        src.bind(("127.0.0.1", 0))
        upstream = "127.0.0.1:%d" % dst.getsockname()[1]
        proxy = port_addresses()["vehicle"]
        config = path/"probe.toml"
        config.write_text(proxy_config([defaults | settings], proxy, upstream, 101))
        with processes(path) as start:
            child = start("probe", "netem", config, ready="proxy ready")
            src.connect(("127.0.0.1", int(proxy.split(":")[1])))
            yield src, dst
            if child.poll() is not None:
                raise RuntimeError("proxy exited")


def stream(sender, receiver, size, pps, count, batch=1):
    # Number every packet. Measure at the receiving socket, not via proxy logs.
    zero = time.monotonic()
    sent = 0
    end = zero + count/pps + .35
    arrived = []
    while (now := time.monotonic()) < end:
        if sent < count and now >= zero + sent/pps:
            for _ in range(min(batch, count-sent)):
                sender.send(struct.pack("!I", sent).ljust(size, b"\0"))
                sent += 1
        deadline = zero + sent/pps if sent < count else end
        if select.select([receiver], [], [], max(0, deadline-time.monotonic()))[0]:
            pkt = receiver.recv(size)
            arrived.append((time.monotonic()-zero, struct.unpack_from("!I", pkt)[0]))
    if sent != count:
        raise RuntimeError("probe generator fell behind")
    return arrived


def rates():
    for direction, kbps in (("up", 500), ("up", 1500), ("up", 3000), ("up", 6000), ("down", 1500)):
        with link(**{direction+"_kbps": kbps}) as (sender, receiver):
            if direction == "down":
                sender.send(b"map")
                receiver.settimeout(1)
                receiver.connect(receiver.recvfrom(64)[1])
                sender, receiver = receiver, sender
            # Saturate for 2 seconds at twice line rate. One 972-byte UDP payload
            # plus the emulated 28-byte IPv4/UDP overhead equals 8000 bits.
            stream_log = stream(sender, receiver, 972, kbps/4, kbps//2)
            ts = [t for t, _ in stream_log if .2 < t < 1.9]
            actual = 8*(len(ts)-1)/(ts[-1]-ts[0])
            yield f"{direction}_{kbps}", "kbps", len(ts), kbps, actual, kbps*.05


def delays():
    for up, down in ((25, 25), (120, 15), (15, 120), (115, 115)):
        with link(up_delay_ms=up, down_delay_ms=down) as (src, dst):
            send = {}
            echo = {}
            results = []
            zero = time.monotonic()
            while time.monotonic()-zero < 1.4 and len(results) < 100:
                if len(send) < 100 and time.monotonic()-zero >= len(send)*.008:
                    pkt = bytes([len(send)])*64
                    send[pkt] = time.monotonic()
                    src.send(pkt)
                for sock in select.select([src, dst], [], [], .002)[0]:
                    pkt, addr = sock.recvfrom(128)
                    now = time.monotonic()
                    if sock is dst:
                        echo[pkt] = now
                        dst.sendto(pkt, addr)
                    else:
                        results.append(((echo[pkt]-send[pkt])*1000, (now-echo[pkt])*1000))
            if len(results) != 100:
                raise RuntimeError("unintended loss in delay calibration")
            for i, (direction, ms) in enumerate((("up", up), ("down", down))):
                yield f"delay_{up}_{down}_{direction}", "ms", 100, ms, median(x[i] for x in results), 6


def losses():
    count = 20000
    for name, opts in (("iid", {}), ("burst", dict(burst_packets=5))):
        with link(up_loss_percent=5., **opts) as (src, dst):
            accepted = {seq for _, seq in stream(src, dst, 64, 10000, count, 10)}
            lost = set(range(count)) - accepted
            runs = sum(seq-1 not in lost for seq in lost)
            yield name+"_loss", "%", count, 5, 100*len(lost)/count, 1.5
            target = 5 if name == "burst" else 1/.95
            yield name+"_length", "packets", runs, target, len(lost)/runs, target*.25


def main():
    os.chdir(ROOT)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=Path("logs/calibration.csv"))
    args = parser.parse_args()
    if BIN != Path("bin"):
        subprocess.run(["scripts/build.sh"], check=True)
    args.out.parent.mkdir(parents=True, exist_ok=True)
    failed = 0
    with args.out.open("w", newline="") as output:
        writer = csv.writer(output, lineterminator="\n")
        writer.writerow(("probe", "unit", "n", "target", "actual", "tolerance", "pass"))
        for group in (rates, delays, losses):
            for name, unit, n, target, value, tolerance in group():
                ok = abs(value-target) <= tolerance
                failed += not ok
                writer.writerow((name, unit, n, round(target, 3), round(value, 3), tolerance, int(ok)))
                print(name, f"{value:.3f} {unit}", "PASS" if ok else "FAIL", flush=True)
    raise SystemExit(1 if failed else 0)


if __name__ == "__main__":
    main()
