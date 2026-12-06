#!/usr/bin/env python3
"""Benchmark runner and detailed scorer for VIctoryLSD (reads lsd-settings.json from repo root)."""
import argparse, json, math, os, re, shlex, statistics, subprocess, sys

BASE_ENV = {
    # Paths & logging
    "VICTORY_LOG": "warn,victory_gpu::telemetry=info,victory_gpu::list::thin=info,victory_gpu::queue=info,victory_gpu::host=info,victory_gpu::streamline=info,victory_gpu::sampled=info",
    # Core performance & VRAM budget (8 GB RTX 4060)
    "VICTORY_FRAME_INTERVAL_US": "1000",
    "VICTORY_KEEP_FREED": "0",
    "VICTORY_WINDOW_KB": "128",
    "VICTORY_CARD_BUFFERS": "1",
    "VICTORY_CARD_BUFFERS_MIN_KB": "64",
    "VICTORY_CARD_BUFFERS_MB": "1024",
    "VICTORY_WINDOWS_BAR_MB": "512",
    "VICTORY_SKIP_BINK": "1",
    "VICTORY_PIPELINE_WORKERS": "4",
    "VICTORY_TEXTURE_ROOM_PERCENT": "88",
    "VICTORY_CARD_ROOM_FOR_TARGETS_MB": "1600",
    "VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS": "20000",
    # Upstream memory stack (big win on 9ce3cf9)
    "VICTORY_HELPER_PRIORITY": "1",
    "VICTORY_SLOT_EVICT": "1",
    "VICTORY_ALLOCATOR_TRIM": "1",
    "VICTORY_BUDGET_PACK": "1",
    # Local winners
    "VICTORY_TEXTURE_MAX": "512",
    "VICTORY_CAPTION_UPTIME": "1",
    # Command recording & sync
    "VICTORY_THIN": "1",
    "VICTORY_THIN_THREADS": "4",
    "VICTORY_JOIN_PARTS": "4",
    "VICTORY_RELAY": "2",
    "VICTORY_RELAY_COPY": "1",
    "VICTORY_WIDE_BACK": "1",
    "VICTORY_CARD_REHASH_RUNS": "1",
    "VICTORY_JOIN_COPIES": "1",
    "VICTORY_CARD_STEPS": "2",
    "VICTORY_CARD_AWAKE": "1",
    "VICTORY_INDIRECT_WINDOW": "1",
    "VICTORY_INDIRECT_BATCH": "2",
    "VICTORY_UPLOAD_AHEAD": "1",
    "VICTORY_SHOW_AFTER": "1",
    "VICTORY_MAP_THREADS": "1",
    "VICTORY_WC_NO_BACK": "1",
    "VICTORY_WC_NO_BACK_MIN_KB": "1024",
    "VICTORY_SOFT_VIEWS": "copies",
    # Texture pool & uploads
    "VICTORY_TEXTURE_POOL": "1",
    "VICTORY_RIPE_BLOCKS": "0",
    "VICTORY_TEXTURE_NO_WAIT": "1",
    "VICTORY_TEXTURE_CATCHUP": "0",
    "VICTORY_TEXTURE_STAGE_MS": "16",
    "VICTORY_LEVELS_ON_DEMAND": "0",
    "VICTORY_PRELUDE_UPLOADS": "1",
    "VICTORY_SHOW_NEW_LATER": "1",
    "VICTORY_POOL_SMALL": "0",
    "VICTORY_TABLED_REREAD": "1",
    "VICTORY_QUEUE_HOST_TEXTURES": "0",
    # Descriptor heap sync
    "VICTORY_HEAP_SYNC_FIRST": "1",
    "VICTORY_SYNC_IN_PLACE": "1",
    "VICTORY_SPANS_QUICK": "1",
    "VICTORY_SYNC_FINE": "1",
    "VICTORY_HEAP_SYNC_AT_SUBMIT": "1",
    # Visuals / shaders / UI
    "VICTORY_AMBIENT": "0.8",
    "VICTORY_AMBIENT_AIR": "1.5",
    "VICTORY_AMBIENT_SPECULAR": "1",
    "VICTORY_EARLY_DEPTH": "1",
    "VICTORY_NAN_SCRUB": "1",
    "VICTORY_LEAVE_OUT": "02384a60fda6f2d0,731a39171b568298",
    "VICTORY_PIPELINE_BOOK": "1",
    "VICTORY_PANEL": "0",
    "VICTORY_DEBUG_HUD": "0",
}

