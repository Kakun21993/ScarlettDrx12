"""Exercise summarize-frame-log.py on synthetic frame and texture-room lines."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "summarize-frame-log.py"


def frame(at, draws=1500, ms=16.67, building=0):
    return (f"{at}  INFO darner_gpu::host: 60.00 fps, {ms} ms/frame "
            f"(0.50 preparing: textures 0.10, shaders 0.20), {draws} draws/frame, "
            f"dropped 0 draws or dispatches ({building} being made)\n")


def room(at, used=None, budget=10000, reserve=400, blocked=False, line=7000):
    """One 'texture queue's room' line; used=None or budget=None mirror older logs."""
    opening = (f"the texture queue's room: {used} MB in use - "
               if used is not None else "the texture queue's room: ")
    parenthetical = (f" ({line * 100 // budget if budget else 0} % of a budget of {budget} MB; "
                     "6800 MB after face headroom, 5000 MB in texture copies)"
                     if budget is not None else "")
    status = "no room, new textures wait" if blocked else "room"
    return (f"{at}  INFO darner_gpu::host: {opening}200 MB free in texture blocks "
            f"+ 300 MB kept for card copies of title buffers + {reserve} MB kept for "
            f"render targets = 6500 MB against a line of {line} MB"
            f"{parenthetical}: {status}\n")


def uploads(at, recorded=5, left_out=3):
    return (f"{at}  INFO darner_gpu::host: frame account per frame: texture uploads: "
            f"{recorded} recorded, {left_out} left out\n")


def run(text, *flags):
    with tempfile.TemporaryDirectory() as temp:
        path = Path(temp) / "synthetic.log"
        path.write_text(text, encoding="utf-8-sig")
        result = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), str(path), *flags],
            cwd=temp, text=True, capture_output=True, check=True,
        )
    return json.loads(result.stdout)


