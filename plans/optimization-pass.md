# Build & binary size optimization pass

**Status:** planned (follow-up after `dispatch-binding` Phase 3 v2 merge).
**Goal:** reduce BoF4 full-build wall time from ~73s warm / 123s cold to **< 30s warm / < 60s cold**, cut BoF4 `game.wasm` from **55.2 MB** back toward **~22–28 MB**, and keep peak RSS well under **1.6 GiB** — without weakening any explicit-binding semantics or `psxw conform dispatch` (94/94).

---

## Baseline numbers (after Phase 3 v2 merge)

Measured with `/usr/bin/time -v` in release mode on the pinned BTN and BoF4 inputs:

| Metric | BTN (before M6 → M6 strict) | BoF4 (before M6 → M6 strict) |
|---|---|---|
| Warm build time | 15.8s → **16.7s** (+0.9s) | 57.1s → **72.6s** (+15.5s) |
| Cold lift build time | ~25s | **2m03s** (recompiling 14,251 lifted `.c` files) |
| Peak RSS | 564 MiB → **549 MiB** | 1.99 GiB → **2.03 GiB** |
| `game.wasm` size | 4.50 MB → **4.55 MB** | 21.0 MB → **55.2 MB** (+34 MB) |

### Where BoF4's `72.6s` warm build and `55.2 MB` `game.wasm` go

1. **~57s is pre-Phase 3 pipeline cost** (unrelated to dispatch binding):
   - `psxw build` re-runs `psxw census`, re-runs `psxw_lift::run::translate` across all 641 containers / 14,251 functions, and reads/parses **28,193 individual `.o` files** from disk every run (~25–30s).
   - Binaryen passes on `merged.wasm` (`81 MB` unoptimized): `wasm-opt --asyncify` (~5.0s, 1.76 GiB RSS), `wasm-merge` (~5s), `wasm-opt -O2 -g` (~18.3s, 2.00 GiB RSS).
2. **~15.5s of warm time, ~50s of cold lift, and +34 MB of `game.wasm` is Phase 3** — almost entirely from **`13,328` `psxw_c_*` continuation functions**:
   - `guest-linked.wasm` (`49.55 MB`) breaks down into:
     - `psxw_t_*`: `14,251` functions, `32.22 MB`
     - `psxw_c_*`: `13,328` functions, `17.29 MB`
     - everything else (adapters, binding engine, wrappers): `1,729` functions, `0.05 MB`
   - Every lifted overlay function currently emits a per-instruction `switch (off_)` continuation (`psxw_c_*`) where every MIPS instruction ends with `break;` back to the outer loop. That forces clang to compile 13k large `br_table` functions on cold builds and gives `wasm-opt -O2 -g` millions of extra IR nodes to optimize.

---

## Optimization tracks (ordered by ROI and simplicity)

### Track 1 — Slim `psxw_c_*` lifted continuations (dispatch-specific)

**Targets:** BoF4 `game.wasm` **55 MB → ~24–28 MB**, peak RSS **2.03 GiB → < 1.6 GiB**, warm build **72.6s → ~55–60s**, cold lift **-35–45s**.

**Seams:** `crates/psxw-lift/src/{emit,lib}.rs`, `crates/psxw-build/src/binding.rs`, `crates/psxw-link/src/binding.rs`.

1. **Coarse-grained basic-block `psxw_c_*` when no mid-block split is possible:**
   - Currently `Emitter::continuation` creates a `case 0xXXXXXX:` for *every* instruction in `g.nodes` and jumps back to the `for (;;) switch` loop after every instruction.
   - When a function's extent has no mid-function placement/rule boundary (true for almost all whole-sector overlay loads), fall straight through basic blocks with `goto L_xxxx;` and only check range limits / emit `switch` entry cases at:
     - function entry,
     - post-call / post-syscall return PCs (`ret_pc`), and
     - jump/branch targets.
   - Retain instruction-granular `case` emission only when a placement or declared rule can split the function's instruction range (`D04/chunked-mixed` stays 100% green).
