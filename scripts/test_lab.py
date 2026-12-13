"""Run with python3 -B scripts/test_lab.py. No networking or media build needed."""
import tempfile
import tomllib
import unittest
from pathlib import Path

from lab import ROOT, proxy_config, schedule, select
from lab_report import evaluate, fmt, gaps, network, quantile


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

    def test_stop_and_reconnect(self):
        meta = dict(case=dict(check="reconnect"), grants=1)
        row = dict(moving_at_start=1, reengaged=0, unsafe_ticks=0, fresh_ms=501,
                   brake_ms=246, zero_ms=2030, final_mode="Stopping",
                   stop_command_ms=258, stop_view_ms=343, new_epoch=1)
        self.assertFalse(evaluate(meta, row))
        row.update(new_epoch=0, reengaged=1, stop_command_ms=265, fresh_ms=None)
        self.assertEqual(evaluate(meta, row), "lease,no_fresh_frame,deadline,reconnect")


if __name__ == "__main__":
    unittest.main()
