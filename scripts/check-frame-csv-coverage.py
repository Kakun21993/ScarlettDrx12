"""Check a paired benchmark window before comparing the two runs' frame times."""
import argparse
import csv
import re
from collections import namedtuple
from itertools import islice
from pathlib import Path


Row = namedtuple("Row", "end duration host lost")


def milliseconds(text):
    """Read the CSV writer's millisecond precision as integer microseconds."""
    match = re.fullmatch(r"([0-9]+)(?:\.([0-9]{1,3}))?", text.strip())
    if not match:
        raise ValueError("expected nonnegative milliseconds with at most three decimal places")
    return int(match[1]) * 1000 + int((match[2] or "").ljust(3, "0"))


def ms(us):
    return f"{us // 1000}.{us % 1000:03d}"


def counter(text):
    if text is None or not text.strip():
        return None
    if not re.fullmatch(r"[0-9]+", text.strip()):
        raise ValueError("expected a nonnegative integer or an empty field")
    return int(text)


def field(record, name, parse):
    try:
        return parse(record.get(name))
    except ValueError as error:
        raise ValueError(f"{name}: {error}") from error


def read_rows(path):
    rows = []
    last_host = None
    with path.open(encoding="utf-8-sig", newline="") as stream:
        reader = csv.DictReader(stream, strict=True)
        try:
            names = [name.strip() for name in (reader.fieldnames or [])]
            if len(names) != len(set(names)):
                raise ValueError("duplicate CSV column name")
            for name in ("elapsed_ms", "frame_ms"):
                if name not in names:
                    raise ValueError(f"missing required column {name}")
            reader.fieldnames = names
            host = "host_row" if "host_row" in names else "frame"
            for record in reader:
                if None in record or None in record.values():
                    raise ValueError("row length differs from header")
                row = Row(field(record, "elapsed_ms", milliseconds),
                          field(record, "frame_ms", milliseconds),
                          field(record, host, counter), field(record, "rows_lost", counter))
                if rows and row.end < rows[-1].end:
                    raise ValueError("elapsed_ms goes backwards")
                if row.host is not None:
                    if last_host is not None and row.host <= last_host:
                        raise ValueError(f"{host} must increase")
                    last_host = row.host
                rows.append(row)
            if not rows:
                raise ValueError("no frame rows")
        except (csv.Error, ValueError) as error:
            raise ValueError(f"{path}, line {reader.line_num}: {error}") from error
    return rows


class LossCount:
    """A boundary gap may include losses on either side of the cutoff."""
    def __init__(self, available):
        self.inside = self.possible = 0
        self.known = available

    def record(self, value, left, right, start, end):
        if right <= start:
            return
        if value is None:
            self.known = False
        else:
            self.possible += value
            if start <= left and right <= end:
                self.inside += value

    def __str__(self):
        if not self.known:
            return f"unknown (>={self.inside})" if self.inside else "unknown"
        if self.inside != self.possible:
            return f"{self.inside}..{self.possible}"
        return str(self.inside)


def summarize(label, rows, start, end):
    frames = breaks = 0
    first_break = None
    missing = LossCount(any(row.host is not None for row in rows))
    lost = LossCount(any(row.lost is not None for row in rows))
    for previous, row in zip(rows, islice(rows, 1, None)):
        frame_start = row.end - row.duration
        gap = None
        if previous.host is not None and row.host is not None:
            gap = row.host - previous.host - 1
        if gap == 0:
            # Independent rounding of elapsed_ms and frame_ms can differ by
            # one microsecond. A new meter can reset its interval baseline.
            if abs(frame_start - previous.end) <= 1:
                frame_start = previous.end
            else:
                left, right = sorted((previous.end, frame_start))
                left, right = max(start, left), min(end, right)
                if left < right:
                    breaks += 1
                    if first_break is None:
                        kind = "uncovered" if frame_start > previous.end else "overlapping"
                        first_break = f"{kind}_ms=[{ms(left)}, {ms(right)}]"

        # Loss deltas on rows tied at the end still belong to the window.
        # Once the end is reached, a row with a later timestamp is outside.
        if row.end <= start or (previous.end >= end and row.end > end):
            continue
        if row.duration > 0 and start <= frame_start and row.end <= end:
            frames += 1
        # A lost row precedes this surviving frame. Bound a possible gap by
        # the frame's start without assigning timestamps to the missing rows.
        loss_end = row.end
        if gap != 0 and frame_start >= previous.end:
            loss_end = frame_start
        missing.record(gap, previous.end, loss_end, start, end)
        lost.record(row.lost, previous.end, loss_end, start, end)
    print(f"{label} complete_frames={frames}  host_rows_missing={missing}  "
          f"rows_lost={lost}  timing_breaks={breaks}")
    if first_break:
        print(f"{label} timing=partial  first_{first_break}")
    return (frames > 0 and breaks == 0 and missing.known and lost.known
            and missing.possible == lost.possible == 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__, epilog=(
        "Times are elapsed milliseconds. Align the same event in A and B with their "
        "respective start times. Only positive frame intervals wholly inside the common "
        "window count. The first and last recorded timestamps bound each file. "
        "Loss checks exclude deltas on rows at the start and include deltas on every "
        "row at the end, even when several rows share that timestamp. "
        "For host_row (formerly frame) gaps and rows_lost deltas, a range gives "
        "the definite and possible in-window counts. A consecutive-row timing "
        "break beyond 1 microsecond matters only where it intersects the common window. "
        "Exit 0 means the full request has complete frames and clear checks in both files. "
        "Exit 1 means short, empty, gapped or unknown coverage. Exit 2 means malformed input."
    ))
    parser.add_argument("a", type=Path, metavar="A.csv")
    parser.add_argument("b", type=Path, metavar="B.csv")
    parser.add_argument("--start-a-ms", required=True, type=milliseconds)
    parser.add_argument("--start-b-ms", required=True, type=milliseconds)
    parser.add_argument("--duration-ms", required=True, type=milliseconds)
    args = parser.parse_args()
    if args.duration_ms == 0:
        parser.error("--duration-ms must be positive")
    try:
        runs = [(read_rows(args.a), args.start_a_ms), (read_rows(args.b), args.start_b_ms)]
    except (OSError, ValueError) as error:
        parser.error(str(error))

    start, end = 0, args.duration_ms
    for label, (rows, origin) in zip("AB", runs):
        print(f"{label} observed_ms=[{ms(rows[0].end)}, {ms(rows[-1].end)}]  "
              f"requested_ms=[{ms(origin)}, {ms(origin + args.duration_ms)}]")
        start = max(start, rows[0].end - origin)
        end = min(end, rows[-1].end - origin)
    if start >= end:
        print("common_offset_ms=none (no positive bracketed overlap)")
        return 1
    complete = start == 0 and end == args.duration_ms
    print(f"common_offset_ms=[{ms(start)}, {ms(end)}]  bracket={'full' if complete else 'partial'}")
    for label, (rows, origin) in zip("AB", runs):
        if not summarize(label, rows, origin + start, origin + end):
            complete = False
    return 0 if complete else 1


if __name__ == "__main__":
    raise SystemExit(main())
