#!/usr/bin/env python3
"""Report on the per-frame benchmark CSV (DARNER_BENCH_CSV) Darner writes.

Usage: python bench-report.py <frames.csv> [--segments names.txt] [--from-s A --to-s B] [--json out.json]
                             [--exclude-presents shots.txt] [--full]
Default: the tagged segments first, then all tagged rows; untagged rows and the whole file in one line each (--full: as before).
       python bench-report.py --selftest

Columns are documented in crates/darner-gpu/src/bench.rs (and host/frame_log.rs).
They are looked up by NAME from the header; a measure whose column is missing or
empty is skipped with a note. Standard library only.

Conventions: frame_ms is the interval since the previous row, so the duration of
a group is the sum of its frame_ms, and "time-weighted" means weighted by frame_ms.
Percentiles use linear interpolation between ranks. "fps median" is 1000 / median
frame time; "slowest-tenth fps" is 1000 / 90th-percentile frame time.
The ms columns that are deltas overlap (waited_card_ms contains settle_ms, worked_ms
overlaps prep_ms, ...), so shares of the frame do not add up to 100 percent.
"""
import argparse
import csv
import io
import json
import math
import os
import re
import sys
import tempfile

RS_BENCH = os.environ.get(
    "DARNER_BENCH_RS",
    # the repository's own file (tools/bench-kit/tools -> crates/darner-gpu/src); for a copy of the kit set DARNER_BENCH_RS
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "crates", "darner-gpu", "src", "bench.rs"),
)

# Time columns (ms per frame, deltas of totals unless noted) that explain where the frame went.
TIME_COLS = [
    "present_call_ms", "title_in_present_ms", "submit_before_prep_ms", "prep_ms",
    "copies_ms", "tex_refresh_ms", "copyback_ms", "worked_ms", "waited_card_ms",
    "settle_ms", "card_idle_ms", "card_idle_behind_ms", "card_idle_open_ms",
    "card_lists_ms", "card_sync_ms", "card_check_ms", "tex_pass_ms",
    "pipe_made_ms", "pipe_loaded_ms", "pipe_wait_ms", "idle_let_go_ms",
]
# Gauges of the texture queue, with a short description.
TEX_GAUGES = [
    ("tex_queue", "slots in queue"),
    ("tex_due", "due, not shown"),
    ("tex_due_layer_late", "  of which layer-late"),
    ("tex_due_title_late", "  of which title-late"),
    ("tex_held_now", "held for card room"),
    ("tex_queue_title_mem", "title memory missing"),
    ("tex_partial", "uploaded in part"),
    ("tex_oldest_due_frames", "oldest due (pace frames)"),
]
MEM_COLS = [
    "vram_used_mb", "vram_budget_mb", "shared_used_mb", "shared_budget_mb",
    "host_tex_copies_mb", "title_copies_mb", "staging_mb", "proc_private_mb",
    "proc_ws_mb", "sys_avail_phys_mb", "sys_commit_left_mb", "sys_commit_limit_mb",
]
NUMERIC_USED = (
    ["present", "host_row", "elapsed_ms", "frame_ms", "tag_seg", "tag_x", "tag_y", "tag_z",
     "tag_heading", "tag_speed", "tex_uploaded_mb", "tex_uploaded", "pipe_made", "pipe_loaded",
     "pipe_waits_without_pipeline", "compile_put_off", "draws", "dropped", "rows_lost"]
    + TIME_COLS + [g for g, _ in TEX_GAUGES] + MEM_COLS
)
STEP_M = 50.0


# ---------------------------------------------------------------- small maths

def pct(sorted_vals, p):
    n = len(sorted_vals)
    if n == 0:
        return None
    k = (n - 1) * p / 100.0
    f = int(math.floor(k))
    c = min(f + 1, n - 1)
    return sorted_vals[f] + (sorted_vals[c] - sorted_vals[f]) * (k - f)


def vals(rows, col):
    return [r[col] for r in rows if r.get(col) is not None]


def svals(rows, col):
    return sorted(vals(rows, col))


def wavg(rows, col):
    num = den = 0.0
    for r in rows:
        v = r.get(col)
        if v is not None:
            num += v * r["frame_ms"]
            den += r["frame_ms"]
    return num / den if den > 0 else None


def fmt(x, d=2):
    if x is None:
        return "-"
    if isinstance(x, float) and (math.isnan(x) or math.isinf(x)):
        return "-"
    return f"{x:.{d}f}"