CHAMPION_ENV = {
    "VICTORY_BVH_NO_HIT": "1",
    "VICTORY_RT_SKIP_DEAD": "0",
    "VICTORY_RT_SKIP_GATHER_COPY": "0",
    "VICTORY_AMBIENT": "0.8",
    "VICTORY_AMBIENT_MOST": "4.0",
    "VICTORY_AMBIENT_SETTLE": "0",
    "VICTORY_AMBIENT_REFLECT": "0",
    "VICTORY_AMBIENT_SPECULAR": "1",
    "VICTORY_AMBIENT_AIR": "1.5",
    "VICTORY_WAIT_RESIDENT": "textures",
    "VICTORY_UPLOAD_POOL_MB": "64",
    "VICTORY_ALLOCATOR_TRIM_S": "10",
    "VICTORY_WC_NO_BACK_MIN_KB": "64",
    "VICTORY_LSD_GIANT_NO_BACK": "all",
    "VICTORY_LSD_TEX_COOL_FRAMES": "2",
    "VICTORY_LSD_TEX_HASH_EVERY": "64",
    "VICTORY_LSD_UNMAP_EVICT": "0",
    "VICTORY_LSD_TEX_POOL_TRIM": "1",
    "VICTORY_LSD_ASYNC_BURY": "1",
    # Full-res textures + 4 KiB small-texture packing (-1.36 GB VRAM) + zero pre-alloc
    "VICTORY_TEXTURE_MAX": "",
    "VICTORY_POOL_SMALL": "1",
    "VICTORY_BUFFERS_AHEAD": "0",
    "VICTORY_WINDOWS_BAR_MB": "2048",
    "VICTORY_LSD_BAR_ROOM_PERCENT": "91",
    "VICTORY_TEXTURE_ROOM_PERCENT": "97",
    "VICTORY_CARD_ROOM_FOR_TARGETS_MB": "512",
    # Victory-LSD RAM & driver Working Set trim stack
    "VICTORY_LSD_DEDUP_LOOSE": "1",
    "VICTORY_LSD_LAZY_STAGING": "1",
    "VICTORY_LSD_STAGING_DECOMMIT": "1",
    "VICTORY_LSD_STAGING_TRIM": "1",
    "VICTORY_LSD_LAZY_LIST_HOST": "1",
    # Idle HostList pool cap (values: 16..=512; use 256 — must exceed ~210 lists/frame).
    # 64 -> 256 stopped per-frame HostList destroy + unpooled CreateCommittedResource in open_batch:
    # bopen -72.5% (8.19s -> 2.51s/15s), All GP harm 14.30 -> 19.05 FPS (Late16+ 21.46), -354 MB WS.
    "VICTORY_LSD_IDLE_LIST_CAP": "256",
    # Idle prelude command list/allocator pool cap (values: 8..=256; use 192 — GTA VI uses
    # 60-74 preludes/frame, up to 183 alive). 32 -> 192 cut prelude cost/sub -19% (34.5 -> 28.0 us),
    # lowered med frame to 50.0ms (Tail10 49.2ms), and improved RAM (-1.0 GB WS, minAvail 1688 MB).
    "VICTORY_LSD_PRELUDE_CAP": "192",
    "VICTORY_LSD_SEND_SPARE_MB": "64",
    "VICTORY_LSD_RING_HOOK": "1",
    "VICTORY_LSD_FRAME_HEAP": "1",
    # Verified GPU + CPU optimization stack (P0-P5 + warm static-sampler library)
    "VICTORY_LSD_SMART_BARRIERS": "1",
    "VICTORY_LSD_DYN_MESH": "1",
    "VICTORY_SEND_BAR": "1",
    "VICTORY_WATER_LIGHT": "0",
    "VICTORY_LIBRARY_STATIC_SAMPLERS": "1",
    "VICTORY_LSD_FAST_LISTED": "1",
    "VICTORY_HELPER_PRIORITY": "2",
    "VICTORY_LSD_SUBMIT_PRIO": "1",
    "VICTORY_LSD_ASYNC_PRELUDE": "1",
    "VICTORY_LSD_SUBMIT_STEAL": "1",
    "VICTORY_LSD_EXACT_READBACK": "1",
    "VICTORY_LSD_STREAM05": "1",
    "VICTORY_LSD_GFX09": "1",
    "VICTORY_LSD_LOOSE_SLOT_EVICT": "1",
    "VICTORY_LSD_FAST_DYNAMIC_DROP": "1",
    "VICTORY_LSD_SHADER_TRIM": "1",
    "VICTORY_LSD_DXIL_TRIM": "1",
    "VICTORY_LSD_NVPH_TRIM": "1",
    "VICTORY_LSD_HEAP_TRIM": "1",
    "VICTORY_LSD_KEEP_INDIRECT_BATCH": "1",
    "VICTORY_LSD_DIRECT_CACHE": "1",
    "VICTORY_THIN_THREADS": "5",
    "VICTORY_TEXTURE_CATCHUP": "1",
    # Offload normal per-frame heap_textures off thin workers onto dedicated victory-tex thread
    # (values: 1=on [recommended], 0/unset=inline). Drops thin-worker heap_textures stall from
    # 10-21ms/f -> 0.0ms/f and submit tex prep 3.5 -> 1.2ms/f; neutral on 6C saturation, helps 8C+.
    "VICTORY_LSD_ASYNC_HEAP_TEX": "1",
}