class SummarizeFrameLog(unittest.TestCase):
    def test_peak_used_and_budget_usage_from_room_samples(self):
        log = (frame("2026-01-01T00:00:00.000000Z")
               + room("2026-01-01T00:00:00.000000Z", used=6000, budget=12000)
               + frame("2026-01-01T00:00:00.100000Z")
               + room("2026-01-01T00:00:00.100000Z", used=7200, budget=12000))
        report = run(log)
        self.assertEqual(report["peak_video_memory_used_mb"], 7200)
        self.assertEqual(report["peak_video_memory_budget_usage_pct"], 60.0)
        self.assertEqual(report["budget_samples"], 2)
        self.assertEqual(report["median_target_reserve_mb"], 400)

    def test_budget_usage_is_per_sample_and_may_exceed_100(self):
        log = (frame("2026-01-01T00:00:00.000000Z")
               + room("2026-01-01T00:00:00.000000Z", used=13000, budget=20000)
               + frame("2026-01-01T00:00:00.100000Z")
               + room("2026-01-01T00:00:00.100000Z", used=6000, budget=8000)
               + frame("2026-01-01T00:00:00.200000Z")
               + room("2026-01-01T00:00:00.200000Z", used=9000, budget=7000))
        report = run(log)
        # Peak use is 13,000 MB, but the highest usage comes from a smaller sample
        # and is not a whole number: 100 * 9000 / 7000 rounds to two decimals.
        self.assertEqual(report["peak_video_memory_used_mb"], 13000)
        self.assertEqual(report["peak_video_memory_budget_usage_pct"], 128.57)

    def test_zero_or_missing_budget_keeps_peak_used_only(self):
        log = (frame("2026-01-01T00:00:00.000000Z")
               + room("2026-01-01T00:00:00.000000Z", used=6000, budget=0)
               + frame("2026-01-01T00:00:00.100000Z")
               + room("2026-01-01T00:00:00.100000Z", used=5000, budget=None))
        report = run(log)
        self.assertEqual(report["peak_video_memory_used_mb"], 6000)
        self.assertIsNone(report["peak_video_memory_budget_usage_pct"])

    def test_time_window_and_min_draws_restrict_peak(self):
        log = (frame("2026-01-01T00:00:00.000000Z")
               + room("2026-01-01T00:00:00.000000Z", used=9500, budget=10000)
               + frame("2026-01-01T00:00:01.000000Z", draws=200)
               + room("2026-01-01T00:00:01.000000Z", used=9900, budget=10000)
               + frame("2026-01-01T00:00:02.000000Z")
               + room("2026-01-01T00:00:02.000000Z", used=6000, budget=10000))
        whole = run(log)
        # The 200-draw frame is below --min-draws, so its 9900 MB does not count.
        self.assertEqual(whole["samples"], 2)
        self.assertEqual(whole["peak_video_memory_used_mb"], 9500)
        self.assertEqual(whole["peak_video_memory_budget_usage_pct"], 95.0)
        windowed = run(log, "--start", "1", "--end", "3")
        # The 0 s sample falls outside the window; its 95 % no longer counts.
        self.assertEqual(windowed["samples"], 1)
        self.assertEqual(windowed["peak_video_memory_used_mb"], 6000)
        self.assertEqual(windowed["peak_video_memory_budget_usage_pct"], 60.0)

    def test_previous_fields_and_older_room_line(self):
        slow = (frame("2026-01-01T00:00:00.000000Z", ms=250)
                + room("2026-01-01T00:00:00.000000Z", used=9000, budget=10000, blocked=True)
                + uploads("2026-01-01T00:00:00.000000Z"))
        report = run(slow)
        self.assertEqual(report["samples"], 1)
        self.assertEqual(report["slow_samples"], 1)
        self.assertEqual(report["budget_samples"], 1)
        self.assertEqual(report["median_target_reserve_mb"], 400)
        self.assertEqual(report["slow_samples_with_budget"], 1)
        self.assertEqual(report["slow_samples_with_texture_queue_blocked"], 1)
        self.assertEqual(report["slow_samples_with_upload_counts"], 1)
        self.assertEqual(report["median_slow_uploads_left_out"], 3)
        self.assertEqual(report["peak_video_memory_used_mb"], 9000)
        self.assertEqual(report["peak_video_memory_budget_usage_pct"], 90.0)
        # An older line without "MB in use" or a budget keeps the old fields but
        # leaves both peaks absent rather than guessing.
        older = run(frame("2026-01-01T00:00:00.000000Z")
                    + room("2026-01-01T00:00:00.000000Z", used=None, budget=None))
        self.assertEqual(older["median_target_reserve_mb"], 400)
        self.assertEqual(older["budget_samples"], 1)
        self.assertIsNone(older["peak_video_memory_used_mb"])
        self.assertIsNone(older["peak_video_memory_budget_usage_pct"])

    def test_frames_without_room_report_null(self):
        report = run(frame("2026-01-01T00:00:00.000000Z"))
        self.assertEqual(report["samples"], 1)
        self.assertEqual(report["budget_samples"], 0)
        self.assertIsNone(report["peak_video_memory_used_mb"])
        self.assertIsNone(report["peak_video_memory_budget_usage_pct"])

    def test_no_frames_keeps_empty_report(self):
        report = run(room("2026-01-01T00:00:00.000000Z", used=6000))
        self.assertEqual(report, {"samples": 0})

    def test_mixed_old_and_new_room_at_one_timestamp(self):
        # Two room records at the same stamp used to be compared as whole
        # tuples; the absent used/budget of the old one must not break that.
        log = (frame("2026-01-01T00:00:00.000000Z")
               + room("2026-01-01T00:00:00.000000Z", used=None, budget=None)
               + room("2026-01-01T00:00:00.000000Z", used=6000, budget=10000))
        report = run(log)
        # The stable legacy order keeps the first record and ignores the second.
        self.assertEqual(report["budget_samples"], 1)
        self.assertIsNone(report["peak_video_memory_used_mb"])
        self.assertIsNone(report["peak_video_memory_budget_usage_pct"])


if __name__ == "__main__":
    unittest.main()