2. **Omit unreachable `psxw_c_*` for non-splittable leaf functions:**
   - A lifted function with `has_calls == false` can never hand off from `psxw_t_*` (`L_handoff_` isn't even emitted).
   - It is only reachable through `cont_entry` if two different placements can simultaneously cover its footprint (mixed partial ranges). If its container's placement segments cannot be partially overlapped mid-function, omit `psxw_c_*` for it completely.
   - Expected effect on BoF4: eliminates thousands of dead `psxw_c_*` functions from both clang compilation and `game.wasm`.

**Exit check:**
- `psxw conform dispatch` stays **94/94** (especially `D04/chunked-mixed`, `D09/suspend-replaced`, `D09/suspend-replaced-divergent`).
- BTN and BoF4 strict-mode replays (`title-to-gameplay`, `title-to-field`) pass with smaller `game.wasm` and lower RSS.

---

### Track 2 — Container-batched lifted objects & build caching (general pipeline)

**Targets:** BoF4 warm build **~55s → ~20–30s**; cold lift **-30s+**; dramatically lower filesystem & linker overhead.

**Seams:** `crates/psxw-lift/src/run.rs`, `crates/psxw-build/src/game.rs`, `crates/psxw-census/src/lib.rs`.

1. **Batch lifted `.c` / `.o` files per container (or chunked ~64–128 functions per TU) instead of 1 file per function:**
   - Today BoF4 compiles and links **28,193 separate `.o` files** (1 per lifted function + `psxw_c_*` pairs across 641 containers).
   - Batching lifted functions per container reduces BoF4's linker inputs from **~28,193 objects → ~641 objects**, slashing clang process spawns, header re-parsing (`psxw_rt.h`), `stat`/`open`/`read` syscalls, and `WasmObject::read` overhead in `psxw-link`.
   - Keep function-level content hashing (or per-container manifest hash) so incremental rebuilds remain sound.
2. **Avoid redundant `census` and `translate` work on warm `psxw build`:**
   - Currently `psxw_build::game::prepare` unconditionally runs `psxw_census::run` and full in-memory `psxw_lift::run::translate` over all 641 containers on every build, even when `inputs.lock`, `game.toml`, and the decomp snapshot haven't changed.
   - Cache serialized `census` / `lift` metadata keyed by input + compiler hash so warm `psxw build` skips straight to linking when nothing upstream changed.

**Exit check:**
- `psxw difftest`, `psxw conform dispatch` (94/94), BTN & BoF4 builds and replays produce identical results; warm BoF4 build drops below 30s.

---

### Track 3 — Binaryen pass tuning & optional fast dev builds

**Targets:** shave another **10–18s** off edit-build-run iteration loops.

**Seams:** `crates/psxw-build/src/game.rs`, `crates/psxw-cli/src/build.rs`.

1. **Investigate `-O1` vs `-O2` (or targeted Binaryen pass list) on `merged.wasm`:**
   - Measured on BoF4 `merged.wasm` (`81 MB`): `-O2 -g` takes `18.25s` / `2.00 GiB RSS`, while `-O1 -g` takes `16.75s` / `1.32 GiB RSS` (-700 MiB RSS).
   - Measure runtime replay FPS and `game.wasm` size under `-O1` vs `-O2` vs `--fast` (skipping post-merge `wasm-opt` for local iteration while keeping `-O2` for release/CI builds).
2. **Parallelize or eliminate redundant `wasmparser::Validator` passes:**
   - `psxw build` currently validates `linked.wasm` and `game.wasm` (and writes/re-reads intermediate `.wasm` files across `guest-linked.wasm`, `guest-asyncify.wasm`, `guest.wasm`, `merged.wasm`, `game.wasm`). Trim redundant full-file copies where straightforward.

---

## Guardrails

- Follow `AGENTS.md`: small, reviewable changes; no game-specific compiler branches; keep `SDK -> Adaptor -> Native Backend` intact.
- Never weaken `psxw conform dispatch` (must stay 94/94) or reintroduce resident-byte inference.
- Measure wall time, peak RSS, and `game.wasm` size on both BTN and BoF4 after every track.
