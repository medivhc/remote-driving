"""Run with python3 -B scripts/test_lab.py. No networking or media build needed."""
from compare_mobile import paired, page, capacities
import radio
import tempfile
import tomllib
import unittest
from pathlib import Path

from lab import ROOT, proxy_config, schedule, select
from lab_report import evaluate, fmt, gaps, network, quantile, unsafe_sample
from lab_audit import hd_recovery_ms, parity_bytes, targets, pipeline, review


class Matrix(unittest.TestCase):
    def setUp(self):
        self.matrix = tomllib.loads((ROOT/"configs/lab.toml").read_text())

    def test_coverage(self):
        jobs = select(self.matrix, [], self.matrix["seeds"])
        self.assertEqual(len(jobs), 54)
        case = next(c for c, _ in jobs if c["id"] == "viewer")
        self.assertEqual(len(schedule(self.matrix, case, "vehicle")), 1)
        self.assertEqual(schedule(self.matrix, case, "console")[1]["down_kbps"], 1500)

    def test_stage_round_trip(self):
        case = select(self.matrix, ["mixed"], [99])[0][0]
        stages = schedule(self.matrix, case, "vehicle")
        text = proxy_config(stages, "127.0.0.1:9000", "127.0.0.1:9090", 99)
        self.assertEqual(tomllib.loads(text)["stages"], stages)
        self.assertEqual([s["at_ms"] for s in stages], [0, 4000, 7000, 10000, 13000, 15000])
        self.assertTrue(stages[-2]["blackout"])
        self.assertNotIn("blackout", stages[-1])
        self.assertEqual(stages[-1]["up_kbps"], 6000)

    def test_duplicate_and_unknown_scenarios(self):
        for names in [["missing"], ["base", "base"]]:
            with self.assertRaises(ValueError):
                select(self.matrix, names, [42])
        with self.assertRaises(ValueError):
            select(self.matrix, [], [42, 42])


class Mobility(unittest.TestCase):
    def setUp(self):
        self.matrix = radio.read_matrix(ROOT/"configs/mobility.toml")

    def test_replay_trace_and_common_origin(self):
        case = select(self.matrix, ["commute"], [1])[0][0]
        routes = radio.schedules(self.matrix, case, 1)
        self.assertEqual([s["at_ms"] for s in routes["vehicle"]],
                         [s["at_ms"] for s in routes["console"]])
        self.assertEqual(routes["vehicle"][3]["up_kbps"], 2900)
        self.assertEqual(routes["console"][6]["down_kbps"], 2500)
        for route in routes.values():
            out = tomllib.loads(proxy_config(route, "a", "b", 5, 99999))
            self.assertEqual(out["origin_us"], 99999)
            self.assertEqual(out["stages"], route)

    def test_route_plot_discounts_cross_traffic_and_cuts(self):
        route = dict(warm_ms=100, routes={
            "vehicle": [{},dict(at_ms=100, up_kbps=5000, up_cross_kbps=1000),{}],
            "console": [{},dict(at_ms=100, down_kbps=500, down_blackout=True),{}]})
        self.assertEqual(capacities(route),[[0,4000,0]])
        self.assertNotIn("</script><script>bad", page([],["</script><script>bad"]))

    def test_pairing_checks_the_other_hop_and_seed(self):
        meta = dict(case={}, seed=77, link="vehicle", warm_ms=2000, post_ms=2000,
                    routes={"vehicle": [], "console": []}, stages=[], events=True)
        paired(meta,meta)
        with self.assertRaises(ValueError):
            paired(meta,dict(meta, seed=78))
        with self.assertRaises(ValueError):
            paired(meta,dict(meta,routes={"vehicle": [], "console": [{"at_ms": 0}]}))

    def test_adjacent_fade_and_determinism(self):
        case = select(self.matrix, ["trees"], [1])[0][0]
        a = radio.schedules(self.matrix, case, 1337)
        self.assertEqual(a, radio.schedules(self.matrix, case, 1337))
        self.assertNotEqual(a, radio.schedules(self.matrix, case, 1338))
        self.assertEqual(len(a["vehicle"]), 62)
        self.assertNotIn("shadow_pct", a["vehicle"][1])
        self.assertEqual(a["vehicle"][-1]["up_kbps"], self.matrix["vehicle"]["up_kbps"])
        self.assertGreater(a["vehicle"][1]["up_delay_ms"], 20)

    def test_reject_invalid_duration_and_capacity(self):
        for patch in ({"ms":0}, {"ms":1, "vehicle":{"up_cross_kbps":7000}},
                      {"ms":50,"sample_ms":1}, {"ms":1,"console":{"at_ms":3}}):
            with self.assertRaises(ValueError):
                radio.schedules(self.matrix, {"phases":[patch]}, 1)

    def test_continuity_and_safety_are_different_goals(self):
        meta = dict(case=dict(goal="continuous"), grants=1)
        row = dict(moving_at_start=1, reengaged=0, unsafe_ticks=0, fresh_ms=501,
                   brake_ms=250, zero_ms=2030, final_mode="Stopping", drive_pct=80,
                   fps=18, freeze_pct=1, stop_command_ms=250, stop_view_ms=328)
        self.assertEqual(evaluate(meta, row), "continuity")
        meta["case"].update(goal="brake", check="stop")
        self.assertEqual(evaluate(meta,row), "")
        row.update(brake_ms=300.01, fresh_ms=2000.01)
        self.assertEqual(evaluate(meta,row), "brake_300,fresh_2000")


