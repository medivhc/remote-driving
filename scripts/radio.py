"""Time-indexed two-hop profiles for lab.py. No dependence on packet count."""
import csv
import json
import random
import tomllib

SIDES = ("vehicle", "console")


def read_matrix(path):
    matrix = tomllib.loads(path.read_text())
    for case in matrix["case"]:
        if "trace" not in case:
            continue
        if not matrix.get("synchronized") or "phases" in case:
            raise ValueError("a trace replaces phases in a synchronized matrix")
        rows = []
        with (path.parent / case["trace"]).open(encoding="utf-8-sig") as src:
            reader = csv.DictReader(src)
            names = reader.fieldnames or []
            if "ms" not in names or len(set(names)) != len(names):
                raise ValueError("trace needs unique headers including ms")
            for row in reader:
                if None in row or None in row.values():
                    raise ValueError("ragged radio trace")
                phase = {"ms": int(row.pop("ms"))}
                for col, value in row.items():
                    side, _, key = col.partition("_")
                    if side not in SIDES or not key or key == "at_ms":
                        raise ValueError(f"invalid trace column {col}")
                    if value.strip():
                        phase.setdefault(side, {})[key] = json.loads(value)
                rows.append(phase)
        case["phases"] = rows
    return matrix


def schedules(matrix, case, seed):
    """Each hop has a separate random stream, shared by its two directions."""
    cursor = matrix["warm_ms"]
    rng = {side: random.Random(seed ^ (i << 30)) for i, side in enumerate(SIDES)}
    routes = {side: [dict(matrix[side], at_ms=0)] for side in SIDES}
    shadow = dict.fromkeys(SIDES, 0.)
    for phase in case["phases"]:
        length = phase["ms"]
        step = phase.get("sample_ms", length)
        if (set(phase) - {"ms", "sample_ms", *SIDES} or type(length) is not int or
                type(step) is not int or not 1 <= length <= 3_600_000 or step <= 0
                or (step < length and step < 20)):
            raise ValueError("invalid phase duration, resolution or hop")
        for offset in range(0, length, step):
            for side in SIDES:
                base = routes[side][0]
                patch = phase.get(side, {})
                if "at_ms" in patch:
                    raise ValueError("at_ms is computed from phase durations")
                point = base | patch
                point["at_ms"] = cursor + offset
                depth = point.pop("shadow_pct", 0)
                if not 0 <= depth <= 90:
                    raise ValueError("shadow_pct must be in [0,90]")
                if depth:
                    # Bounded first-order correlation. One draw per time sample
                    # rather than one draw per packet sent by the application.
                    shadow[side] = .75*shadow[side] + .25*rng[side].uniform(-1, 1)
                    attenuation = depth*(1+shadow[side])/200
                    for direction in ("up", "down"):
                        key = direction+"_kbps"
                        point[key] = round(point[key]*(1-attenuation))
                        delay = direction+"_delay_ms"
                        point[delay] = round(point.get(delay, point["rtt_ms"]/2)+25*attenuation)
                for direction in ("up", "down"):
                    if point[direction+"_kbps"] <= point.get(direction+"_cross_kbps", 0):
                        raise ValueError("background traffic exhausts capacity, use blackout")
                if len(routes[side]) > 10_000:
                    raise ValueError("too many radio samples")
                routes[side].append(point)
        cursor += length
    for side in SIDES:
        routes[side].append(dict(matrix[side], at_ms=cursor))
    return routes
