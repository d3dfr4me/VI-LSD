#!/usr/bin/env python3
"""Reusable A/B log analyzer for Victory-LSD benchmarks.

Requires lsd-settings.json in the repository root (run LSD-Setup.cmd / lsd-setup.ps1).
Usage:
  python lsd-compare.py base.log test.log [test2.log ...]
  python lsd-compare.py --latest 3
Names without a path are resolved under logs_dir from lsd-settings.json (or current dir).
"""
import argparse
import glob
import json
import os
import re
import statistics
import sys

ANSI = re.compile(r"\x1b\[[0-9;]*m")
FRAME_RE = re.compile(
    r"([\d.]+) fps,\s+([\d.]+) ms/frame \(.*?(\d+) draws/frame.*?\((\d+) being made\)"
)
CLOCK_RE = re.compile(
    r"nothing of ours queued ([\d.]+) ms \(the card about ([\d.]+)% busy.*?, ([\d.]+) ms of that while the submitting thread"
)
BEHIND_RE = re.compile(
    r"that thread worked ([\d.]+) ms.*?([\d.]+) ms at presents"
)
THIN_RE = re.compile(r"VICTORY_THIN\): (\d+) in ([\d.]+) ms")
PREP_RE = re.compile(
    r"preparing per frame, the submitting thread: ([\d.]+) ms in its submissions: "
    r"([\d.]+) asking the write watch.*?([\d.]+) in the lists' steps.*?"
    r"([\d.]+) for copies in the card's memory, ([\d.]+) sending the lists.*?"
    r"at the end ([\d.]+) waiting for the heaps"
)
BARRIER_RE = re.compile(
    r"enhanced_groups: skipped=(\d+) scoped=(\d+) global=(\d+)"
)
DESC_RE = re.compile(
    r"per frame ([\d.]+) changed heap pages, (\d+) slots looked at, ([\d.]+) whose record was new.*?"
    r"([\d.]+) ms \(([\d.]+) ms waited for\).*?([\d.]+) ms asking, ([\d.]+) reading and comparing, ([\d.]+) making"
)
HM_RE = re.compile(
    r"the submitting thread waited ([\d.]+) ms in ([\d.]+) preparings; ([\d.]+) rounds asked for"
)
XRAY_RE = re.compile(
    r"GPU_XRAY frame=\d+.*?wall=([\d.]+)ms busy=([\d.]+)ms \| victory_busy=([\d.]+)ms.*?rage_busy=([\d.]+)ms"
)
SL_RE = re.compile(r"DLSS per frame: ([\d.]+) upscalings by DLSS, ([\d.]+) failed")


def load_settings() -> dict:
    repo_root = os.path.dirname(os.path.abspath(__file__))
    cfg_path = os.path.join(repo_root, "lsd-settings.json")
    if not os.path.exists(cfg_path):
        sys.exit(f"ERROR: Missing {cfg_path}. Run LSD-Setup.cmd (or lsd-setup.ps1) first.")
    with open(cfg_path, "r", encoding="utf-8") as f:
        return json.load(f)


def resolve_path(arg: str, logs_dir: str) -> str:
    if os.path.exists(arg):
        return arg
    for cand in (
        os.path.join(logs_dir, arg),
        os.path.join(logs_dir, arg + ".log"),
    ):
        if os.path.exists(cand):
            return cand
    return arg


def avg(xs):
    return sum(xs) / len(xs) if xs else 0.0