class Statistics(unittest.TestCase):
    def test_display_rounding(self):
        self.assertEqual(fmt(28.625, 2), "28.63")
        self.assertEqual(fmt(None, 1), "—")

    def test_nearest_rank(self):
        self.assertIsNone(quantile([], 95))
        self.assertEqual(quantile(list(range(1, 101)), 95), 95)
        self.assertEqual(quantile([100, 50, 10], 95), 100)

    def test_gap_clipping_and_carry(self):
        self.assertEqual(gaps([], 0, 1_000_000), (1000, 100))
        self.assertEqual(gaps([0, 500_000], 0, 1_000_000), (500, 50))
        self.assertEqual(gaps([100_000, 1_500_000], 500_000, 1_500_000), (1000, 100))
        self.assertEqual(gaps([400_000, 900_000], 500_000, 1_000_000), (400, 50))

    def test_packet_conservation(self):
        text = ("origin_us,begin_ms,end_ms,direction,rx,tx,errors,loss,overflow,blocked,copies,flushed,pending\n"
                "0,0,500,up,8,4,0,1,2,0,1,0,2\n0,500,1000,up,2,0,0,0,0,2,0,2,0\n"
                "0,0,1000,down,2,2,0,0,0,0,0,0,0\n")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)/"traffic.csv"
            path.write_text(text)
            self.assertEqual(len(network(path)), 3)
            path.write_text(text.replace("up,8,4", "up,8,5"))
            with self.assertRaises(ValueError):
                network(path)

    def test_progress_deadline_and_legacy_samples(self):
        row = dict(mode="Limited", command_ms=127, view_ms=305, tier=4)
        self.assertFalse(unsafe_sample(row))
        self.assertFalse(unsafe_sample(dict(row, progress_ms=249)))
        self.assertTrue(unsafe_sample(dict(row, progress_ms=250)))
        self.assertFalse(unsafe_sample(dict(row, progress_ms=250, mode="Stopping")))

    def test_stop_and_reconnect(self):
        meta = dict(case=dict(check="reconnect"), grants=1)
        row = dict(moving_at_start=1, reengaged=0, unsafe_ticks=0, fresh_ms=501,
                   brake_ms=246, zero_ms=2030, final_mode="Stopping",
                   stop_command_ms=258, stop_view_ms=343, new_epoch=1)
        self.assertFalse(evaluate(meta, row))
        row.update(new_epoch=0, reengaged=1, stop_command_ms=265, fresh_ms=None)
        self.assertEqual(evaluate(meta, row), "lease,no_fresh_frame,deadline,reconnect")


class Acceptance(unittest.TestCase):
    def test_hd_recovery_requires_fresh_primary_presented_inside_window(self):
        hd = dict(camera=0, height=720, capture_ms=10, us=11000)
        invalid = [hd | dict(camera=1), hd | dict(capture_ms=9),
                   hd | dict(height=480), hd | dict(us=18000)]
        def measure(frames):
            return hd_recovery_ms(frames, 1000, 2000, 11000, 20000)
        self.assertIsNone(measure(invalid))
        self.assertEqual(measure([*invalid[:3], hd]), 2.0)

    def test_unrounded_per_run_gates(self):
        row = dict(case="cap3", issues="", drive_pct=100, fps=18, freeze_pct=1,
                   min_height=480, brake_ms=None)
        self.assertEqual(targets(row), [])
        row.update(fps=17.9999, freeze_pct=1.00001, min_height=240, brake_ms=100)
        self.assertEqual(targets(row), ["continuity", "fps", "freeze", "height"])
        row.update(case="loss1", fps=24, freeze_pct=0, brake_ms=None, issues="guard")
        self.assertEqual(targets(row), ["guard"])

    def test_no_repeated_cuts_for_uncongested_asymmetric_path(self):
        row = dict(case="slowup", issues="", up_overflow=0, up_loss=0, down_overflow=0,
                   down_loss=0, min_tier=1)
        self.assertIn("propagation", targets(row))
        self.assertEqual(targets(dict(row, case="slowdown", min_tier=2)), [])

    def test_brake_and_reconnect_are_independent(self):
        row = dict(case="reconnect", issues="", brake_ms=300, fresh_ms=2000)
        self.assertEqual(targets(row), [])
        row.update(brake_ms=300.001, fresh_ms=2000.01)
        self.assertEqual(targets(row), ["brake_300", "fresh_2000"])

    def test_review_embeds_titles_as_inert_json(self):
        page = review([], [], [], {"cap3": "</script><script>bad()</script>"})
        self.assertNotIn("__REVIEW_DATA__", page)
        self.assertNotIn("<script>bad()", page)
        self.assertIn(r"\u003c/script>", page)

    def test_shortened_parity(self):
        self.assertEqual(parity_bytes(60, 2), 120)
        self.assertEqual(parity_bytes(8320, 1), 1040)
        self.assertEqual(parity_bytes(8320 + 1041, 2), (1040 + 521)*2)
        self.assertEqual(parity_bytes(50000, 0), 0)

    def test_epoch_and_sequence_must_match_presented_frame(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            header = "unix_us,event,epoch,camera,frame,serial,capture_ms,key,parity,bytes,detail\n"
            def write(node, values):
                (folder / (node + "-events.csv")).write_text(header + "".join(
                    f"{t},{event},{epoch},0,1,0,0,0,1,30,{detail}\n"
                    for t, event, epoch, detail in values))
            write("vehicle", [(10, "encoded", 1, 1), (11, "submitted", 1, 2),
                              (80, "accepted", 1, 7)])
            write("cloud", [(19, "relay", 1, 0)])
            for epoch, seq, missing in ((1, 7, 0), (2, 7, 1), (1, 8, 1)):
                write("console", [(40, "presented", 1, 0), (50, "command", epoch, seq)])
                result = pipeline(folder, 0, 0, 90, 100)
                self.assertEqual(result["unmatched"], missing)
                self.assertEqual(result["presented_p95_ms"], .039)


if __name__ == "__main__":
    unittest.main()