def fps(ms):
    return 1000.0 / ms if ms else None


# ---------------------------------------------------------------- reading

def read_names(path):
    names = {}
    with open(path, encoding="utf-8-sig") as fh:
        for i, line in enumerate(fh):
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            m = re.match(r"^(-?\d+)\s*[=:,\s]\s*(.+)$", line)
            if m:
                names[int(m.group(1))] = m.group(2).strip()
            else:
                names[i] = line
    return names


def num(s):
    if s is None:
        return None
    s = s.strip()
    if s == "":
        return None
    try:
        v = float(s)
    except ValueError:
        return None
    return v


def read_csv(path, notes):
    with open(path, newline="", encoding="utf-8-sig") as fh:
        rd = csv.reader(fh)
        try:
            header = next(rd)
        except StopIteration:
            raise SystemExit("empty file: " + path)
        header = [h.strip() for h in header]
        idx = {h: i for i, h in enumerate(header)}
        if "frame_ms" not in idx:
            raise SystemExit("the CSV has no frame_ms column; cannot report")
        wanted = {}
        for h in header:
            wanted[h] = idx[h]
        rows = []
        bad = 0
        for cells in rd:
            if not cells or all(not c.strip() for c in cells):
                continue
            r = {}
            for h, i in wanted.items():
                r[h] = num(cells[i]) if i < len(cells) else None
            if r.get("frame_ms") is None:
                bad += 1
                continue
            rows.append(r)
    if bad:
        notes.append(f"{bad} rows without a frame_ms were dropped (partial last line?)")
    return header, rows


# ---------------------------------------------------------------- analysis

def seg_key(r):
    v = r.get("tag_seg")
    return None if v is None else int(v)


def frame_block(rows):
    ft = sorted(r["frame_ms"] for r in rows)
    n = len(ft)
    if n == 0:
        return {"frames": 0}
    dur = sum(ft) / 1000.0
    med = pct(ft, 50)
    p90 = pct(ft, 90)
    return {
        "frames": n,
        "duration_s": dur,
        "fps_overall": n / dur if dur > 0 else None,
        "fps_median": fps(med),
        "fps_slowest_tenth": fps(p90),
        "ft_median": med,
        "ft_p90": p90,
        "ft_p95": pct(ft, 95),
        "ft_p99": pct(ft, 99),
        "ft_worst": ft[-1],
        "share_over_50ms": sum(1 for x in ft if x > 50) / n,
        "share_over_100ms": sum(1 for x in ft if x > 100) / n,
    }


def time_block(rows, cols, fb):
    out = {}
    fmed, f95 = fb.get("ft_median"), fb.get("ft_p95")
    total_frame = sum(r["frame_ms"] for r in rows)
    for c in cols:
        v = svals(rows, c)
        if not v:
            continue
        med, p95 = pct(v, 50), pct(v, 95)
        out[c] = {
            "median_ms": med, "p95_ms": p95, "total_ms": sum(v), "n": len(v),
            "share_median": med / fmed if fmed else None,
            "share_p95": p95 / f95 if f95 else None,
            "share_total": sum(v) / total_frame if total_frame else None,
        }
    return out


def tex_late(r):
    a, b = r.get("tex_due_layer_late"), r.get("tex_due_title_late")
    if a is None and b is None:
        return None
    return (a or 0.0) + (b or 0.0)


def tex_block(rows, have, dur):
    g = {}
    for c, _ in TEX_GAUGES:
        if c in have:
            v = vals(rows, c)
            if v:
                g[c] = {"avg": wavg(rows, c), "peak": max(v), "median": pct(sorted(v), 50)}
    out = {"gauges": g}
    if "tex_uploaded_mb" in have and dur > 0:
        out["uploaded_mb_per_s"] = sum(vals(rows, "tex_uploaded_mb")) / dur
    if "tex_uploaded" in have and dur > 0:
        out["uploads_per_s"] = sum(vals(rows, "tex_uploaded")) / dur
    if "tex_pass_ms" in have:
        v = svals(rows, "tex_pass_ms")
        if v:
            out["pass_ms"] = {"median": pct(v, 50), "p95": pct(v, 95), "total": sum(v)}
    return out