def parse_log(path: str) -> dict:
    raw = open(path, "rb").read()
    txt = (
        raw.decode("utf-16", errors="ignore")
        if b"\x00" in raw[:200]
        else raw.decode("utf-8", errors="ignore")
    )
    txt = ANSI.sub("", txt)

    frames = [
        (float(a), float(b), int(c), int(d))
        for a, b, c, d in FRAME_RE.findall(txt)
    ]
    gp_all = [x for x in frames if x[2] >= 1500]
    gp_steady = [x for x in frames if x[2] >= 4000]
    tail = gp_steady[-5:] if gp_steady else gp_all[-5:]
    tail10 = gp_all[-10:]

    clocks = [
        (float(a), float(b), float(c)) for a, b, c in CLOCK_RE.findall(txt)
    ][-8:]
    beh = [(float(a), float(b)) for a, b in BEHIND_RE.findall(txt)][-8:]
    thin = [(int(a), float(b)) for a, b in THIN_RE.findall(txt)][-8:]
    prep = [[float(v) for v in m] for m in PREP_RE.findall(txt)][-8:]
    bars = [[int(v) for v in m] for m in BARRIER_RE.findall(txt)]
    descs = [[float(v) for v in m] for m in DESC_RE.findall(txt)][-5:]
    hms = [[float(v) for v in m] for m in HM_RE.findall(txt)][-5:]
    xrays = [[float(v) for v in m] for m in XRAY_RE.findall(txt)][-5:]
    sls = [(float(a), float(b)) for a, b in SL_RE.findall(txt)][-5:]

    oom = txt.lower().count("0x8007000e") + txt.lower().count("memory allocation")
    tdr = txt.lower().count("device removed") + txt.lower().count("0x887a")
    crash = txt.lower().count("0xc0000005")

    steady_ms = avg([x[1] for x in tail])
    steady_fps = avg([x[0] for x in tail])
    idle_ms = avg([x[0] for x in clocks])
    busy_pct = avg([x[1] for x in clocks])
    sub_idle = avg([x[2] for x in clocks])
    busy_ms = max(0.0, steady_ms - idle_ms) if tail and clocks else 0.0

    t10_ms = [x[1] for x in tail10]
    harm_fps = (1000.0 / avg(t10_ms)) if t10_ms else 0.0
    all_ms = [x[1] for x in gp_all]
    all_harm_fps = (1000.0 / avg(all_ms)) if all_ms else 0.0
    all_mean_fps = avg([x[0] for x in gp_all])
    peak_fps = max((x[0] for x in gp_all), default=0.0)
    med_ms = statistics.median(t10_ms) if t10_ms else 0.0
    max_ms = max(t10_ms) if t10_ms else 0.0
    hitches = sum(1 for m in t10_ms if m > 300.0)

    bar_delta = None
    if len(bars) >= 2:
        b1, b2 = bars[-2], bars[-1]
        bar_delta = (b2[0] - b1[0], b2[1] - b1[1], b2[2] - b1[2])

    return {
        "name": os.path.basename(path),
        "steady_fps": steady_fps,
        "steady_ms": steady_ms,
        "harm_fps": harm_fps,
        "all_harm_fps": all_harm_fps,
        "all_mean_fps": all_mean_fps,
        "peak_fps": peak_fps,
        "med_ms": med_ms,
        "max_ms": max_ms,
        "hitches": hitches,
        "draws": avg([x[2] for x in tail]),
        "being_made": sum(x[3] for x in tail),
        "oom": oom,
        "tdr": tdr,
        "crash": crash,
        "busy_ms": busy_ms,
        "busy_pct": busy_pct,
        "idle_ms": idle_ms,
        "sub_idle": sub_idle,
        "behind_ms": avg([x[0] for x in beh]),
        "present_wait": avg([x[1] for x in beh]),
        "thin_calls": avg([x[0] for x in thin]),
        "thin_ms": avg([x[1] for x in thin]),
        "prep_total": avg([x[0] for x in prep]),
        "prep_watch": avg([x[1] for x in prep]),
        "prep_steps": avg([x[2] for x in prep]),
        "prep_card": avg([x[3] for x in prep]),
        "prep_send": avg([x[4] for x in prep]),
        "prep_heaps": avg([x[5] for x in prep]),
        "bar_delta": bar_delta,
        "desc": [avg([x[i] for x in descs]) for i in range(8)] if descs else None,
        "hm": [avg([x[i] for x in hms]) for i in range(3)] if hms else None,
        "xray": [avg([x[i] for x in xrays]) for i in range(4)] if xrays else None,
        "dlss": avg([x[0] for x in sls]) if sls else None,
    }


def fmt_delta(val: float, base: float, unit: str = "", invert: bool = False) -> str:
    d = val - base
    if abs(d) < 0.005:
        return ""
    sign = "+" if d > 0 else ""
    return f" ({sign}{d:.2f}{unit})"


