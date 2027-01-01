# Dispatch binding — Phase 3 (v2): Lean Explicit Binding & Inference Retirement

**Status:** completed (M1–M6 landed on `dispatch-binding-phase-3-v2`, branched from `dispatch-binding-main` at `4f1e30f`).
**Branch / worktree:** `dispatch-binding-phase-3-v2` in `.worktrees/dispatch-binding-phase-3-v2`.
**Base:** Phase 1 (A — explicit activation) and Phase 2 (B — proven native references) are already landed on `dispatch-binding-main` (+7.1k LOC, clean, fast).
**Goal:** finish Phase 3 (complete coverage, callable namespace hygiene, runtime/mod integration, continuations, and retirement of `Synth::OverlayStub` / `psxmod.resident`) **while keeping full game builds fast (< 60s BTN, < 120s BoF4; hard ceiling 300s, peak RSS < 2 GiB)** and keeping the compiler small and maintainable.

### Final verified results (M1–M6)

- **Conformance (`psxw conform dispatch`):** **94/94 PASS** (59 execution, 35 safety, 0 failed, 0 unresolved), including `D04/chunked-mixed` (`0xB0A`), `D09/suspend-replaced` (`0x22A`), `D09/suspend-replaced-divergent` (`0x250`), `D09/suspend-c-retained`, `D09/c-continuation`, and `D09/c-continuation-mismatch`. Mandatory non-skippable `dispatch` gate wired into `psxw ci`.
- **BTN (strict mode, `[dispatch]` schema v2, 14 placements, 0 legacy stubs):**
  - Build: **16.70s**, **549 MiB peak RSS**, **4.55 MB `game.wasm`**.
  - Replay `title-to-gameplay` (6,000 frames): **PASS** (0 traps, 1,419 CD sectors, 0 EDC errors, 3/3 expects).
  - `--moddable`: `psxmod.bindings` emitted; `psxmod.resident` absent.
- **BoF4 (strict mode, `[dispatch]` schema v2, 641 placements, 0 legacy stubs):**
  - Build: **~73s warm / 123s cold lift** (down from 2.17 hours + OOM in scrapped v1), **~2.03 GiB peak RSS**, **55.2 MB `game.wasm`** (`0` `psxw_c_*` functions in `asyncify-only.txt`).
  - Replay `title-to-field` (26,000 frames): **PASS** (0 traps, 12,692 CD sectors, 0 EDC errors, 5/5 expects, `check overlays` clean).
- **Retired:** `Synth::OverlayStub`, `overlay_plan`/`overlay_checks`, `GameSpec::overlays`, and `psxmod.resident` (rejected by both native and web hosts).
- **Still external / tracked honestly:** `games/bof4/replays/stuck-in-wrong-spot.rpl` remains waiting on its starting save file (not committed in the repository).

---

## Why v1 was scrapped (hard guardrails for v2)