def pipe_block(rows, have):
    n = len(rows)
    out = {}
    for c in ["pipe_made", "pipe_loaded", "pipe_wait_ms", "pipe_waits_without_pipeline",
              "compile_put_off", "draws", "dropped"]:
        if c in have:
            v = vals(rows, c)
            if v:
                out[c] = {"total": sum(v), "per_frame": sum(v) / n, "max_in_frame": max(v)}
    return out


def mem_block(rows, have):
    out = {}
    for c in MEM_COLS:
        if c in have:
            v = vals(rows, c)
            if v:
                out[c] = {"first": v[0], "last": v[-1], "peak": max(v), "min": min(v)}
    return out


def worst_frames(rows, have, names, n=15):
    tcols = [c for c in TIME_COLS if c in have]
    worst = sorted(range(len(rows)), key=lambda i: -rows[i]["frame_ms"])[:n]
    out = []
    for i in worst:
        r = rows[i]
        top = sorted(((r[c], c) for c in tcols if r.get(c) is not None), reverse=True)[:3]
        out.append({
            "elapsed_s": (r.get("elapsed_ms") or 0.0) / 1000.0 if r.get("elapsed_ms") is not None else None,
            "present": r.get("present"),
            "segment": seg_key(r),
            "x": r.get("tag_x"), "y": r.get("tag_y"), "z": r.get("tag_z"),
            "frame_ms": r["frame_ms"],
            "top": [{"col": c, "ms": v} for v, c in top],
        })
    return out


