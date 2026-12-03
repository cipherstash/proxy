"""Tests for the allocator trial summaries. Run with: python3 tests/allocator-trial/summarise_test.py"""

import json
import pathlib
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).parent))

import summarise  # noqa: E402

MIB = 1_048_576


def rig_report(anonymous_mib, interval_seconds=10, errors=0, allocator="jemalloc"):
    """A rig report with one run whose anonymous memory follows the given series."""
    samples = [
        {
            "elapsed_millis": i * interval_seconds * 1000,
            "rss_bytes": int((value + 10) * MIB),
            "anonymous_bytes": int(value * MIB),
        }
        for i, value in enumerate(anonymous_mib)
    ]
    return {
        "status": "completed",
        "scenario": "jemalloc-idle",
        "warmup_seconds": 0,
        "image": {"reference": "cipherstash-proxy-rig:jemalloc-amd64", "architecture": "amd64"},
        "runs": [
            {
                "status": "completed",
                "allocator": {"allocator": allocator, "c_malloc": "glibc"},
                "anonymous": {"r_squared": 0.9, "slope_bytes_per_second": 0.0},
                "client": {"errors_total": errors, "operations_total": 100},
                "samples": samples,
            }
        ],
    }


class MemoryRowTest(unittest.TestCase):
    def test_a_flat_series_has_zero_slope_and_its_level_as_steady_state(self):
        row = summarise.memory_row(rig_report([40.0] * 400), final_window_seconds=3600)
        self.assertEqual(row["steady_anonymous_mib"], 40.0)
        self.assertEqual(row["final_window_mib_per_day"], 0.0)
        self.assertEqual(row["peak_anonymous_mib"], 40.0)

    def test_the_final_window_slope_ignores_earlier_growth(self):
        # Grows 1 MiB per sample for 100 samples, then flat for 400 (4,000 s).
        series = [float(i) for i in range(100)] + [99.0] * 400
        row = summarise.memory_row(rig_report(series), final_window_seconds=3600)
        self.assertEqual(row["final_window_mib_per_day"], 0.0)
        self.assertEqual(row["steady_anonymous_mib"], 99.0)
        self.assertEqual(row["peak_anonymous_mib"], 99.0)

    def test_a_steady_rise_in_the_final_window_is_reported_per_day(self):
        # 1 MiB every 10 s is 8,640 MiB per day.
        series = [float(i) for i in range(500)]
        row = summarise.memory_row(rig_report(series), final_window_seconds=3600)
        self.assertAlmostEqual(row["final_window_mib_per_day"], 8640.0, places=3)

    def test_a_row_names_the_image_allocator_and_client_errors(self):
        row = summarise.memory_row(rig_report([1.0] * 10, errors=3), final_window_seconds=3600)
        self.assertEqual(row["image"], "cipherstash-proxy-rig:jemalloc-amd64")
        self.assertEqual(row["allocator"], "jemalloc (C malloc glibc)")
        self.assertEqual(row["client_errors"], 3)
        self.assertEqual(row["r_squared"], 0.9)

    def test_a_run_without_samples_is_reported_without_figures(self):
        report = rig_report([])
        report["runs"][0]["status"] = "proxy_exited"
        row = summarise.memory_row(report, final_window_seconds=3600)
        self.assertEqual(row["status"], "proxy_exited")
        self.assertIsNone(row["steady_anonymous_mib"])


class MemoryTableTest(unittest.TestCase):
    def test_reads_every_report_in_a_directory_and_flags_errors(self):
        with tempfile.TemporaryDirectory() as directory:
            path = pathlib.Path(directory)
            (path / "a").mkdir()
            (path / "a" / "glibc-idle-amd64.json").write_text(json.dumps(rig_report([5.0] * 10)))
            (path / "b.json").write_text(json.dumps(rig_report([6.0] * 10, errors=2)))
            table = summarise.memory_table(path, final_window_seconds=3600)
        self.assertIn("| glibc-idle-amd64 |", table)
        self.assertIn("| b |", table)
        self.assertIn("2 ⚠", table)


def pgbench_rows():
    """Two variants, one script and client count, three repeats each."""
    rows = []
    for repeat, (base_tps, jem_tps) in enumerate([(1000, 1100), (1010, 1090), (990, 1110)], 1):
        rows.append(dict(variant="glibc-arena2", repeat=repeat, script="encrypted", clients=10, tps=base_tps, p50_ms=5.0, p99_ms=9.0))
        rows.append(dict(variant="jemalloc", repeat=repeat, script="encrypted", clients=10, tps=jem_tps, p50_ms=4.5, p99_ms=8.0))
    return rows


class ThroughputTest(unittest.TestCase):
    def test_means_spread_and_difference_from_the_baseline(self):
        groups = summarise.throughput_groups(pgbench_rows(), baseline="glibc-arena2")
        jemalloc = next(g for g in groups if g["variant"] == "jemalloc")
        self.assertEqual(jemalloc["tps_mean"], 1100.0)
        self.assertEqual(jemalloc["tps_spread"], 20.0)
        self.assertAlmostEqual(jemalloc["tps_vs_baseline_percent"], 10.0)
        # 100 tps apart, more than either variant's spread of 20.
        self.assertTrue(jemalloc["beyond_spread"])
        baseline = next(g for g in groups if g["variant"] == "glibc-arena2")
        self.assertEqual(baseline["tps_vs_baseline_percent"], 0.0)
        self.assertFalse(baseline["beyond_spread"])

    def test_a_difference_within_the_spread_is_not_a_result(self):
        rows = pgbench_rows()
        for row in rows:
            if row["variant"] == "jemalloc":
                row["tps"] = row["tps"] - 95
        groups = summarise.throughput_groups(rows, baseline="glibc-arena2")
        jemalloc = next(g for g in groups if g["variant"] == "jemalloc")
        self.assertFalse(jemalloc["beyond_spread"])


if __name__ == "__main__":
    unittest.main()
