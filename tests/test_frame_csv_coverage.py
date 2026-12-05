"""Run the paired coverage CLI on short, synthetic frame logs."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "check-frame-csv-coverage.py"
HEADER = "present,host_row,elapsed_ms,frame_ms,rows_lost\n"
CURRENT = HEADER + (
    "3,7,90,10,0\n8,11,100,10,3\n9,12,110,10.001,0\n15,13,120,10,0\n"
    "19,14,130,10,0\n30,15,140,10,0\n33,18,150,10,2\n"
)


class FrameCsvCoverage(unittest.TestCase):
    def compare(self, a, b, start_a=100, start_b=100, duration=40):
        with tempfile.TemporaryDirectory() as tmp:
            for name, contents in (("a.csv", a), ("b.csv", b)):
                Path(tmp, name).write_text(contents, encoding="utf-8-sig")
            return subprocess.run(
                [sys.executable, "-I", str(SCRIPT), "a.csv", "b.csv", "--start-a-ms", str(start_a),
                 "--start-b-ms", str(start_b), "--duration-ms", str(duration)],
                cwd=tmp, text=True, capture_output=True,
            )

    def test_only_host_gaps_and_loss_between_the_window_anchors_count(self):
        run = self.compare(CURRENT, CURRENT)
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertIn("bracket=full", run.stdout)
        self.assertEqual(run.stdout.count("complete_frames=4  host_rows_missing=0  rows_lost=0"), 2)

    def test_missing_interior_row_and_writer_counter_are_independent(self):
        dropped = CURRENT.replace("15,13,120,10,0\n", "")
        for loss in (0, 1):
            with self.subTest(loss=loss):
                b = dropped.replace("19,14,130,10,0", f"19,14,130,10,{loss}")
                run = self.compare(CURRENT, b, 105, 105, 30)
                self.assertEqual(run.returncode, 1, run.stderr)
                self.assertIn("A complete_frames=2  host_rows_missing=0  rows_lost=0", run.stdout)
                self.assertIn(f"B complete_frames=1  host_rows_missing=1  rows_lost={loss}", run.stdout)

    def test_unequal_origins_and_cut_tail_shorten_both_arms(self):
        b = HEADER + "1,1,400,10,0\n2,2,410,10,0\n3,3,420,10,0\n4,4,430,10,0\n"
        run = self.compare(CURRENT, b, 100, 400)
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("B observed_ms=[400.000, 430.000]  requested_ms=[400.000, 440.000]", run.stdout)
        self.assertIn("common_offset_ms=[0.000, 30.000]  bracket=partial", run.stdout)
        self.assertEqual(run.stdout.count("complete_frames=3  host_rows_missing=0  rows_lost=0"), 2)
        disjoint = self.compare(CURRENT, b, 100, 430)
        self.assertEqual(disjoint.returncode, 1, disjoint.stderr)
        self.assertIn("no positive bracketed overlap", disjoint.stdout)

    def test_legacy_frame_and_unavailable_counters(self):
        legacy = "frame,elapsed_ms,frame_ms,draws\n4,100,10,0\n6,120,10,0\n7,130,10,0\n"
        b = "elapsed_ms,frame_ms,present,rows_lost\n100,10,1,0\n120,10,7,1\n130,10,9,\n"
        run = self.compare(legacy, b, duration=30)
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertIn("A complete_frames=2  host_rows_missing=1  rows_lost=unknown", run.stdout)
        self.assertIn("B complete_frames=2  host_rows_missing=unknown  rows_lost=unknown (>=1)", run.stdout)

    def test_meter_reset_only_marks_the_intersecting_span_partial(self):
        # A zero interval at 120 leaves 110..120 uncovered. A duplicate
        # timestamp and both signs of microsecond rounding are legitimate.
        rows = HEADER + (
            "1,1,100,10,0\n2,2,110,10,0\n3,3,120,0,0\n4,4,130,9.999,0\n"
            "5,5,130,0,0\n6,6,140,10.001,0\n"
        )
        run = self.compare(rows, rows, duration=30)
        self.assertEqual(run.returncode, 1, run.stderr)
        self.assertEqual(run.stdout.count("timing=partial  first_uncovered_ms=[110.000, 120.000]"), 2)
        clear = self.compare(rows, rows, 120, 120, 20)
        self.assertEqual(clear.returncode, 0, clear.stderr)
        self.assertEqual(clear.stdout.count("complete_frames=2  host_rows_missing=0  rows_lost=0  timing_breaks=0"), 2)

    def test_loss_before_the_surviving_frame_can_only_affect_an_intersecting_window(self):
        rows = HEADER + "1,1,90,10,0\n2,3,120,10,1\n3,4,130,10,0\n4,5,140,10,0\n"
        for loss, start, status, missing, writer in (
            ("1", 111, 0, "0", "0"), ("1", 105, 1, "0..1", "0..1"), ("1", 90, 1, "1", "1"),
            ("", 111, 0, "0", "0"), ("", 105, 1, "0..1", "unknown"),
        ):
            with self.subTest(start=start, loss=loss):
                data = rows.replace("120,10,1\n", f"120,10,{loss}\n")
                run = self.compare(data, data, start, start, 140 - start)
                self.assertEqual(run.returncode, status, run.stderr)
                self.assertEqual(run.stdout.count(f"host_rows_missing={missing}  rows_lost={writer}  timing_breaks=0"), 2)

    def test_tied_end_rows_and_crossing_ranges(self):
        # Rows exactly at the right endpoint are inside, including a repeat;
        # a later record after that endpoint is outside.
        cases = (
            (
                "tied right endpoint",
                HEADER + "1,1,100,10,0\n2,2,110,10,0\n3,4,110,0,1\n",
                10,
                1,
                "complete_frames=1  host_rows_missing=1  rows_lost=1  timing_breaks=0",
            ),
            (
                "later record after the endpoint",
                HEADER + "1,1,100,10,0\n2,2,110,10,0\n4,4,120,10,1\n",
                10,
                0,
                "complete_frames=1  host_rows_missing=0  rows_lost=0  timing_breaks=0",
            ),
            (
                "tied left endpoint",
                HEADER + "1,1,100,0,0\n3,3,100,0,1\n4,4,110,10,0\n",
                10,
                0,
                "complete_frames=1  host_rows_missing=0  rows_lost=0  timing_breaks=0",
            ),
            (
                "gap crossing the right endpoint",
                HEADER + "1,1,100,10,0\n2,2,110,10,0\n4,4,130,10,1\n",
                15,
                1,
                "complete_frames=1  host_rows_missing=0..1  rows_lost=0..1  timing_breaks=0",
            ),
        )
        for name, csv_text, duration, status, summary in cases:
            with self.subTest(case=name):
                run = self.compare(csv_text, csv_text, 100, 100, duration)
                self.assertEqual(run.returncode, status, run.stderr)
                self.assertEqual(run.stdout.count(summary), 2)

    def test_invalid_inputs_explain_the_error(self):
        for b, duration, message in (
            ("elapsed_ms\n100\n", 40, "missing required column frame_ms"),
            (HEADER + "1,2,100,10,x\n", 40, "line 2: rows_lost:"),
            (HEADER + "1,2,100,10,0\n2,1,120,20,0\n", 40, "host_row must increase"),
            (CURRENT, 0, "--duration-ms must be positive"),
        ):
            with self.subTest(message=message):
                run = self.compare(CURRENT, b, duration=duration)
                self.assertEqual(run.returncode, 2)
                self.assertIn(message, run.stderr)
                self.assertFalse(run.stdout)


if __name__ == "__main__":
    unittest.main()