PAT = re.compile(
    r'INFO victory_gpu::host:\s+([\d.]+) fps,\s+([\d.]+) ms/frame\s+\(([\d.]+) preparing:\s+copies\s+([\d.]+) ms\s+([\d.]+) MB,\s+textures\s+([\d.]+) ms\s+([\d.]+) MB;\s+([\d.]+) on the GPU;\s+([\d.]+) copying back\s+([\d.]+) MB\),\s+(\d+) draws/frame'
)
MEM_PAT = re.compile(
    r'memory:\s+card\s+([\d.]+)\s+/\s+([\d.]+)\s+MB.*shared\s+([\d.]+)\s+MB'
)
ANSI = re.compile(r'\x1b\[[0-9;]*m')


def score_log(path: str):
    raw = open(path, "rb").read()
    txt = raw.decode("utf-16", errors="ignore") if b"\x00" in raw[:200] else raw.decode("utf-8", errors="ignore")
    lines = [ANSI.sub("", l).rstrip() for l in txt.splitlines()]
    oom_count = sum(1 for l in lines if "0x8007000E" in l or "memory allocation" in l.lower())
    tdr_count = sum(1 for l in lines if "device removed" in l.lower() or "0x887A" in l)
    crash_count = sum(1 for l in lines if "0xc0000005" in l.lower())

    rows = []
    for l in lines:
        m = PAT.search(l)
        if m:
            # [fps, frame, prep, copy, copy_mb, tex, tex_mb, gpu, back, back_mb, draws]
            rows.append([float(x) for x in m.groups()])

    # Gameplay starts once draws/frame >= 1500 (past loading screen / title)
    start_idx = next((i for i, r in enumerate(rows) if r[10] >= 1500), None)
    if start_idx is None:
        print(f"=== {os.path.basename(path)} (NO GAMEPLAY, samples={len(rows)}, oom={oom_count}, tdr={tdr_count}, crash={crash_count}) ===")
        return None

    gp = rows[start_idx:]
    t10 = gp[-10:] if len(gp) >= 10 else gp

    def stats(subset):
        n = len(subset)
        frames = [r[1] for r in subset]
        fpss = [r[0] for r in subset]
        mean_f = sum(frames) / n
        harm = 1000.0 / mean_f if mean_f > 0 else 0.0
        mean_fps = sum(fpss) / n
        peak_fps = max(fpss)
        med_f = statistics.median(frames)
        sf = sorted(frames)
        p90_f = sf[min(n - 1, int(math.ceil(0.9 * n)) - 1)]
        max_f = max(frames)
        stdev_f = statistics.stdev(frames) if n > 1 else 0.0
        hitches = sum(1 for f in frames if f > 300.0)
        avg = lambda idx: sum(r[idx] for r in subset) / n
        return {
            "n": n, "harm": harm, "mean": mean_fps, "peak": peak_fps,
            "frame": mean_f, "med": med_f, "p90": p90_f, "max": max_f, "stdev": stdev_f,
            "hitches": hitches,
            "prep": avg(2), "copy": avg(3), "tex": avg(5), "gpu": avg(7), "back": avg(8),
            "draws": avg(10),
        }

    s_all = stats(gp)
    s_e15 = stats(gp[:15])
    s_l16 = stats(gp[15:]) if len(gp) > 15 else s_all
    s_t10 = stats(t10)
    si700 = next((i for i, r in enumerate(rows) if r[10] >= 700), start_idx)
    s_700 = stats(rows[si700:])

    last_unmap = next((l.split("[LSD-UNMAP-EVICT]", 1)[-1].strip() for l in reversed(lines) if "[LSD-UNMAP-EVICT]" in l), None)
    last_bury = next((l.split("[LSD-ASYNC-BURY]", 1)[-1].strip() for l in reversed(lines) if "[LSD-ASYNC-BURY]" in l), None)
    last_port = next((l.split("victory_gpu::host:", 1)[-1].strip() for l in reversed(lines) if "ported" in l.lower() and "victory_gpu::host:" in l), None)
    press_free = [int(m.group(1)) for l in lines for m in [re.search(r"physical_free_mib=(\d+)", l)] if m]

    print(f"=== {os.path.basename(path)} ===")
    print(f"  GP samples   : {s_all['n']} (skip {start_idx}) | OOM={oom_count} TDR={tdr_count} CRASH={crash_count}")
    print(f"  All GP FPS   : harm={s_all['harm']:.2f}  mean={s_all['mean']:.2f}  peak={s_all['peak']:.2f}  (vs golden 6.69: {s_all['harm']-6.69:+.2f} | vs unmap-v3 7.44: {s_all['harm']-7.44:+.2f})")
    print(f"  All GP Frame : med={s_all['med']:.1f}ms  p90={s_all['p90']:.1f}ms  max={s_all['max']:.1f}ms  hitches>300ms={s_all['hitches']}")
    print(f"  Early 1-15   : harm={s_e15['harm']:.2f}  med={s_e15['med']:.1f}ms  max={s_e15['max']:.1f}ms  hitches={s_e15['hitches']}  (vs unmap-v3 4.72: {s_e15['harm']-4.72:+.2f})")
    print(f"  Late 16+     : harm={s_l16['harm']:.2f}  med={s_l16['med']:.1f}ms  max={s_l16['max']:.1f}ms  hitches={s_l16['hitches']}  (vs unmap-v3 19.41: {s_l16['harm']-19.41:+.2f})")
    print(f"  Draws>=700   : harm={s_700['harm']:.2f}  med={s_700['med']:.1f}ms  max={s_700['max']:.1f}ms  hitches={s_700['hitches']}  (n={s_700['n']})")
    print(f"  Tail10 FPS   : harm={s_t10['harm']:.2f}  mean={s_t10['mean']:.2f}  peak={s_t10['peak']:.2f}  avg={s_t10['frame']:.1f}ms  med={s_t10['med']:.1f}ms  stdev={s_t10['stdev']:.1f}ms")
    print(f"  Tail10 Split : prep={s_t10['prep']:.1f} (copy={s_t10['copy']:.1f} / tex={s_t10['tex']:.1f})  gpu={s_t10['gpu']:.1f}  back={s_t10['back']:.1f}  draws={s_t10['draws']:.0f}")
    if press_free:
        print(f"  RAM Pressure : {len(press_free)}x (min physical_free={min(press_free)} MiB)")
    if last_unmap:
        print(f"  Unmap Evict  : {last_unmap}")
    if last_bury:
        print(f"  Async Bury   : {last_bury}")
    if last_port:
        print(f"  Port Consts  : {last_port}")

    # Slowest GP frames with UTC timestamp for paging correlation
    gp_ts_rows = []
    gp_seen = 0
    for l in lines:
        m = PAT.search(l)
        if m:
            vals = [float(x) for x in m.groups()]
            if gp_seen >= start_idx:
                tm = re.search(r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})", l)
                ts = tm.group(1) + "Z" if tm else "?"
                gp_ts_rows.append((vals[1], ts, vals))
            gp_seen += 1
    if gp_ts_rows:
        slowest = sorted(gp_ts_rows, key=lambda x: x[0], reverse=True)[:3]
        print("  Slowest GP   : " + " | ".join(f"{ts} {ms:.1f}ms (prep={v[2]:.1f},copy={v[3]:.1f},tex={v[5]:.1f},d={v[10]:.0f})" for ms, ts, v in slowest))

    mem_csv = os.path.splitext(path)[0] + ".mem.csv"
    if os.path.exists(mem_csv):
        mrows = []
        with open(mem_csv, encoding="utf-8-sig", errors="ignore") as f:
            hdr = f.readline()
            for line in f:
                parts = line.strip().split(",")
                if len(parts) == 10:
                    try:
                        mrows.append((parts[0], [float(x) for x in parts[1:]]))
                    except ValueError:
                        pass
        if mrows:
            # cols: 0=pi, 1=pr, 2=po, 3=avail, 4=commit_gb, 5=ws, 6=priv, 7=gsh, 8=gded
            min_av = min(r[1][3] for r in mrows)
            max_cm = max(r[1][4] for r in mrows)
            max_ws = max(r[1][5] for r in mrows)
            max_pv = max(r[1][6] for r in mrows)
            max_pg = max(max(0.0, r[1][6] - r[1][5]) for r in mrows)
            max_gs = max(r[1][7] for r in mrows)
            max_gd = max(r[1][8] for r in mrows)
            sum_pi = sum(r[1][0] for r in mrows)
            max_pi = max(r[1][0] for r in mrows)
            max_pr = max(r[1][1] for r in mrows)
            max_po = max(r[1][2] for r in mrows)
            spikes = sum(1 for r in mrows if r[1][0] >= 500.0)
            print(f"  Paging/RAM   : minAvail={min_av:.0f}MB | maxCommit={max_cm:.2f}GB | maxWS={max_ws:.0f}MB | maxPriv={max_pv:.0f}MB | maxPagedOut={max_pg:.0f}MB | maxGpuSh={max_gs:.0f}MB | maxGpuDed={max_gd:.0f}MB")
            print(f"  Hard Faults  : sumPagesIn={sum_pi:.0f} | maxPagesIn/s={max_pi:.0f} | maxReads/s={max_pr:.0f} | maxPagesOut/s={max_po:.0f} | spikes>=500/s={spikes}")
            top_pg = sorted(mrows, key=lambda r: r[1][0], reverse=True)[:5]
            for ts, v in top_pg:
                if v[0] > 0:
                    print(f"    page-spike : {ts} in={v[0]:.0f}/s rd={v[1]:.0f}/s out={v[2]:.0f}/s avail={v[3]:.0f}MB ws={v[5]:.0f}MB priv={v[6]:.0f}MB gSh={v[7]:.0f}MB gDed={v[8]:.0f}MB")
    xray_pat = re.compile(
        r'GPU_XRAY frame=\d+ spans=(\d+).*wall=([\d.]+)ms busy=([\d.]+)ms \| victory_busy=([\d.]+)ms.*?\[([^\]]*)\] \| rage_busy=([\d.]+)ms.*?\[([^\]]*)\]'
    )
    xrows = []
    for l in lines:
        xm = xray_pat.search(l)
        if xm and int(xm.group(1)) >= 1000:
            spans = int(xm.group(1))
            wall, busy, vbusy, rbusy = float(xm.group(2)), float(xm.group(3)), float(xm.group(4)), float(xm.group(6))
            vdet, rdet = xm.group(5), xm.group(7)
            def pick(txt, key):
                km = re.search(rf'{key}=([\d.]+)ms', txt)
                return float(km.group(1)) if km else 0.0
            xrows.append((spans, wall, busy, max(0.0, wall - busy), vbusy, pick(vdet, 'card_upload'), pick(vdet, 'indirect_clamp'), rbusy, pick(rdet, 'IND'), pick(rdet, 'MESH'), pick(rdet, 'CS'), pick(rdet, 'GFX')))
    if xrows:
        med = lambda i: statistics.median(r[i] for r in xrows)
        print(f"  GPU_XRAY ({len(xrows)}f): spans={med(0):.0f} | busy={med(2):.2f}ms  idle={med(3):.2f}ms  wall={med(1):.2f}ms")
        print(f"    victory    : {med(4):.2f}ms (card_upload={med(5):.2f}ms, indirect_clamp={med(6):.2f}ms)")
        print(f"    rage       : {med(7):.2f}ms (IND={med(8):.2f}ms, MESH={med(9):.2f}ms, CS={med(10):.2f}ms, GFX={med(11):.2f}ms)")
    return {"all": s_all, "e15": s_e15, "l16": s_l16, "t10": s_t10, "oom": oom_count, "tdr": tdr_count, "crash": crash_count}