The previous Phase 3 attempt (`dispatch-binding-phase-3`, `3de0298`, archived as a git branch only) grew to **+70.5k LOC** across 335 commits and 119 formal review decisions, yet neither BTN nor BoF4 could finish compiling (BoF4 spent 2.17 hours in serial final emission alone and OOM'd at 2.5 GiB).

To avoid repeating that failure, every milestone in v2 obeys five hard guardrails:

1. **No exact safepoint-charge equivalence across mid-loop replacement (`split_irreducible` / `rct.rs` / `rct_lazy.rs` are explicitly out of scope).**
   - Keep the existing `Resolver::loop_entry` safepoint placement on compiled Wasm loops.
   - Do **not** split irreducible lifted CFGs into exponential copies or build context-sensitive return-context-tracking automata over emitted C text.
   - Ownership/availability checks still run before executing replaced code; minor safepoint-count differences across a mid-loop overlay replacement are explicitly acceptable.
2. **No internal abstract-unit billing/tariff engine (`budget.rs` / `W_B` / `S_B` / `C_A`).**
   - Keep compiler passes naturally linear / near-linear in function size instead of bolting an accounting engine onto an exponential algorithm.
3. **No unbounded register-sharing inlining across replaceable boundaries or high-fan-in callees.**
   - Do not expand high-fan-in non-o32 lifted callees (e.g. PsyQ helpers with 1,000+ callers) across callers or run exhaustive per-`(target, link)` dataflows over 16k functions.
   - Use a uniform frame-packet / trampoline boundary when a non-o32 lifted transfer crosses a replaceable boundary or exceeds a small, fixed inlining limit.
4. **Measure real game builds on every milestone, not at the end.**
   - Record wall time and peak RSS of `psxw build btn` and `psxw build bof4` as an early baseline and after every milestone that touches `psxw-lift`, `psxw-build`, or `psxw-link`.
   - Any milestone that regresses whole-build time past the ceiling or blows up memory is redesigned immediately before moving on.
5. **Follow `AGENTS.md`:**
   - Small scope, mostly integration tests, rule of threes, no game-specific compiler branches, no multi-agent formal-proof bureaucracy.
   - Architecture stays strictly: `SDK -> Adaptor -> Native Backend` (with hosts at that boundary; static recompiler, never a CPU emulator).

---

## Starting baseline (`dispatch-binding-main`, `4f1e30f`)

What already exists and works:
- `crates/psxw-inputs/src/dispatch.rs`: `[dispatch]` schema v1 (`placements`, `writers`, `rules`, `c_continuations`, `require_explicit`).
- `crates/psxw-build/src/binding.rs` (815 lines): explicit binding planner and `Report`, currently explicitly listing 6 unfinished Phase 3 areas (`UNFINISHED`).
- `crates/psxw-link/src/binding.rs` (787 lines) & `native.rs` (1,459 lines): per-slot explicit bindings, operation wrappers, private native function table, C-to-lift handle transport.
- `crates/psxw-lift/src/` (~2,500 lines total): clean, fast MIPS-to-C lifter with no `budget.rs`, `rct.rs`, or CFG splitting.
- `psxw conform dispatch`: 52 execution passes, 23 safety passes, **14 failures + 1 unresolved** (the 15 remaining Phase 3 items across D02, D03, D04, D07, D09, D10).

---

## Milestones

Each milestone is small, independently testable, and keeps both real games building cleanly.

### M1 — Callable Namespace & Explicit Availability Everywhere

**Closes:** D07 (all 5 namespace/pointer cases), D03 (`main-overlap-direct`, `boundaries`), D10 (`unique-unloaded`, `untranslatable`, `ambiguous` + `@swap-names`) — **~11 of the 15 failing conformance cases** with zero lifter complexity.

**Seams:** `crates/psxw-abi/src/lib.rs`, `crates/psxw-link/src/{game,binding,module}.rs`, `crates/psxw-build/src/binding.rs`.

**Work:**
1. **Software-callable canonicalization** (Contract 5):
   - Reject null and misaligned callable addresses before dispatch.
   - Separate registered BIOS/kernel stand-ins and synthetic mod entries into explicit namespaces so low-bit masking cannot collide with RAM slots.
   - Accept only KUSEG/KSEG0/KSEG1 views of the 2 MiB RAM callable space (plus explicitly registered non-RAM text placements like scratchpad); reject 2 MiB/4 MiB wraparound and unmapped addresses with deterministic diagnostics (`psx.binding_fault` / `untranslated`).
2. **Explicit availability for all covered/overlapping entries:**
   - Remove the main-container direct-call bypass when a placement overlaps that address (`D03/main-overlap-direct`).
   - Require published availability for unique overlay entries and boundary addresses (`D03/boundaries`, `D10/unique-unloaded`, `D10/untranslatable`) instead of allowing calls into unloaded overlays.
   - Eliminate candidate-name-order fallback for ambiguous/absent dependencies (`D10/ambiguous`).

**Exit check:**
- D03, D07, and D10 conformance variants pass (linked and `wasm-opt -O2`).
- `cargo test -p psxw-build --lib` and `--test dispatch` green for these families.
- Record baseline wall time & RSS for `psxw build btn` and `psxw build bof4`.

---

### M2 — Dynamic Jump Tables & Replacement-Safe Lifting Boundaries

**Closes:** D02 (`jump-table-disjoint`) and cross-placement inlining hazards.

**Seams:** `crates/psxw-lift/src/{program,graph,emit,lib}.rs`, `crates/psxw-build/src/{binding,game}.rs`.

**Work:**
1. **Jump-table target union:**
   - Where identical/overlapping code reads a runtime jump table whose targets differ across known images, discover/compile the union of targets across known images rather than freezing one image's target set.
   - Route jump-table dispatch through runtime target resolution / explicit bindings so reloading data or overlays selects the current target without `bad_jump`.
2. **Replacement-safe call boundaries (no cross-boundary inlining):**
   - Never inline a lifted callee across an independently replaceable placement boundary.
   - Keep register-sharing transfers across replaceable boundaries (or high-fan-in non-o32 callees) as explicit frame-packet / trampoline calls rather than expanding callee copies into callers.
   - Keep lifting strictly $O(\text{functions} \times \text{body size})$ with a small, bounded fixed point — no multi-round graph blowup.

**Exit check:**
- All D01–D03 conformance variants pass.
- BTN and BoF4 lift + build stay well under target time and memory (no graph blowup).

---

### M3 — Range-Based Provenance Map, Full Writer Coverage & Runtime Publication

**Closes:** `UNFINISHED` #2 & #4, D04 (`patched`), D05 (all arrival mechanisms), and real runtime/host/BIOS load publication.

**Seams:** `crates/psxw-build/src/binding.rs`, `crates/psxw-link/src/binding.rs`, `crates/psx-runtime/src/{driver,wasm}.rs`, `crates/psx-bios/src/{io,cdrom,libc}.rs`, `crates/psx-devices/src/{cd,cdc,mem}.rs`.

**Work:**
1. **Range-based provenance table:**
   - Maintain a compact interval table in the game module keyed by D5 backing-window offset: `(range, placement, source_offset, load_instance)`.
   - `invalidate(dest, len)` clears/splits only the exact overwritten byte ranges (preserving untouched tails for long → short loads).
   - `publish(placement, src_off, dest, len, instance)` atomically invalidates + publishes the completed range before the next guest observation, updating affected binding slots.
   - Unknown/unregistered writes invalidate without publishing a known identity (`D04/patched` fails deterministically at transfer time instead of running stale code).
2. **Complete `[dispatch]` rule events & effects:**
   - Support all declared events (`enter`, `return`, `after-write` at lifted PCs and C `c_marker` sites) and effects (`begin`, `invalidate`, `publish`, `end`), including per-thread synchronous request stacks and keyed async requests.
   - Preserve C tier authority: missing C write-site correspondence produces `binding.missing_c_write_site`, never an automatic C-to-lift fallback.
3. **Runtime / BIOS / native-loader integration:**
   - Thread private request/load-instance identity through existing async I/O / CD / DMA / BIOS `Load` completions so native loaders invoke the same generated `publish`/`invalidate` boundary (hosts still supply bytes/job completion, never module choices).

**Exit check:**
- D04 (`long-to-short`, `complete-chunks`, `patched`) and D05 pass.
- Runtime-merged publication test (`D09/binding-runtime-*`) passes through real `psx-runtime` merge.
- BTN & BoF4 build times and RSS remain within budget.

---

### M4 — Source-Owned C Continuations & Lean Lifted Continuations

**Closes:** `UNFINISHED` #1 & #3, D04 (`chunked-mixed` = `0xB0A`), D09 (`suspend-replaced` = `0x22A`), authored-C frame lifetime & explicit-continuation controls, and source-debug preservation.

**Seams:** `crates/psxw-inputs/src/dispatch.rs`, `crates/psxw-build/src/binding.rs`, `crates/psxw-lift/src/{graph,analysis,emit,lib}.rs`, `crates/psxw-link/src/{binding,game,asyncify,dwarf}.rs`.

**Work:**
1. **Authored C native-frame retention & `[[dispatch.c_continuations]]`:**
   - Active C frames keep their compiled C body and locals across reload/Asyncify suspension; only subsequent slot calls observe new bindings.
   - Parse/validate `[[dispatch.c_continuations]]`, generate `psxw_binding.h` (`psxw_continue_<slot>(State *)`), fingerprint the shared state ABI across all handlers of a slot, and compile optional lifted-to-C bridge wrappers (`bridge`, `bridge_inputs`, `bridge_outputs`).
   - Emit `binding.missing_c_continuation` / `binding.c_state_mismatch` cleanly on missing/mismatched declarations; never substitute lifted code for C.
   - Mark generated wrappers artificial in DWARF so breakpoints in authored C bodies and continuation handlers work cleanly.
2. **Lean lifted continuations & partial-range composition (NO M08/RCT):**
   - Only for functions already in the lift tier whose footprint lies in replaceable placements:
     - Partition at entry points, declared replacement boundaries, calls, and safepoints.
     - Emit continuation entries backed by a **frame-local live-state struct + compiled-handle trampoline** (saves/restores live MIPS registers, `hi`/`lo`, and stack frame without recursion growth and without any global CPU interpreter).
     - Before executing a fragment or after returning from a call/safepoint that could have published new code, check segment ownership/availability and trampoline to the currently published continuation if replaced.
   - This directly handles both mixed known ranges (`D04/chunked-mixed` → `0xB0A`) and resumed replaced lifted frames (`D09/suspend-replaced` → `0x22A`), while keeping lifter emission linear and fast.
   - **Explicitly excluded:** `split_irreducible`, `rct.rs`, `rct_lazy.rs`, and exact-loop-charge-count-across-replacement proofs.

**Exit check:**
- **Full `psxw conform dispatch` corpus passes** (0 unexpected failures, 0 unresolved), linked and `wasm-opt -O2`.
- Authored-C edit, retained-C frame, explicit-C-continuation, and DWARF/breakpoint controls pass.
- BTN and BoF4 builds still complete well under 300s and < 2 GiB RSS.

---

### M5 — Mods, Hooks & Overlay Data Patches (`psxmod.bindings`)

**Closes:** `UNFINISHED` #5 (Contract 6 mod residency).

**Seams:** `crates/psxw-link/src/{game,mods,module,binding}.rs`, `crates/psxw-modkit/src/build.rs`, `crates/psxw-host-native/src/{lib,mods}.rs`, `web/{mods,script,worker}.js`.

**Work:**
1. Route explicit bindings and native entries through hook heads consistently (preserving caller-scoped hooks, raw/next semantics, and mod order).
2. Replace `psxmod.resident` (two-word instruction-byte checks) with versioned `psxmod.bindings` metadata naming base-build identity, placement/container, affected ranges, and load-instance availability.
3. Apply overlay data patches only when their full destination range is published for that placement + load instance, before guest callbacks observe it; ordinary game data writes never re-trigger patches.
4. Reject incompatible/legacy `psxmod.resident` records cleanly in native and web hosts.

**Exit check:**
- Existing + focused hook, linked-mod, dynamic-mod, and overlay data-patch tests pass on both native and web hosts.

---

### M6 — Strict Mode, Production Game Migration & Legacy Retirement

**Closes:** Contract 6 (`require_explicit`, schema v2, deletion of resident-byte inference) and final game acceptance.

**Seams:** `crates/psxw-inputs/src/dispatch.rs`, `crates/psxw-build/src/{binding,game}.rs`, `crates/psxw-link/src/game.rs`, `crates/psxw-cli/src/ci.rs`, `games/{btn,bof4}/game.toml`, `docs/design.md`.

**Work:**
1. Implement `[dispatch].require_explicit = true`: fail build if any execution or mod path still uses resident-byte inference (`Synth::OverlayStub` / `psxmod.resident`) or if any reachable executable writer lacks coverage.
2. Supply clean declarative `[dispatch]` facts (or automatic derivation where unambiguous) for BTN and BoF4 — zero game-specific compiler branches.
3. Verify both games build in strict mode under **300s** (target < 60s BTN / < 120s BoF4) and pass their replays (`title-to-gameplay`, `title-to-field`) and native/web host checks.
4. Delete `Synth::OverlayStub`, `overlay_plan`/`overlay_checks`, and `psxmod.resident` once strict mode is green; publish dispatch schema v2 defaulting to explicit binding.
5. Wire mandatory `conform dispatch` into `psxw ci <game>` (non-skippable).
6. Update `docs/design.md`, `plans/dispatch-binding/README.md`, and `plans/open-items.md` to match what actually landed.

**Known external prerequisite (tracked honestly, not faked):**
- `games/bof4/replays/stuck-in-wrong-spot.rpl` still has no starting save file committed in the repository. Keep that specific save-backed replay flagged as waiting on the save file rather than waiving or mocking it.

---

## Execution cadence

1. Start **M1** directly in this worktree (`dispatch-binding-phase-3-v2`).
2. Before writing M1 code, run one quick baseline check (`cargo test -p psxw-build --lib`, `psxw conform dispatch`, and timed `psxw build btn` / `psxw build bof4`) so we have honest before-numbers.
3. Land each milestone in small, reviewable commits; keep total Phase 3 diff lean and readable.
