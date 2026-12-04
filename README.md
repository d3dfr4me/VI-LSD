# Victory-LSD (Low Spec Demon)

> [!WARNING]
> **Mangled screen on start?** Try restarting. If it keeps happening, [open an issue](https://github.com/d3dfr4me/VI-LSD/issues) with your specs (GPU, VRAM, CPU, RAM, Windows version).
>
> This repo is meant to run on **NVIDIA GPUs**, but its aggressive optimizations might break things on untested hardware.

**Victory-LSD** (*Low Spec Demon*) is a heavily optimized performance and stability fork of an older stable base of `trustno1-coder/VIctory-NVIDIA` (`9ce3cf9`), built specifically to run on **low-spec PCs** (8 GB VRAM / 16 GB system RAM / 6-core CPUs) without OOMs, TDRs, or runaway paging stalls.

> [!IMPORTANT]
> This is no more than a translation layer. It does not include any other files.

---

## Performance & Reference Hardware

All tuning, hooks, and A/B benchmarks in Victory-LSD were developed and verified on the following low-spec test rig:

| Component | Reference Test System |
| --- | --- |
| **GPU** | NVIDIA GeForce RTX 4060 **8 GB** |
| **CPU** | AMD Ryzen 5 5600 (6C/12T) |
| **RAM** | **16 GB** DDR4 |
| **Profile** | Xbox Series S (`--console series-s`) |

### What to Expect

- **Key Lento (reference rig):** ~**15–20 FPS** depending on the scene. Driving fast drops frame rate by roughly **~5 FPS** due to streaming and scene-update CPU load.
- **CPU-bound on 6-core CPUs:** On the Ryzen 5 5600, the CPU is still the primary bottleneck on the GPU helper/recording threads, with overall CPU frame time sitting around **~33 ms** depending on the scene.
- **Scaling to higher-spec hardware:** Systems with a faster CPU and GPU should blow those numbers out of the water and be able to reach **30 FPS** (or very close to it) directly or with minor tuning.
- **Upscaling & Frame Generation:**
  - Both **native upscaling** (the title's own temporal upscaler) and **NVIDIA DLSS** are supported — **native upscaling is more efficient** on low-spec GPUs.
  - **NVIDIA Frame Generation** is also available (RTX 40/50 natively via `--framegen-ready` + F1 menu; RTX 20/30 via AMD FSR 3 or third-party MFG Unlocker).

---

## Setup

### Requirements

- **Windows 10 or 11** (Windows 10 will prompt on first launch to fetch the D3D12 Agility SDK for Shader Model 6.6).
- **Rust toolchain** (pinned via [rust-toolchain.toml](rust-toolchain.toml)) and **Python 3**. The first build takes a while.
- **RAM:** the game needs **at least 12 GB of free RAM**, ideally **another 2 GB of headroom** on top of that.
- **VRAM:** `--champ` is tuned to use **every single MB** of VRAM available. If you have **less than 12 GB**, close Chrome, Discord and any other app that uses VRAM before playing.
- **Resizable BAR** enabled is recommended (`VICTORY_WINDOWS_BAR_MB=2048` relies on it).

### The `--champ` profile

The `--champ` settings ([`champ.txt`](champ.txt)) **are meant to be used**. They are specifically tuned for an **8 GB RTX 4060** on a **highly stripped-down Windows machine with 16 GB RAM** (about 1.4-1.6 GB used when idle). Other hardware may need tweaking. Do not enable flags outside `--champ` unless you are testing a change.

For GPUs with under 12 GB of VRAM, setup defaults slot eviction to **High 98% / Low 96%**.

### VRAM limit

The game follows the VRAM budget Windows gives its process and grows or shrinks with it. The percentage settings say how much of that budget may be used. To fix the limit yourself, set **Max VRAM (MB)** next to the eviction percentages in `LSD-Setup.cmd` (or `VICTORY_VRAM_LIMIT_MB`); that number is then used whatever Windows says. The default is `<auto>`.

### Build & Run

1. **Clone:**
   ```powershell
   git clone https://github.com/d3dfr4me/VI-LSD.git
   cd VI-LSD
   ```

2. **Configure:** run `LSD-Setup.cmd` to set your game path, VRAM preset, eviction percentages, Max VRAM and shader warming. It writes `lsd-settings.json` (git-ignored). The build reads it, so do this first.

   Then build with `.\lsd-build.ps1`. Keep `panic=unwind`: `list::thin` uses `catch_unwind`.

3. **Play:** run `LSD-Play.cmd`.

   > `Play-VIctory.cmd` and `PLAY_FRAMEGEN.cmd` are leftover upstream launchers with their own defaults. For the tuned Victory-LSD setup, use `LSD-Setup.cmd` / `LSD-Play.cmd`.

   To export the exact `--champ` environment: `python lsd-bench.py --champ --print-env`

4. **Warm shaders:** after the game has run once, close it and press **Warm Shaders** in `LSD-Setup.cmd`. With **Previously used or most common only** checked (the default), it compiles the pipelines your own runs used plus those listed in [`common-pipelines.txt`](common-pipelines.txt). Unchecking it compiles every known pipeline and takes much longer. A progress bar shows each step with its estimated time left. The list is built into the program, so rebuild after pulling an update to it.

> [!WARNING]
> The codebase contains many experimental and diagnostic `VICTORY_LSD_*` flags (probes, X-Ray instrumentation, rejected experiments) that are intentionally OFF in `--champ` and can cause glitches, stutter or crashes.

> [!TIP]
> **Still out of VRAM on 8 GB?** Try `VICTORY_SAMPLED_MARKS=1` + `VICTORY_SAMPLED_EVICT=1`, set a lower **Max VRAM**, or cap mips with `VICTORY_TEXTURE_MAX=1024` / `512` / `256`.

**Reporting a problem?** Attach both logs from the failing run: the newest play log in `%LOCALAPPDATA%\victory\logs\`, and `%LOCALAPPDATA%\VIctory\data\7952987A\crashes.log` (plus the newest `*.crash.log` in `...\temp\` if any). Also say your GPU and Windows version.

### In-Game Overlays & Controls

- **`F1` — Settings Menu:** Console profile (Series S / Series X), internal resolution, native vs. DLSS upscaling, Frame Generation, and Mouse & Keyboard controls. This menu was built on VIctory-NVIDIA and cherry-picked PRs from community projects.
- **`F3` — Detailed Frame Telemetry Panel:** Victory-LSD expands the upstream F3 overlay into a **50×18 live profiler** (30 counters) showing per-frame FPS, CPU submit prep breakdown (write-watch, list steps, refreshes, copies/fills, card uploads, list sending, heap waits), `VICTORY_THIN` helper thread time, texture refresh, GPU busy/idle %, copy-back traffic, draw counts, and live RAM/VRAM usage.

---

## How Victory-LSD Manages Buffer Lifetimes (Hooking System)

A major CPU and memory bottleneck in Xbox-to-PC translation is tracking which guest memory pages changed since the last GPU submission. Generic OS-level `GetWriteWatch` / `VirtualProtect` page-fault scanning incurs heavy kernel transitions, false-positive invalidations, and redundant uploads/readbacks.

Victory-LSD replaces generic page-watching across almost all GPU buffers with direct, lock-free hooks into the engine's own memory and synchronization boundaries (see [`crates/victory-gpu/src/lsd_xray.rs`](crates/victory-gpu/src/lsd_xray.rs)):

1. **Per-Frame Ring Allocator Hook (`VICTORY_LSD_RING_HOOK`):** Hooks RAGE's per-frame ring allocator directly into thread-local and atomic 4 KiB dirty bitmaps (8 KiB total, L1-resident), eliminating write-watch overhead for transient per-frame allocations.
2. **`grcFrameHeap` + `sysMemFlushCache` Pipeline (`VICTORY_LSD_FRAME_HEAP`):** Discovers the ring slots for `h1` (2×18 MiB), `h2` (3×2.5 MiB), and `h3` (3×10 MiB) on `grcFrameHeap::Flip` and hooks `rage::sysMemFlushCache` (the engine's Xbox `clwb` cache-writeback barrier) so only CPU-written slices are marked dirty without overwriting GPU-written buffers.
3. **Direct Arena #2 (`stream05`, `VICTORY_LSD_STREAM05`):** Covers the 16 GiB streamed geometry arena (`0x05..0x08`) with a 1 MiB lock-free `AtomicU32` per-64 KiB-page generation table driven exclusively by `XMemMapPhysicalPages*` and DirectStorage completions — eliminating false-positive `BESIDE` invalidations caused by CPU-only C++ metadata writes sharing physical pages in Arena #1.
4. **Direct Arena #3–#6 (`gfx09`, `VICTORY_LSD_GFX09`):** Tracks `0x09..0x0a` via lock-free generation tables driven by `grcBufferLock::Unlock`, `ID3D12Resource::Unmap`, and XMem/DirectStorage hooks, feeding a push-based dirty queue (`VICTORY_LSD_PUSH_REFRESH`) so clean shadows never emit refresh steps.
5. **Exact GPU→CPU Readback (`VICTORY_LSD_EXACT_READBACK`):** Restricts GPU→CPU copy-back to the small set of buffers actually locked/mapped for CPU reading (`grcBuffer::Lock` → `ID3D12Resource::Map` / `READBACK` heaps), skipping copy-back on GPU-only buffers.
6. **Low-RAM/VRAM Lifetime Cleanup:** Offloads heavy D3D12 COM resource drops off the relay thread onto a dedicated `victory-bury` thread (`VICTORY_LSD_ASYNC_BURY`), trims/decommits lazy staging and loose slots, and uses XMem unmap-driven eviction (`VICTORY_LSD_UNMAP_EVICT` + 16 MiB `VICTORY_LSD_TEX_POOL_TRIM`) alongside CPU slot eviction (`VICTORY_SLOT_EVICT`) to stay within 8 GB VRAM and 16 GB RAM without shader-side tracking overhead.

### Remaining Unmanaged Buffers

The hooking system manages **almost all** buffers in the game, with two notable exceptions that intentionally remain on the `watch.rs` fallback:

1. **The shared dynamic buffer(s) used by many different in-game functions** (persistently-mapped / directly-written `gfx09` buffers that never call `Unlock`/`Unmap`, such as UI/Scaleform and multi-caller dynamic buffers).
2. **Remaining unhooked frame-heap / write-combined buffers** outside the `sysMemFlushCache`-flushed `h1`/`h2`/`h3` sub-heaps.

Hooks or lifetime-management improvements covering these last unmanaged buffers are especially welcome!

---

## Testing & A/B Benchmarking

- [`lsd-bench.py`](lsd-bench.py): timed `--champ` benchmarks (or untimed play), telemetry + 1-Hz RAM/VRAM/paging CSVs, scoring.
- [`lsd-compare.py`](lsd-compare.py): A/B comparator with deltas against a baseline run.
- [`lsd-mem-sampler.ps1`](lsd-mem-sampler.ps1): paging, working set and GPU memory sampler.

They read `lsd-settings.json` from the repo root (created by `LSD-Setup.cmd`).

---

## Contributing

Contributions are welcome, especially:

- **Reducing THIN times** and other CPU times (helper/submit thread overhead).
- **GPU optimizations.**
- 16 GB RAM / 8 GB VRAM stability, and hooks for the remaining unmanaged memory buffers.

> [!CAUTION]
> **A/B test results are strictly required for all performance/memory PRs.**
> Any PR that claims a performance, frame-time, or memory improvement **must** include before/after A/B results from `lsd-bench.py` and `lsd-compare.py` (same machine, same `--champ` baseline, same scene and duration, confirming `OOM=0`, `TDR=0`, `CRASH=0` and no visual regressions). **PRs without A/B test results will almost surely be ignored.**

Before opening a PR, please also make sure CI checks pass:

```powershell
cargo xtask policy
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
```

---

## Credits & License

- Built on `trustno1-coder/VIctory-NVIDIA` (`9ce3cf9`) and the broader VIctory community (including cherry-picked upstream PRs).
- Licensed under the **GNU General Public License v3.0 or later** ([LICENSE](LICENSE)).