def load_settings() -> tuple[str, dict]:
    repo_root = os.path.dirname(os.path.abspath(__file__))
    cfg_path = os.path.join(repo_root, "lsd-settings.json")
    if not os.path.exists(cfg_path):
        sys.exit(
            f"ERROR: Missing {cfg_path}.\n"
            "Run LSD-Setup.cmd (or lsd-setup.ps1) in the repository root to configure Victory-LSD first."
        )
    with open(cfg_path, "r", encoding="utf-8") as f:
        return repo_root, json.load(f)


def build_env_from_settings(cfg: dict, force_champ: bool = False) -> dict:
    env = dict(BASE_ENV)
    cache_dir = cfg.get("cache_dir", "")
    data_dir = cfg.get("data_dir", "")
    if cache_dir:
        env["VICTORY_CACHE"] = cache_dir
        env["VICTORY_CACHE_DIR"] = cache_dir
    if data_dir:
        env["VICTORY_DATA"] = data_dir
        env["VICTORY_DATA_DIR"] = data_dir

    preset = cfg.get("vram_preset", "8gb_champ")
    if force_champ or preset in ("8gb_champ", "over_8gb_champ", "under_8gb"):
        for k, v in CHAMPION_ENV.items():
            if v == "":
                env.pop(k, None)
            else:
                env[k] = v
        champ_txt = os.path.join(os.path.dirname(os.path.abspath(__file__)), "champ.txt")
        if os.path.exists(champ_txt):
            with open(champ_txt, "r", encoding="utf-8", errors="ignore") as cf:
                for raw in cf:
                    line = raw.split("#", 1)[0].strip()
                    if not line or "=" not in line:
                        continue
                    ck, cv = line.split("=", 1)
                    ck, cv = ck.strip(), cv.strip()
                    if not ck:
                        continue
                    if cv == "":
                        env.pop(ck, None)
                    else:
                        env[ck] = cv

    if preset == "under_8gb":
        env["VICTORY_TEXTURE_MAX"] = "512"
        env["VICTORY_TEXTURE_ROOM_PERCENT"] = "90"
        env["VICTORY_CARD_BUFFERS_MB"] = "512"
        env["VICTORY_LSD_UNMAP_EVICT"] = "1"
        env["VICTORY_LSD_LOOSE_IDLE_EVICT"] = "1"

    # Max VRAM override: "auto" follows the budget Windows gives the process
    vram_limit = str(cfg.get("vram_limit_mb") or "").strip()
    if vram_limit.isdigit() and int(vram_limit) > 0:
        env["VICTORY_VRAM_LIMIT_MB"] = vram_limit

    env["VICTORY_SKIP_BINK"] = "1" if cfg.get("skip_bink", True) else "0"

    # Keep LOOSE windows in RAM (don't cache in VRAM)
    if cfg.get("keep_loose_in_ram") or preset == "under_8gb":
        env["VICTORY_WINDOWS_BAR_MB"] = "0"
        env["VICTORY_CARD_WINDOWS_MB"] = "0"

    # Normal CPU/slot eviction high & low thresholds (8 GB and lower share --champ 85%/75%)
    def_high = 90 if preset == "over_8gb_champ" else 85
    def_low = 85 if preset == "over_8gb_champ" else 75
    if cfg.get("slot_evict_override"):
        high_pct = int(cfg.get("slot_evict_high_percent") or def_high)
        low_pct = int(cfg.get("slot_evict_low_percent") or def_low)
    else:
        high_pct, low_pct = def_high, def_low
    env["VICTORY_SLOT_EVICT"] = "1"
    env["VICTORY_SLOT_EVICT_PERCENT"] = str(high_pct)
    env["VICTORY_SLOT_EVICT_LOW_PERCENT"] = str(low_pct)

    # Opt-in aggressive shader-flagged VRAM eviction (only when explicitly enabled in settings)
    if cfg.get("aggressive_sampled_evict"):
        env["VICTORY_SAMPLED_MARKS"] = "1"
        env["VICTORY_SAMPLED_EVICT"] = "1"
    else:
        env.pop("VICTORY_SAMPLED_MARKS", None)
        env.pop("VICTORY_SAMPLED_EVICT", None)

    return env