def main():
    cfg = load_settings()
    logs_dir = cfg.get("logs_dir") or "."
    ap = argparse.ArgumentParser()
    ap.add_argument("logs", nargs="*", help="Log file names or paths")
    ap.add_argument("--latest", type=int, default=0, help="Compare N most recent logs in logs_dir from lsd-settings.json")
    ap.add_argument("--json", action="store_true", help="Output parsed metrics as JSON")
    args = ap.parse_args()

    paths = [resolve_path(p, logs_dir) for p in args.logs]
    if args.latest > 0:
        found = sorted(glob.glob(os.path.join(logs_dir, "*.log")), key=os.path.getmtime, reverse=True)
        paths = list(reversed(found[: args.latest]))
    if not paths:
        ap.print_help()
        sys.exit(1)

    rows = [parse_log(p) for p in paths]
    if args.json:
        print(json.dumps(rows, indent=2))
        return
    base = rows[0]

    for i, r in enumerate(rows):
        d = (lambda k, u="": fmt_delta(r[k], base[k], u)) if i > 0 else (lambda k, u="": "")
        print(f"=== {r['name']} ===")
        print(
            f"  Steady GP  : {r['steady_fps']:.2f} FPS{d('steady_fps')} | "
            f"{r['steady_ms']:.2f} ms{d('steady_ms', 'ms')} | "
            f"draws={r['draws']:.0f} | being_made={r['being_made']} | "
            f"OOM={r['oom']} TDR={r['tdr']} CRASH={r['crash']}"
        )
        print(
            f"  Tail10     : harm={r['harm_fps']:.2f} FPS{d('harm_fps')} | "
            f"med={r['med_ms']:.1f}ms{d('med_ms', 'ms')} | "
            f"max={r['max_ms']:.1f}ms | hitches>300ms={r['hitches']}"
        )
        print(
            f"  GPU Clock  : busy={r['busy_ms']:.2f}ms{d('busy_ms', 'ms')} ({r['busy_pct']:.1f}%{d('busy_pct', '%')}) | "
            f"idle={r['idle_ms']:.2f}ms{d('idle_ms', 'ms')} "
            f"(behind_submit={r['sub_idle']:.2f}ms{d('sub_idle', 'ms')})"
        )
        print(
            f"  CPU Submit : queue::behind={r['behind_ms']:.2f}ms{d('behind_ms', 'ms')} | "
            f"present_wait={r['present_wait']:.2f}ms{d('present_wait', 'ms')} | "
            f"list::thin={r['thin_ms']:.1f}ms{d('thin_ms', 'ms')} ({r['thin_calls']:.0f} calls)"
        )
        print(
            f"  SubmitSplit: total={r['prep_total']:.2f}ms | watch={r['prep_watch']:.2f}ms | "
            f"steps={r['prep_steps']:.2f}ms{d('prep_steps', 'ms')} | "
            f"card={r['prep_card']:.2f}ms{d('prep_card', 'ms')} | "
            f"send={r['prep_send']:.2f}ms | heaps_wait={r['prep_heaps']:.2f}ms{d('prep_heaps', 'ms')}"
        )
        if r["bar_delta"]:
            sk, sc, gl = r["bar_delta"]
            print(f"  Barriers/5s: skipped=+{sk} | scoped=+{sc} | global=+{gl}")
        if r["hm"]:
            print(f"  HeapMarks  : waited={r['hm'][0]:.2f}ms in {r['hm'][1]:.1f} preps | rounds={r['hm'][2]:.1f}/f")
        if r["desc"]:
            ds = r["desc"]
            print(
                f"  SyncHeaps  : {ds[3]:.2f}ms (wait {ds[4]:.2f}ms) | {ds[0]:.0f} pages, {ds[1]:.0f} slots, "
                f"{ds[2]:.0f} mirrored | ask={ds[5]:.2f}ms read={ds[6]:.2f}ms make={ds[7]:.2f}ms"
            )
        if r["xray"]:
            xr = r["xray"]
            print(f"  GPU_XRAY   : wall={xr[0]:.2f}ms | busy={xr[1]:.2f}ms (victory={xr[2]:.2f}ms, rage={xr[3]:.2f}ms)")
        if r["dlss"] is not None:
            print(f"  DLSS       : {r['dlss']:.2f} upscalings/frame")


if __name__ == "__main__":
    main()