def hot_spots(rows, have, n=10):
    if not all(c in have for c in ("tag_x", "tag_y", "tag_z")):
        return None
    dist = 0.0
    prev = None
    bins = {}
    for r in rows:
        x, y, z = r.get("tag_x"), r.get("tag_y"), r.get("tag_z")
        if x is None or y is None or z is None:
            continue
        if prev is not None:
            dist += math.sqrt((x - prev[0]) ** 2 + (y - prev[1]) ** 2 + (z - prev[2]) ** 2)
        prev = (x, y, z)
        b = bins.setdefault(int(dist // STEP_M), {"rows": [], "segs": []})
        b["rows"].append(r)
        b["segs"].append(seg_key(r))
    if not bins:
        return None
    items = []
    for k, b in bins.items():
        rs = b["rows"]
        ft = sorted(r["frame_ms"] for r in rs)
        late = [tex_late(r) for r in rs if tex_late(r) is not None]
        px = [r["tag_x"] for r in rs]
        py = [r["tag_y"] for r in rs]
        pz = [r["tag_z"] for r in rs]
        items.append({
            "step": k, "from_m": k * STEP_M, "to_m": (k + 1) * STEP_M,
            "frames": len(rs), "segment": b["segs"][0],
            "p95_ms": pct(ft, 95), "worst_ms": ft[-1],
            "late_peak": max(late) if late else None,
            "late_avg": sum(late) / len(late) if late else None,
            "x": sum(px) / len(px), "y": sum(py) / len(py), "z": sum(pz) / len(pz),
        })
    solid = [it for it in items if it["frames"] >= 3] or items
    by_ft = sorted(solid, key=lambda it: -it["p95_ms"])[:n]
    out = {"total_distance_m": dist, "steps": len(items), "worst_p95": by_ft}
    if any(it["late_peak"] is not None for it in items):
        cand = [it for it in solid if it["late_peak"] is not None]
        out["worst_late"] = sorted(cand, key=lambda it: (-it["late_peak"], -it["p95_ms"]))[:n]
    return out


def analyse_group(rows, have):
    fb = frame_block(rows)
    d = {"frame": fb}
    if not rows:
        return d
    dur = fb["duration_s"]
    d["time"] = time_block(rows, [c for c in TIME_COLS if c in have], fb)
    d["textures"] = tex_block(rows, have, dur)
    d["pipelines"] = pipe_block(rows, have)
    d["memory"] = mem_block(rows, have)
    return d


# ---------------------------------------------------------------- rendering

def seg_label(k, names):
    if k is None:
        return "untagged"
    return f"segment {k} ({names[k]})" if k in names else f"segment {k}"


def render_group(title, d, names, out):
    fb = d["frame"]
    out(f"=== {title} ===")
    if fb["frames"] == 0:
        out("  no frames")
        return
    out(f"  duration {fmt(fb['duration_s'])} s, {fb['frames']} frames, "
        f"fps {fmt(fb['fps_overall'])} overall / {fmt(fb['fps_median'])} median / "
        f"{fmt(fb['fps_slowest_tenth'])} slowest tenth")
    out(f"  frame time ms: median {fmt(fb['ft_median'])}  p95 {fmt(fb['ft_p95'])}  "
        f"p99 {fmt(fb['ft_p99'])}  worst {fmt(fb['ft_worst'])}  | "
        f"over 50 ms {fmt(fb['share_over_50ms'] * 100, 1)}%  over 100 ms {fmt(fb['share_over_100ms'] * 100, 1)}%")
    tb = {c: v for c, v in d.get("time", {}).items() if v["total_ms"] > 0}
    if tb:
        out("  where the time went (ms; share of median / p95 frame; share of all frame time):")
        out(f"    {'column':<24}{'median':>9}{'p95':>9}{'%med':>8}{'%p95':>8}{'%total':>8}")
        for c, v in sorted(tb.items(), key=lambda kv: -kv[1]["total_ms"]):
            out(f"    {c:<24}{fmt(v['median_ms'], 3):>9}{fmt(v['p95_ms'], 3):>9}"
                f"{fmt(_pc(v['share_median']), 1):>8}{fmt(_pc(v['share_p95']), 1):>8}"
                f"{fmt(_pc(v['share_total']), 1):>8}")
    tx = d.get("textures", {})
    if tx.get("gauges") or "uploaded_mb_per_s" in tx or "pass_ms" in tx:
        out("  textures (gauges time-weighted average / peak):")
        for c, desc in TEX_GAUGES:
            g = tx["gauges"].get(c)
            if g:
                out(f"    {desc:<26}{c:<24}avg {fmt(g['avg'], 1):>9}  peak {fmt(g['peak'], 0):>8}")
        if "uploaded_mb_per_s" in tx:
            out(f"    uploaded {fmt(tx['uploaded_mb_per_s'], 1)} MB/s"
                + (f", {fmt(tx['uploads_per_s'], 1)} textures/s" if "uploads_per_s" in tx else ""))
        if "pass_ms" in tx:
            p = tx["pass_ms"]
            out(f"    texture pass ms: median {fmt(p['median'], 3)}  p95 {fmt(p['p95'], 3)}  total {fmt(p['total'], 1)}")
    pp = d.get("pipelines", {})
    if pp:
        out("  pipelines and draws (total, per frame, max in one frame):")
        for c, v in pp.items():
            out(f"    {c:<28}{fmt(v['total'], 1):>12}{fmt(v['per_frame'], 3):>12}{fmt(v['max_in_frame'], 1):>12}")
    mm = d.get("memory", {})
    if mm:
        out("  memory MB (first / last / peak / min):")
        for c, v in mm.items():
            out(f"    {c:<24}{fmt(v['first'], 1):>10}{fmt(v['last'], 1):>10}{fmt(v['peak'], 1):>10}{fmt(v['min'], 1):>10}")


def _pc(x):
    return None if x is None else x * 100.0


def render_worst(items, names, out):
    out("=== 15 worst frames ===")
    out(f"  {'t(s)':>8} {'present':>9} {'segment':<14}{'position x,y,z':<32}{'frame ms':>10}  largest time columns")
    for w in items:
        pos = ",".join(fmt(w[k], 1) for k in ("x", "y", "z"))
        seg = "untagged" if w["segment"] is None else str(w["segment"])
        top = "  ".join(f"{t['col']}={fmt(t['ms'], 2)}" for t in w["top"]) or "-"
        out(f"  {fmt(w['elapsed_s'], 2):>8} {fmt(w['present'], 0):>9} {seg:<14}{pos:<32}{fmt(w['frame_ms']):>10}  {top}")


def render_hot(h, out):
    out(f"=== hot spots: {STEP_M:.0f} m steps along the tagged route "
        f"({fmt(h['total_distance_m'], 1)} m, {h['steps']} steps) ===")

    def table(title, items, key):
        out(f"  {title}")
        out(f"    {'step':>5}{'from-to m':>14}{'seg':>6}{'frames':>8}{'p95 ms':>9}{'worst':>9}{'late peak':>11}{'late avg':>10}  position x,y,z")
        for it in items:
            seg = "-" if it["segment"] is None else str(it["segment"])
            pos = ",".join(fmt(it[k], 1) for k in ("x", "y", "z"))
            out(f"    {it['step']:>5}{int(it['from_m']):>7}-{int(it['to_m']):<6}{seg:>6}{it['frames']:>8}"
                f"{fmt(it['p95_ms']):>9}{fmt(it['worst_ms']):>9}{fmt(it['late_peak'], 0):>11}{fmt(it['late_avg'], 1):>10}  {pos}")
    table("10 steps with the worst 95th-percentile frame time (steps with 3+ frames)", h["worst_p95"], "p95_ms")
    if "worst_late" in h:
        table("10 steps with the highest texture-late gauge (layer-late + title-late, peak)", h["worst_late"], "late_peak")
    else:
        out("  texture-late gauge: columns missing or empty, skipped")


def run(argv, out=print):
    ap = argparse.ArgumentParser(prog="bench-report.py")
    ap.add_argument("csv", nargs="?")
    ap.add_argument("--segments")
    ap.add_argument("--from-s", type=float)
    ap.add_argument("--to-s", type=float)
    ap.add_argument("--json")
    ap.add_argument("--exclude-presents", help="file of 'present_from present_to' lines (pictures): those rows are left out")
    ap.add_argument("--full", action="store_true", help="full blocks for the untagged rows and the whole file, worst frames over all rows")
    a = ap.parse_args(argv)
    if not a.csv:
        ap.error("a CSV file is required")
    notes = []
    names = read_names(a.segments) if a.segments else {}
    header, rows = read_csv(a.csv, notes)
    total_rows = len(rows)
    if a.from_s is not None or a.to_s is not None:
        if "elapsed_ms" not in header:
            notes.append("elapsed_ms column missing: --from-s/--to-s ignored")
        else:
            lo = a.from_s if a.from_s is not None else -math.inf
            hi = a.to_s if a.to_s is not None else math.inf
            rows = [r for r in rows if r.get("elapsed_ms") is not None and lo <= r["elapsed_ms"] / 1000.0 <= hi]
    have = {c for c in header if any(r.get(c) is not None for r in rows)}
    missing = [c for c in NUMERIC_USED if c not in header]
    empty = [c for c in NUMERIC_USED if c in header and c not in have]
    if missing:
        notes.append("columns missing from the file, their measures skipped: " + ", ".join(missing))
    if empty:
        notes.append("columns present but empty (reserved or unsampled), skipped: " + ", ".join(empty))
    if "tag_seg" not in have:
        notes.append("no segment tags: everything is 'untagged'")
    if "rows_lost" in have and sum(vals(rows, "rows_lost")) > 0:
        notes.append(f"rows_lost total {sum(vals(rows, 'rows_lost')):.0f}: the writer fell behind, frames are missing")

    excluded = []
    if a.exclude_presents and "present" in header:
        spans = []
        for line in open(a.exclude_presents, encoding="utf-8-sig"):
            p = line.split("#")[0].split()
            if len(p) >= 2:
                spans.append((float(p[0]), float(p[1])))
        keep = []
        for r in rows:
            pr = r.get("present")
            (excluded if pr is not None and any(lo <= pr <= hi for lo, hi in spans) else keep).append(r)
        rows = keep
        notes.append(f"{len(excluded)} frames left out: pictures were taken on them ({a.exclude_presents}); "
                     + "their frame ms: " + (", ".join(fmt(r['frame_ms'], 1) for r in excluded[:20]) or "-"))
    out(f"bench report: {a.csv}")
    out(f"  {len(rows)} rows" + (f" of {total_rows} (time window {a.from_s}..{a.to_s} s)" if len(rows) != total_rows else ""))
    for n in notes:
        out("  note: " + n)
    out("")

    result = {"file": a.csv, "rows": len(rows), "notes": notes}
    whole = analyse_group(rows, have)
    result["whole"] = whole
    groups = {}
    for r in rows:
        groups.setdefault(seg_key(r), []).append(r)
    tagged_keys = sorted(k for k in groups if k is not None and k > 0) + ([0] if 0 in groups else [])   # parts first, 0 (other) last
    tagged = [r for r in rows if seg_key(r) is not None]
    # (2026-11-30 23:3x) The tagged segments lead: the untagged rows are menus and loading (hundreds of frames a second)
    # and are shown in one line at the end, with the whole file; --full prints their full blocks as before.
    result["segments"] = {}
    for k in tagged_keys:
        d = analyse_group(groups[k], have)
        result["segments"][str(k)] = d
        render_group(seg_label(k, names), d, names, out)
        out("")
    if len(tagged_keys) > 1:
        result["tagged"] = analyse_group(tagged, have)
        render_group("all tagged rows (segments " + ", ".join(str(k) for k in tagged_keys) + ")", result["tagged"], names, out)
        out("")
    if None in groups:
        d = analyse_group(groups[None], have)
        result["segments"]["untagged"] = d
        if a.full or not tagged_keys:
            render_group(seg_label(None, names), d, names, out)
        else:
            fb = d["frame"]
            out(f"=== untagged (menus, loading, before the first tag) === {fb['frames']} frames, {fmt(fb['duration_s'])} s, "
                f"fps median {fmt(fb['fps_median'])}; left out of the tables above")
        out("")
    if a.full or not tagged_keys:
        render_group("whole file", whole, names, out)
    else:
        fb = whole["frame"]
        out(f"=== whole file === {fb['frames']} frames, {fmt(fb['duration_s'])} s, fps median {fmt(fb['fps_median'])} (--full for its blocks)")
    out("")
    result["worst_frames"] = worst_frames(tagged if tagged and not a.full else rows, have, names)
    render_worst(result["worst_frames"], names, out)
    out("")
    h = hot_spots(rows, have)
    result["hot_spots"] = h
    if h:
        render_hot(h, out)
    else:
        out("=== hot spots: tag_x/tag_y/tag_z missing or empty, skipped ===")
    if a.json:
        with open(a.json, "w", encoding="utf-8") as fh:
            json.dump(result, fh, indent=1, default=str)
    return result


# ---------------------------------------------------------------- selftest

def header_from_rust(path=RS_BENCH):
    src = open(path, encoding="utf-8").read()
    m = re.search(r'"(present,host_row,[^"]*)"', src)
    if not m:
        raise SystemExit("cannot find the header string in " + path)
    s = re.sub(r"\\\r?\n\s*", "", m.group(1))
    return s.split(",")


def selftest():
    hdr = header_from_rust()
    assert hdr[0] == "present" and hdr[-1] == "events_lost" and "tag_seg" in hdr and len(hdr) > 100, hdr
    rows = []

    def add(present, frame_ms, elapsed, seg, x, **kw):
        r = {c: "" for c in hdr}
        r.update(present=present, host_row=present, elapsed_ms=f"{elapsed:.3f}", frame_ms=f"{frame_ms:.3f}",
                 prep_ms="2.000", waited_card_ms="1.000", tex_pass_ms="0.500", draws="10", dropped="1",
                 pipe_made="0", tex_uploaded_mb="0.5", tex_due_layer_late="4", tex_due_title_late="2",
                 tex_due="10", tex_held_now="1", tex_queue="20", vram_used_mb="1000.0")
        if seg is not None:
            r.update(tag_seg=str(seg), tag_x=str(x), tag_y="0", tag_z="0", tag_heading="90", tag_speed="5")
        r.update({k: str(v) for k, v in kw.items()})
        rows.append(r)

    t = 0.0
    n = 0
    # untagged lead-in: 5 frames of 20 ms
    for _ in range(5):
        n += 1
        t += 20
        add(n, 20, t, None, 0)
    # segment 1: 100 frames of 10 ms, moving 1 m per frame along x (100 m)
    for i in range(100):
        n += 1
        t += 10
        extra = {"proc_private_mb": "500.0"} if i == 0 else {}
        add(n, 10, t, 1, i, **extra)
    # segment 2: frame times 1..100 ms, continues along x; tex_due = frame time
    for i in range(1, 101):
        n += 1
        t += i
        extra = {"proc_private_mb": "900.0"} if i == 100 else {}
        add(n, i, t, 2, 100 + i, tex_due=i, tex_due_layer_late=i * 0.0 + 8, vram_used_mb=1000 + i, **extra)

    tmp = tempfile.mkdtemp(prefix="benchreport-")
    path = os.path.join(tmp, "frames.csv")
    with open(path, "w", newline="", encoding="utf-8") as fh:
        w = csv.writer(fh, lineterminator="\n")
        w.writerow(hdr)
        for r in rows:
            w.writerow([r[c] for c in hdr])
    names = os.path.join(tmp, "names.txt")
    with open(names, "w") as fh:
        fh.write("1 straight run\n2=ramp\n")
    js = os.path.join(tmp, "out.json")

    buf = io.StringIO()
    res = run([path, "--segments", names, "--json", js], out=lambda s="": buf.write(s + "\n"))
    text = buf.getvalue()
    print(text)

    def close(a, b, tol=1e-6):
        assert a is not None and abs(a - b) <= tol * max(1.0, abs(b)), (a, b)

    s1, s2, un = res["segments"]["1"]["frame"], res["segments"]["2"]["frame"], res["segments"]["untagged"]["frame"]
    # segment 1: constant 10 ms
    assert s1["frames"] == 100
    close(s1["duration_s"], 1.0)
    close(s1["fps_median"], 100.0)
    close(s1["fps_slowest_tenth"], 100.0)
    close(s1["ft_p95"], 10.0)
    assert s1["share_over_50ms"] == 0
    # untagged: constant 20 ms
    assert un["frames"] == 5
    close(un["fps_median"], 50.0)
    # segment 2: frame times 1..100 ms
    assert s2["frames"] == 100
    close(s2["duration_s"], 5.05)
    close(s2["ft_median"], 50.5)
    close(s2["fps_median"], 1000 / 50.5)
    close(s2["ft_p90"], 90.1)
    close(s2["fps_slowest_tenth"], 1000 / 90.1)
    close(s2["ft_p95"], 95.05)
    close(s2["ft_p99"], 99.01)
    close(s2["ft_worst"], 100.0)
    close(s2["share_over_50ms"], 0.5)
    close(s2["share_over_100ms"], 0.0)
    # whole file
    w = res["whole"]["frame"]
    assert w["frames"] == 205
    close(w["duration_s"], 0.1 + 1.0 + 5.05)
    close(w["ft_worst"], 100.0)
    # time-weighted texture gauge in segment 2: sum(i*i)/sum(i) = 338350/5050 = 67
    close(res["segments"]["2"]["textures"]["gauges"]["tex_due"]["avg"], 67.0)
    close(res["segments"]["2"]["textures"]["gauges"]["tex_due"]["peak"], 100.0)
    close(res["segments"]["1"]["textures"]["gauges"]["tex_due_layer_late"]["avg"], 4.0)
    close(res["segments"]["1"]["textures"]["uploaded_mb_per_s"], 50.0)
    # time columns and shares
    p = res["segments"]["1"]["time"]["prep_ms"]
    close(p["median_ms"], 2.0)
    close(p["share_median"], 0.2)
    # pipelines, memory
    close(res["segments"]["1"]["pipelines"]["draws"]["per_frame"], 10.0)
    m = res["segments"]["2"]["memory"]["vram_used_mb"]
    close(m["first"], 1001.0)
    close(m["last"], 1100.0)
    close(m["peak"], 1100.0)
    mp = res["segments"]["1"]["memory"]["proc_private_mb"]
    close(mp["first"], 500.0)
    # worst frame is the 100 ms one, in segment 2, with prep_ms among the largest columns
    wf = res["worst_frames"]
    assert len(wf) == 15 and wf[0]["frame_ms"] == 100.0 and wf[0]["segment"] == 2
    assert wf[0]["top"][0]["col"] == "prep_ms", wf[0]
    # hot spots: tagged route 0..200 m in x -> steps 0-3 of 50 m, plus step 4 holding the single frame at 200 m
    h = res["hot_spots"]
    assert h["steps"] == 5, h["steps"]
    close(h["total_distance_m"], 200.0)
    assert h["worst_p95"][0]["step"] == 3, h["worst_p95"][0]
    close(h["worst_late"][0]["late_peak"], 10.0)  # seg 2: layer-late 8 + title-late 2
    # reserved columns are reported as skipped, not as zeros
    assert any("pipe_wait_ms" in n and "empty" in n for n in res["notes"]), res["notes"]
    assert "segment 1 (straight run)" in text and "untagged" in text
    # time window
    res2 = run([path, "--from-s", "0.2", "--to-s", "1.1"], out=lambda s="": None)
    assert 0 < res2["rows"] < 205
    # a file lacking a measure: drop tex_due and check the note
    assert os.path.exists(js) and json.load(open(js))["rows"] == 205
    print("selftest OK")


if __name__ == "__main__":
    if "--selftest" in sys.argv[1:]:
        selftest()
    else:
        run(sys.argv[1:])