def main():
    repo_root, cfg = load_settings()
    norm_repo = os.path.normcase(os.path.abspath(repo_root)).rstrip("\\/")
    for key in ("work_dir", "cache_dir", "data_dir"):
        val = (cfg.get(key) or "").strip()
        if val:
            norm_val = os.path.normcase(os.path.abspath(val)).rstrip("\\/")
            if norm_val == norm_repo or norm_val.startswith(norm_repo + os.sep) or os.path.exists(os.path.join(val, ".victory-root")):
                sys.exit(f"ERROR: {key} ({val!r}) cannot be inside the repository folder ({repo_root!r}). Run LSD-Setup.cmd and pick a Working Directory outside the repo.")

    default_exe = cfg.get("victory_exe") or os.path.join("target", "release", "VIctoryLSD.exe")
    if not os.path.isabs(default_exe):
        default_exe = os.path.join(repo_root, default_exe)

    ap = argparse.ArgumentParser()
    ap.add_argument("--name", help="Run name (creates <logs_dir>\\<name>.log)")
    ap.add_argument("--exe", default=default_exe)
    ap.add_argument("--duration", type=int, default=210)
    ap.add_argument("--champ", action="store_true", help="Apply verified CHAMPION_ENV on top of BASE_ENV")
    ap.add_argument("--set", action="append", default=[], help="KEY=VAL (empty VAL unsets)")
    ap.add_argument("--score-only", help="Just score an existing log file")
    args = ap.parse_args()

    if args.score_only:
        score_log(args.score_only)
        return

    if not args.name:
        ap.error("--name is required unless --score-only is given")

    game_exe = cfg.get("game_exe", "")
    if not game_exe or not os.path.exists(game_exe):
        sys.exit(f"ERROR: game_exe not found ({game_exe!r}). Run LSD-Setup.cmd to configure it.")

    logs_dir = cfg.get("logs_dir") or os.path.join(repo_root, "logs")
    os.makedirs(logs_dir, exist_ok=True)
    console_profile = cfg.get("console_profile") or "series-s"

    env = build_env_from_settings(cfg, force_champ=args.champ)
    # BCPack offload to another machine running lsd-offload, as lsd-play.ps1
    # does (an IP, optionally :port; empty: off). --set VICTORY_OFFLOAD= turns it off.
    offload_ip = str(cfg.get("offload_ip") or "").strip()
    if offload_ip:
        env["VICTORY_OFFLOAD"] = offload_ip
    for item in args.set:
        if "=" not in item:
            ap.error(f"Invalid --set {item!r}")
        k, v = item.split("=", 1)
        if v == "":
            env.pop(k, None)
        else:
            env[k] = v

    log_path = os.path.join(logs_dir, f"{args.name}.log")
    if os.path.exists(log_path):
        try:
            os.remove(log_path)
        except OSError:
            pass

    mem_hud_dir = (cfg.get("mem_hud_dir") or "").strip()
    press_enter = (cfg.get("press_enter_exe") or "").strip()
    if press_enter and not os.path.isabs(press_enter):
        press_enter = os.path.join(repo_root, press_enter)

    enter_status = os.path.join(mem_hud_dir, "enter-status.txt") if mem_hud_dir else ""
    if enter_status and os.path.exists(enter_status):
        try:
            os.remove(enter_status)
        except OSError:
            pass

    exe_img = os.path.basename(args.exe) or "VIctoryLSD.exe"
    subprocess.run(["taskkill", "/F", "/IM", exe_img], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if press_enter:
        subprocess.run(["taskkill", "/F", "/IM", os.path.basename(press_enter)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if cfg.get("strip_ram_before_bench"):
        strip_ps1 = os.path.join(repo_root, "strip-ram-live.ps1")
        if os.path.exists(strip_ps1):
            subprocess.run(["powershell", "-ExecutionPolicy", "Bypass", "-File", strip_ps1], check=False)

    import time

    victory_env = dict(env)
    victory_env["VICTORY_LOG_FILE"] = log_path
    v_args = ["run", game_exe, "--console", console_profile, "--execute"]
    extra_launch = (cfg.get("launch_extra_flags") or "").strip()
    if extra_launch:
        for tok in shlex.split(extra_launch, posix=False):
            tok = tok.strip('"')
            if tok == "--champ":
                continue
            m_kv = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$", tok)
            if m_kv:
                if m_kv.group(2) == "":
                    victory_env.pop(m_kv.group(1), None)
                else:
                    victory_env[m_kv.group(1)] = m_kv.group(2)
            else:
                v_args.append(tok)

    use_memhud = bool(mem_hud_dir and os.path.isdir(mem_hud_dir))
    req_path = os.path.join(mem_hud_dir, "launch-req.txt") if use_memhud else ""
    res_path = os.path.join(mem_hud_dir, "launch-res.txt") if use_memhud else ""

    def spawn_via_memhud(exe_path, arg_list, extra_env=None):
        if os.path.exists(res_path):
            try:
                os.remove(res_path)
            except OSError:
                pass
        lines = [exe_path, "\t".join(arg_list)]
        if extra_env:
            for k, v in extra_env.items():
                lines.append(f"{k}={v}")
        tmp_req = req_path + ".tmp"
        with open(tmp_req, "w", encoding="utf-8", newline="\n") as f:
            f.write("\n".join(lines) + "\n")
        os.replace(tmp_req, req_path)
        for _ in range(40):
            if os.path.exists(res_path):
                txt = open(res_path, encoding="utf-8", errors="ignore").read().strip()
                if txt:
                    return txt
            time.sleep(0.25)
        return "ERROR: timeout waiting for mem-hud launch-res.txt"

    direct_proc = None
    pe_proc = None
    if use_memhud:
        res_v = spawn_via_memhud(args.exe, v_args, victory_env)
        print("VIctoryLSD:", res_v)
        m = re.search(r"LAUNCHED PID=(\d+)", res_v)
        if not m:
            print(f"ERROR: mem-hud failed to launch {exe_img}")
            sys.exit(1)
        vpid = m.group(1)
        if press_enter and os.path.exists(press_enter):
            print("press-enter:", spawn_via_memhud(press_enter, [vpid]))
    else:
        run_env = {k: v for k, v in os.environ.items() if not k.startswith("VICTORY_")}
        run_env.update(victory_env)
        direct_proc = subprocess.Popen([args.exe, *v_args], env=run_env)
        vpid = str(direct_proc.pid)
        print(f"VIctoryLSD: LAUNCHED PID={vpid} (direct)")
        if press_enter and os.path.exists(press_enter):
            pe_proc = subprocess.Popen([press_enter, vpid])

    if args.duration <= 0:
        print(f"Launched with no time limit (PID {vpid}); log: {log_path}")
        return

    mem_csv = os.path.join(logs_dir, f"{args.name}.mem.csv")
    if os.path.exists(mem_csv):
        try:
            os.remove(mem_csv)
        except OSError:
            pass
    sampler_ps1 = os.path.join(repo_root, "lsd-mem-sampler.ps1")
    sampler_proc = None
    if os.path.exists(sampler_ps1):
        sampler_proc = subprocess.Popen(
            ["powershell", "-ExecutionPolicy", "Bypass", "-File", sampler_ps1, "-Vpid", vpid, "-OutCsv", mem_csv],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    t0 = time.monotonic()
    ingame_at = None
    max_total = args.duration + 120
    while True:
        time.sleep(2)
        now = time.monotonic()
        if ingame_at is None and os.path.exists(log_path):
            try:
                txt = open(log_path, encoding="utf-8", errors="ignore").read()
                for m in PAT.finditer(txt):
                    if int(m.group(11)) > 100:
                        ingame_at = now
                        print(f"in-game detected at {now - t0:.1f}s (draws={m.group(11)}), running {args.duration}s in-game...", flush=True)
                        break
            except Exception:
                pass
        if ingame_at is not None and (now - ingame_at) >= args.duration:
            break
        if (now - t0) >= max_total:
            break
        chk = subprocess.run(["tasklist", "/FI", f"PID eq {vpid}", "/NH"], capture_output=True, text=True)
        if vpid not in chk.stdout:
            print(f"{exe_img} (PID {vpid}) exited early at {now - t0:.1f}s")
            break

    # Graceful close first so VIctoryLSD.exe flushes ID3D12PipelineLibrary to disk
    if use_memhud:
        spawn_via_memhud(r"C:\Windows\System32\taskkill.exe", ["/IM", exe_img])
    else:
        subprocess.run(["taskkill", "/IM", exe_img], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(30):
        chk = subprocess.run(["tasklist", "/FI", f"PID eq {vpid}", "/NH"], capture_output=True, text=True)
        if vpid not in chk.stdout:
            break
        time.sleep(0.5)
    if use_memhud:
        spawn_via_memhud(r"C:\Windows\System32\taskkill.exe", ["/F", "/IM", exe_img])
        if press_enter:
            spawn_via_memhud(r"C:\Windows\System32\taskkill.exe", ["/F", "/IM", os.path.basename(press_enter)])
    else:
        subprocess.run(["taskkill", "/F", "/IM", exe_img], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if pe_proc is not None:
            pe_proc.terminate()
    if sampler_proc is not None:
        try:
            sampler_proc.terminate()
            sampler_proc.wait(timeout=3)
        except Exception:
            try:
                sampler_proc.kill()
            except Exception:
                pass
    time.sleep(1.5)

    if enter_status and os.path.exists(enter_status):
        print("enter-status:", open(enter_status, encoding="utf-8", errors="ignore").read().strip().replace("\n", " | "))
    if os.path.exists(log_path):
        score_log(log_path)
    else:
        print(f"ERROR: log file not found at {log_path}")


if __name__ == "__main__":
    main()
