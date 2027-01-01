//! Explicit binding (plans/dispatch-binding A). Covered guest addresses are
//! changing slots: their dispatch-table entry is the binding, and every
//! route into one (direct, tail, pointer, host) looks it up. Boot binds the
//! boot image's entries; generated operation wrappers publish and
//! invalidate ranges as declared software operations complete. Nothing
//! reads code words to choose an implementation.
//!
//! A per-slot global holds which candidate is bound (1-based; 0 none), so
//! an invalidation unbinds only a slot whose bound candidate it overlaps.
//!
//! One meaning for each fact, here, for the build's checks and the code
//! generated alike: a slot is an address's backing bytes ([`slot`], D5), so
//! KSEG aliases are one slot; a guest range is the window bytes [`span`]
//! gives, split where it wraps; a call's callee is the one
//! [`AddressMap::resolve`] and [`AddressMap::home`] give.

use crate::marshal::{self, Word};
use psxw_abi::{WINDOW_MASK, binding_cause, table_index};
use psxw_inputs::AddressMap;
use psxw_inputs::dispatch::DispatchSection;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use wasm_encoder::{BlockType, Function, Instruction as I, MemArg, ValType};

/// The slot an address is: its backing bytes' window offset (D5). Every
/// alias of a covered entry binds and looks up the same slot.
pub fn slot(addr: u32) -> u32 {
    addr & WINDOW_MASK
}

/// A guest range's backing bytes as window offsets: split where it wraps
/// the window, all of it when it spans one.
pub fn window(r: &Range<u32>) -> Vec<Range<u32>> {
    span(r.start, r.end.saturating_sub(r.start))
}

/// [`window`] of the `len` bytes from `start`, which may end at 2^32. The
/// generated invalidation and publication test the same bytes.
pub fn span(start: u32, len: u32) -> Vec<Range<u32>> {
    const SIZE: u64 = WINDOW_MASK as u64 + 1;
    let (start, len) = ((start & WINDOW_MASK) as u64, len as u64);
    match len {
        0 => vec![],
        _ if len >= SIZE => vec![0..SIZE as u32],
        _ if start + len <= SIZE => vec![start as u32..(start + len) as u32],
        _ => vec![start as u32..SIZE as u32, 0..(start + len - SIZE) as u32],
    }
}

/// The functions whose call boundary must survive C optimization: declared
/// operations (an inlined or elided call would skip the wrapper) and every
/// function at a changing slot (an inlined body would skip the lookup).
#[derive(Debug, Clone, Default)]
pub struct Boundaries {
    operations: BTreeSet<(String, u32)>,
    /// The placements' text, as window offsets.
    covered: Vec<Range<u32>>,
}

impl Boundaries {
    pub fn new(section: Option<&DispatchSection>, map: &AddressMap) -> Self {
        let mut operations = BTreeSet::new();
        let mut covered = Vec::new();
        if let Some(s) = section {
            for r in &s.rules {
                if let (Some(c), Some(f)) = (&r.container, &r.function) {
                    operations.extend(map.resolve(c, f).map(|r| (c.clone(), r.addr)));
                }
            }
            for p in &s.placements {
                covered.extend(map.container(&p.container).into_iter().flat_map(|c| c.text.iter().flat_map(window)));
            }
            if s.disc_placements {
                for c in map.containers.iter().filter(|c| !c.is_main && !c.text.is_empty()) {
                    covered.extend(c.text.iter().flat_map(window));
                }
            }
        }
        Self { operations, covered }
    }

    /// Whether `name`, as C in container `from` names it, is one of them:
    /// the function a call to it reaches (resolved as the linker binds it),
    /// whichever container's code that is.
    pub fn keeps(&self, map: &AddressMap, from: &str, name: &str) -> bool {
        let Some(r) = map.resolve(from, name) else { return false };
        if self.covered.iter().any(|k| k.contains(&slot(r.addr))) {
            return true;
        }
        match map.home(from, r.addr) {
            Some(Some(c)) => self.operations.contains(&(c, r.addr)),
            _ => self.operations.iter().any(|(_, a)| *a == r.addr),
        }
    }
}

/// The binding plan the linker generates (built in psxw-build).
#[derive(Debug, Clone, Default)]
pub struct Binding {
    /// Changing slots ([`slot`]), each with every implementation compiled
    /// at an address that is it.
    pub slots: BTreeMap<u32, Vec<Candidate>>,
    pub boundaries: Boundaries,
    pub placements: Vec<Placement>,
    /// Disc extents mapping `(lba, sector_off)` to placements for native reads.
    pub disc_extents: Vec<DiscExtent>,
    pub rules: Vec<Rule>,
    /// Instrumented operations: (container, address) → indices of `rules`.
    pub operations: BTreeMap<(String, u32), Vec<usize>>,
    /// `c_marker` sites authored C calls (`psxw_binding_site_<marker>`):
    /// marker → its rule, whose values are the call's arguments
    /// (destination, length, source offset, selector).
    pub markers: BTreeMap<String, usize>,
    /// Bounding box `(min_off, len)` of covered placement text window offsets,
    /// for fast selective store-invalidation checks.
    pub covered_bounds: Option<(u32, u32)>,
    /// Lifted continuation functions `(container, addr, start_off, end_off)`
    /// for replaceable placements.
    pub cont_funcs: Vec<ContFunc>,
    /// Declared source-owned C continuation slots (`[[dispatch.c_continuations]]`).
    pub c_continuations: Vec<CContinuationSlot>,
}

/// One lifted function's cold continuation entry in a replaceable placement.
#[derive(Debug, Clone)]
pub struct ContFunc {
    pub container: String,
    pub addr: u32,
    pub start_off: u32,
    pub end_off: u32,
}

/// One source-owned C continuation slot (`psxw_continue_<slot>(state)`).
#[derive(Debug, Clone)]
pub struct CContinuationSlot {
    pub slot: String,
    pub anchor: u32,
    /// `(placement_index, container, function_name)`
    pub handlers: Vec<(usize, String, String)>,
}

/// A contiguous run of disc sectors belonging to a placement.
#[derive(Debug, Clone)]
pub struct DiscExtent {
    pub lba_start: u32,
    pub lba_end: u32,
    pub placement: usize,
    pub byte_len: u32,
    /// Window offset where byte 0 of this extent loads.
    pub vram_offset: u32,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub container: String,
    /// Its entry, an address of the slot.
    pub addr: u32,
    /// Window offsets (`addr & WINDOW_MASK`) the implementation depends
    /// on; it is bound only when one publication covers them all.
    pub footprint: Vec<Range<u32>>,
    /// The boot image supplies it.
    pub boot: bool,
}

#[derive(Debug, Clone)]
pub struct Placement {
    pub id: String,
    pub container: String,
    /// Per segment: its range in the container's source image, and the
    /// guest address it loads at.
    pub segments: Vec<(Range<u32>, u32)>,
    /// Supplied by the boot image (its segment ranges start published).
    pub boot: bool,
}

#[derive(Debug, Clone)]
pub struct Rule {
    pub id: String,
    pub event: Event,
    pub effect: Effect,
    pub destination: Value,
    pub length: Value,
    pub success: Success,
    /// At a `c_marker` call: argument words the rule declares literally
    /// (`const`, or a `global` read at the call), which the C's values must
    /// equal.
    pub checks: Vec<(u32, Value)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Enter,
    Return,
    /// At a `c_marker` call, right after the write it describes.
    AfterWrite,
}

#[derive(Debug, Clone)]
pub enum Effect {
    Invalidate,
    Publish { target: Target, source_offset: Offset },
}

#[derive(Debug, Clone)]
pub enum Target {
    Placement(usize),
    /// Value-to-placement cases; any other value is rejected.
    Selector { value: Value, cases: Vec<(u32, usize)> },
}

#[derive(Debug, Clone)]
pub enum Offset {
    Value(Value),
    /// Derived from the destination by the placement's segments.
    Derive,
    /// Derived, and this value (a `c_marker`'s) must equal it.
    DeriveChecked(Value),
}

/// A scalar the wrapper reads at the rule's event.
#[derive(Debug, Clone)]
pub enum Value {
    Const(u32),
    /// o32 argument word, captured at entry.
    Arg(u32),
    /// The first o32 return word.
    Return,
    /// The u32 at a guest address.
    Load(u32),
    /// The u32 `offset` bytes through argument `arg`.
    Field { arg: u32, offset: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Success {
    Always,
    Zero,
    Nonzero,
}

impl Binding {
    /// Whether `addr` is a changing slot.
    pub fn covers(&self, addr: u32) -> bool {
        self.slots.contains_key(&slot(addr))
    }

    /// The implementations a call to `addr` can reach.
    pub fn candidates(&self, addr: u32) -> Option<&[Candidate]> {
        self.slots.get(&slot(addr)).map(Vec::as_slice)
    }

    /// The candidate bound at boot, 1-based.
    pub fn boot(&self, addr: u32) -> Option<usize> {
        self.candidates(addr)?.iter().position(|c| c.boot).map(|k| k + 1)
    }
}

/// Maximum simultaneously active non-overlapping provenance intervals.
pub const MAX_INTERVALS: u32 = 512;
/// 16-byte header + 38 u32 words (152 bytes) of continuation handoff state.
const HEADER_BYTES: u32 = 168;
pub const CONT_STATE_OFF: u32 = 16;
const INTERVAL_BYTES: u32 = 16;

/// Linear-memory layout and initial data image for the data-driven
/// explicit-binding provenance engine (lives at `window + phys::BINDING_PRIVATE`).
#[derive(Debug, Clone)]
pub struct EngineData {
    /// Base wasm address (`window + phys::BINDING_PRIVATE`).
    pub base: u32,
    pub cont_state_base: u32,
    pub intervals_base: u32,
    pub bound_base: u32,
    pub slices_base: u32,
    pub cands_base: u32,
    pub footprints_base: u32,
    pub extents_base: u32,
    pub n_extents: u32,
    pub cont_slices_base: u32,
    pub cont_meta_base: u32,
    pub slot_offs_base: u32,
    pub n_slots: u32,
    /// Slot window offset → dense index into `bound[]`.
    pub slot_dense: BTreeMap<u32, u32>,
    /// Container name → placement index.
    pub placement_of: BTreeMap<String, u32>,
    /// Ordered candidate `(container, addr)` list matching `cand_table[0..n_cands]`.
    pub cand_entries: Vec<(String, u32)>,
    /// Ordered continuation `(container, addr)` list matching `cand_table[n_cands..]`.
    pub cont_entries: Vec<(String, u32)>,
    /// Initial memory bytes to place at `base`.
    pub bytes: Vec<u8>,
}

impl EngineData {
    /// Build the static metadata tables and initial boot provenance state.
    pub fn build(b: &Binding, window: u32) -> Self {
        let base = window + psxw_abi::phys::BINDING_PRIVATE;
        let cont_state_base = base + CONT_STATE_OFF;
        let slot_dense: BTreeMap<u32, u32> = b.slots.keys().enumerate().map(|(i, &s)| (s, i as u32)).collect();
        let placement_of_str: BTreeMap<&str, usize> = b.placements.iter().enumerate().map(|(i, p)| (p.container.as_str(), i)).collect();
        let placement_of: BTreeMap<String, u32> =
            b.placements.iter().enumerate().map(|(i, p)| (p.container.clone(), i as u32)).collect();

        // Collect boot intervals (sorted, non-overlapping).
        let mut boot_intervals: Vec<(u32, u32, u32, u32)> = Vec::new();
        for (p, pl) in b.placements.iter().enumerate().filter(|(_, pl)| pl.boot) {
            for (file, vram) in &pl.segments {
                let len = file.end.saturating_sub(file.start);
                for r in span(*vram, len) {
                    if r.start < r.end {
                        boot_intervals.push((r.start, r.end, p as u32, 1));
                    }
                }
            }
        }
        boot_intervals.sort_by_key(|&(s, e, _, _)| (s, e));
        // Coalesce adjacent/overlapping boot intervals of the same placement.
        let mut merged_boot: Vec<(u32, u32, u32, u32)> = Vec::new();
        for iv in boot_intervals {
            if let Some(last) = merged_boot.last_mut() {
                if last.2 == iv.2 && iv.0 <= last.1 {
                    last.1 = last.1.max(iv.1);
                    continue;
                }
            }
            merged_boot.push(iv);
        }
        let n_boot = (merged_boot.len() as u32).min(MAX_INTERVALS);
        merged_boot.truncate(n_boot as usize);

        // Group candidates by placement so publish/invalidate only scans the
        // affected placement's candidates.
        let mut by_placement: Vec<Vec<(u32, u32, &Candidate)>> = vec![Vec::new(); b.placements.len()];
        for (&slot_off, cands) in &b.slots {
            let dense = slot_dense[&slot_off];
            for c in cands {
                if let Some(&p) = placement_of_str.get(c.container.as_str()) {
                    by_placement[p].push((table_index(c.addr), dense, c));
                }
            }
        }

        let mut cand_entries: Vec<(String, u32)> = Vec::new();
        let mut slices: Vec<(u32, u32)> = Vec::with_capacity(b.placements.len());
        let mut cand_meta: Vec<[u32; 4]> = Vec::new();
        let mut footprints: Vec<[u32; 2]> = Vec::new();
        let mut bound: Vec<u32> = vec![0; b.slots.len()];

        for (p, list) in by_placement.into_iter().enumerate() {
            let first = cand_meta.len() as u32;
            let count = list.len() as u32;
            slices.push((first, count));
            for (table_slot, dense, c) in list {
                let k = cand_meta.len() as u32;
                let fp_start = footprints.len() as u32;
                let fp_len = c.footprint.len() as u32;
                for r in &c.footprint {
                    footprints.push([r.start, r.end]);
                }
                cand_meta.push([table_slot, dense, fp_start, fp_len]);
                cand_entries.push((c.container.clone(), c.addr));
                if c.boot && b.placements[p].boot {
                    bound[dense as usize] = k + 1;
                }
            }
        }

        // Group lifted continuation functions by placement, sorted by start_off.
        let mut cont_by_p: Vec<Vec<&ContFunc>> = vec![Vec::new(); b.placements.len()];
        for cf in &b.cont_funcs {
            if let Some(&p) = placement_of_str.get(cf.container.as_str()) {
                cont_by_p[p].push(cf);
            }
        }
        let mut cont_entries: Vec<(String, u32)> = Vec::new();
        let mut cont_entry_idx: BTreeMap<(&str, u32), u32> = BTreeMap::new();
        let mut cont_slices: Vec<(u32, u32)> = Vec::with_capacity(b.placements.len());
        let mut cont_meta: Vec<[u32; 3]> = Vec::new(); // [start_off, end_off, cand_table_idx]
        let base_cont_tbl = cand_entries.len() as u32;
        for list in &mut cont_by_p {
            list.sort_by_key(|cf| (cf.start_off, cf.end_off));
            let first = cont_meta.len() as u32;
            let count = list.len() as u32;
            cont_slices.push((first, count));
            for cf in list.iter() {
                let tbl_idx = *cont_entry_idx.entry((cf.container.as_str(), cf.addr)).or_insert_with(|| {
                    let idx = base_cont_tbl + cont_entries.len() as u32;
                    cont_entries.push((cf.container.clone(), cf.addr));
                    idx
                });
                cont_meta.push([cf.start_off, cf.end_off, tbl_idx]);
            }
        }

        // Pack into a single contiguous byte image starting at `base`.
        let intervals_base = base + HEADER_BYTES;
        let bound_base = intervals_base + MAX_INTERVALS * INTERVAL_BYTES;
        let slices_base = bound_base + (bound.len() as u32) * 4;
        let cands_base = slices_base + (slices.len() as u32) * 8;
        let footprints_base = cands_base + (cand_meta.len() as u32) * 16;
        let extents_base = footprints_base + (footprints.len() as u32) * 8;
        let n_extents = b.disc_extents.len() as u32;
        let cont_slices_base = extents_base + n_extents * 24;
        let cont_meta_base = cont_slices_base + (cont_slices.len() as u32) * 8;
        let slot_offs_base = cont_meta_base + (cont_meta.len() as u32) * 12;
        let n_slots = b.slots.len() as u32;

        let total = (slot_offs_base - base) as usize + b.slots.len() * 4;
        let mut bytes = Vec::with_capacity(total);
        let push_u32 = |buf: &mut Vec<u8>, v: u32| buf.extend_from_slice(&v.to_le_bytes());

        // Header: n_intervals, next_instance (2), generation (0), pad (0),
        // followed by 36 zeroed u32 words of continuation handoff state.
        push_u32(&mut bytes, n_boot);
        push_u32(&mut bytes, 2);
        push_u32(&mut bytes, 0);
        push_u32(&mut bytes, 0);
        bytes.resize(HEADER_BYTES as usize, 0);

        // Intervals buffer (MAX_INTERVALS * 16 bytes).
        for &(s, e, p, inst) in &merged_boot {
            push_u32(&mut bytes, s);
            push_u32(&mut bytes, e);
            push_u32(&mut bytes, p);
            push_u32(&mut bytes, inst);
        }
        bytes.resize((bound_base - base) as usize, 0);

        for v in &bound {
            push_u32(&mut bytes, *v);
        }
        for &(first, count) in &slices {
            push_u32(&mut bytes, first);
            push_u32(&mut bytes, count);
        }
        for m in &cand_meta {
            for v in m {
                push_u32(&mut bytes, *v);
            }
        }
        for fp in &footprints {
            push_u32(&mut bytes, fp[0]);
            push_u32(&mut bytes, fp[1]);
        }
        for ex in &b.disc_extents {
            push_u32(&mut bytes, ex.lba_start);
            push_u32(&mut bytes, ex.lba_end);
            push_u32(&mut bytes, ex.placement as u32);
            push_u32(&mut bytes, ex.byte_len);
            push_u32(&mut bytes, ex.vram_offset);
            push_u32(&mut bytes, 0);
        }
        for &(first, count) in &cont_slices {
            push_u32(&mut bytes, first);
            push_u32(&mut bytes, count);
        }
        for m in &cont_meta {
            for v in m {
                push_u32(&mut bytes, *v);
            }
        }
        for &slot_off in b.slots.keys() {
            push_u32(&mut bytes, slot_off);
        }
        debug_assert_eq!(bytes.len(), total);

        Self {
            base,
            cont_state_base,
            intervals_base,
            bound_base,
            slices_base,
            cands_base,
            footprints_base,
            extents_base,
            n_extents,
            cont_slices_base,
            cont_meta_base,
            slot_offs_base,
            n_slots,
            slot_dense,
            placement_of,
            cand_entries,
            cont_entries,
            bytes,
        }
    }
}

/// Function and table indices the binding bodies refer to.
pub(crate) struct Refs<'a> {
    pub binding: &'a Binding,
    pub data: &'a EngineData,
    pub cand_table: Option<u32>,
    pub untranslated: u32,
    pub fault: u32,
    pub o32_ty: u32,
    pub cont_ty: u32,
    pub epoch_global: u32,
    pub sp_global: u32,
    pub gp_global: u32,
    pub chain_global: u32,
    pub window: u32,
}

const WINDOW: i32 = (WINDOW_MASK as i32).wrapping_add(1);

fn memarg(offset: u32) -> MemArg {
    MemArg { offset: offset as u64, align: 2, memory_index: 0 }
}

/// `(off) -> dense` (or `-1` if `off` is not a covered slot): binary search
/// over the sorted `slot_offs[0..n_slots]` array in `BINDING_PRIVATE`.
pub(crate) fn find_slot(r: &Refs) -> Function {
    // param: 0=off; locals: 1=lo, 2=hi, 3=mid, 4=val
    let mut f = Function::new([(4, ValType::I32)]);
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(1)); // lo = 0
    f.instruction(&I::I32Const(r.data.n_slots as i32));
    f.instruction(&I::LocalSet(2)); // hi = n_slots
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    // mid = lo + ((hi - lo) >> 1)
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalTee(3));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(r.data.slot_offs_base)));
    f.instruction(&I::LocalTee(4));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(1));
    f.instruction(&I::Else);
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::LocalSet(2));
    f.instruction(&I::End);
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::I32Const(-1));
    f.instruction(&I::End);
    f
}

/// Shared `(a0..a3, dense, addr) -> i64` explicit-binding slot dispatcher:
/// loads `bound[dense]` into a local (so Asyncify unwind/rewind always returns
/// to the exact compiled candidate that suspended) and falls back to
/// `cont_entry` when unbound. Taking `dense, addr` after `a0..a3` lets direct
/// lifted calls push two constants and call this directly with zero per-slot
/// stubs.
pub(crate) fn bound_dispatch(r: &Refs, cont_entry: u32) -> Function {
    // params: 0..3=a0..a3, 4=dense, 5=addr; local 6 = bound cand (1-based)
    let mut f = Function::new([(1, ValType::I32)]);
    if let Some(cand_table) = r.cand_table {
        f.instruction(&I::LocalGet(4));
        f.instruction(&I::I32Const(2));
        f.instruction(&I::I32Shl);
        f.instruction(&I::I32Load(memarg(r.data.bound_base)));
        f.instruction(&I::LocalTee(6));
        f.instruction(&I::If(BlockType::Empty));
        for l in 0..4 {
            f.instruction(&I::LocalGet(l));
        }
        f.instruction(&I::LocalGet(6));
        f.instruction(&I::I32Const(1));
        f.instruction(&I::I32Sub);
        f.instruction(&I::CallIndirect { type_index: r.o32_ty, table_index: cand_table });
        f.instruction(&I::Return);
        f.instruction(&I::End);
    }
    f.instruction(&I::LocalGet(5));
    for l in 0..4 {
        f.instruction(&I::LocalGet(l));
    }
    f.instruction(&I::Call(cont_entry));
    f.instruction(&I::End);
    f
}

/// Thin `(a0..a3) -> i64` stub for a covered slot at `addr` (only needed when
/// a 4-arg funcref is required, e.g. native handles or moddable tables).
pub(crate) fn lookup(r: &Refs, addr: u32, bound_dispatch_fn: u32, cont_entry: u32) -> Function {
    let mut f = Function::new([]);
    if let (Some(&dense), Some(_)) = (r.data.slot_dense.get(&slot(addr)), r.cand_table) {
        for l in 0..4 {
            f.instruction(&I::LocalGet(l));
        }
        f.instruction(&I::I32Const(dense as i32));
        f.instruction(&I::I32Const(addr as i32));
        f.instruction(&I::Call(bound_dispatch_fn));
        f.instruction(&I::End);
        return f;
    }
    f.instruction(&I::I32Const(addr as i32));
    for l in 0..4 {
        f.instruction(&I::LocalGet(l));
    }
    f.instruction(&I::Call(cont_entry));
    f.instruction(&I::End);
    f
}

/// Caller-scoped version of [`lookup`] for a covered slot where one or more
/// candidates have a `from`-scoped mod hook for `caller`.
pub(crate) fn lookup_from(r: &Refs, addr: u32, scoped: &[(u32, u32)], cont_entry: u32) -> Function {
    // params: 0..3 = a0..a3; local 4 = bound cand (1-based)
    let mut f = Function::new([(1, ValType::I32)]);
    if let (Some(&dense), Some(cand_table)) = (r.data.slot_dense.get(&slot(addr)), r.cand_table) {
        f.instruction(&I::I32Const((dense * 4) as i32));
        f.instruction(&I::I32Load(memarg(r.data.bound_base)));
        f.instruction(&I::LocalTee(4));
        f.instruction(&I::If(BlockType::Empty));
        for &(cand_id, scoped_fn) in scoped {
            f.instruction(&I::LocalGet(4));
            f.instruction(&I::I32Const(cand_id as i32));
            f.instruction(&I::I32Eq);
            f.instruction(&I::If(BlockType::Empty));
            for l in 0..4 {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::Call(scoped_fn));
            f.instruction(&I::Return);
            f.instruction(&I::End);
        }
        for l in 0..4 {
            f.instruction(&I::LocalGet(l));
        }
        f.instruction(&I::LocalGet(4));
        f.instruction(&I::I32Const(1));
        f.instruction(&I::I32Sub);
        f.instruction(&I::CallIndirect { type_index: r.o32_ty, table_index: cand_table });
        f.instruction(&I::Return);
        f.instruction(&I::End);
    }
    f.instruction(&I::I32Const(addr as i32));
    for l in 0..4 {
        f.instruction(&I::LocalGet(l));
    }
    f.instruction(&I::Call(cont_entry));
    f.instruction(&I::End);
    f
}

/// `(placement, start_off, len) -> i32`: return the monotonic load-instance ID
/// (> 0) if `placement` currently covers `[start_off, start_off + len)` in the
/// provenance interval table, else 0. Used by overlay data patches (M5) so
/// patches apply once per load instance and never re-trigger on ordinary writes.
pub(crate) fn binding_instance(r: &Refs) -> Function {
    // params: 0=p, 1=start, 2=len
    // locals: 3=end, 4=i, 5=n, 6=ptr
    let mut f = Function::new([(4, ValType::I32)]);
    let ib = r.data.intervals_base;
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(3)); // end

    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base)));
    f.instruction(&I::LocalSet(5)); // n
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(4)); // i = 0

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));

    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(6));
    // if intervals[i].start > start: sorted, cannot cover
    f.instruction(&I::I32Load(memarg(ib)));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32GtU);
    f.instruction(&I::BrIf(1));

    // if intervals[i].end > start: this interval contains start
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32GtU);
    f.instruction(&I::If(BlockType::Empty));
    // Check placement == p && end <= intervals[i].end
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(ib + 8)));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Eq);
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::I32LeU);
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(ib + 12)));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::I32Const(0));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(4));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);

    f.instruction(&I::I32Const(0));
    f.instruction(&I::End);
    f
}

/// `(p, rs, re) -> i32`: 1 iff active intervals of placement `p` completely
/// cover `[rs, re)` (non-wrapping window offsets, `rs < re`).
pub(crate) fn intervals_cover(r: &Refs) -> Function {
    // params: 0=p, 1=rs, 2=re
    // locals: 3=i, 4=n, 5=ptr, 6=cur, 7=is, 8=ie
    let mut f = Function::new([(6, ValType::I32)]);
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base)));
    f.instruction(&I::LocalSet(4)); // n
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalSet(6)); // cur = rs
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(3)); // i = 0

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1)); // break if i >= n

    // ptr = i * 16
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(5));
    f.instruction(&I::I32Load(memarg(r.data.intervals_base + 4))); // ie
    f.instruction(&I::LocalTee(8));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32LeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(3));
    f.instruction(&I::Br(1)); // continue
    f.instruction(&I::End);

    // is = intervals[i].start
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Load(memarg(r.data.intervals_base)));
    f.instruction(&I::LocalTee(7));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32GtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::Return); // gap
    f.instruction(&I::End);

    // placement check
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Load(memarg(r.data.intervals_base + 8)));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Ne);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // cur = ie; if cur >= re return 1
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::LocalTee(6));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32GeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(3));
    f.instruction(&I::Br(0));
    f.instruction(&I::End); // loop
    f.instruction(&I::End); // block

    f.instruction(&I::LocalGet(6));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32GeU);
    f.instruction(&I::End);
    f
}

/// `(p, start, end) -> ()`: unbind every currently-bound candidate of
/// placement `p` whose footprint overlaps `[start, end)`.
pub(crate) fn unbind_placement(r: &Refs) -> Function {
    // params: 0=p, 1=start, 2=end
    // locals: 3=k, 4=k_end, 5=cptr, 6=dense, 7=f, 8=f_end, 9=fptr, 10=hit
    let mut f = Function::new([(8, ValType::I32)]);
    if r.data.cand_entries.is_empty() {
        f.instruction(&I::End);
        return f;
    }
    // slice = slices[p]
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(3));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(5));
    f.instruction(&I::I32Load(memarg(r.data.slices_base)));
    f.instruction(&I::LocalTee(3)); // k = first
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Load(memarg(r.data.slices_base + 4))); // count
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(4)); // k_end = first + count

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));

    // cptr = k * 16
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(5));
    f.instruction(&I::I32Load(memarg(r.data.cands_base + 4)));
    f.instruction(&I::LocalSet(6)); // dense

    // if bound[dense] == k + 1
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(r.data.bound_base)));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Load(memarg(r.data.cands_base + 8)));
    f.instruction(&I::LocalTee(7)); // f = fp_start
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Load(memarg(r.data.cands_base + 12)));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(8)); // f_end
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(10)); // hit = 0

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::I32Const(3));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(9));
    // fp.start < end && start < fp.end
    f.instruction(&I::I32Load(memarg(r.data.footprints_base)));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32LtU);
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Load(memarg(r.data.footprints_base + 4)));
    f.instruction(&I::I32LtU);
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::LocalSet(10));
    f.instruction(&I::Br(2)); // break inner block
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(7));
    f.instruction(&I::Br(0));
    f.instruction(&I::End); // inner loop
    f.instruction(&I::End); // inner block

    f.instruction(&I::LocalGet(10));
    f.instruction(&I::If(BlockType::Empty));
    // bound[dense] = 0
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Store(memarg(r.data.bound_base)));
    f.instruction(&I::End);
    f.instruction(&I::End); // if bound

    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(3));
    f.instruction(&I::Br(0));
    f.instruction(&I::End); // outer loop
    f.instruction(&I::End); // outer block
    f.instruction(&I::End);
    f
}

/// Emit a 16-byte interval copy `intervals[dst_idx] = intervals[src_idx]`.
fn copy_interval(f: &mut Function, base: u32, dst_idx: u32, src_idx: u32, tmp_d: u32, tmp_s: u32) {
    f.instruction(&I::LocalGet(dst_idx));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalSet(tmp_d));
    f.instruction(&I::LocalGet(src_idx));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalSet(tmp_s));
    for off in [0u32, 4, 8, 12] {
        f.instruction(&I::LocalGet(tmp_d));
        f.instruction(&I::LocalGet(tmp_s));
        f.instruction(&I::I32Load(memarg(base + off)));
        f.instruction(&I::I32Store(memarg(base + off)));
    }
}

/// `(start, end) -> ()`: remove `[start, end)` from active provenance
/// intervals and unbind every affected candidate. Non-wrapping `start < end`.
pub(crate) fn invalidate_span(r: &Refs, unbind: u32) -> Function {
    // params: 0=start, 1=end
    // locals: 2=i, 3=n, 4=ptr, 5=is, 6=ie, 7=pl, 8=inst, 9=j, 10=td, 11=ts
    let mut f = Function::new([(10, ValType::I32)]);
    let ib = r.data.intervals_base;
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base)));
    f.instruction(&I::LocalSet(3)); // n
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(2)); // i = 0

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1)); // break

    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(4));
    f.instruction(&I::I32Load(memarg(ib)));
    f.instruction(&I::LocalSet(5)); // is
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::LocalSet(6)); // ie

    // if ie <= start: i += 1; continue
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32LeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(2));
    f.instruction(&I::Br(1));
    f.instruction(&I::End);

    // if is >= end: break
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));

    // Overlap! Increment binding epoch, load placement & instance, unbind affected candidates.
    f.instruction(&I::GlobalGet(r.epoch_global));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::GlobalSet(r.epoch_global));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Load(memarg(ib + 8)));
    f.instruction(&I::LocalSet(7)); // pl
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Load(memarg(ib + 12)));
    f.instruction(&I::LocalSet(8)); // inst

    f.instruction(&I::LocalGet(7));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::Call(unbind));

    // Case 1: start <= is && ie <= end -> delete interval i
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32LeU);
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32LeU);
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalSet(3)); // n -= 1
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::LocalSet(9)); // j = i
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(11)); // ts temporarily holds j + 1
    copy_interval(&mut f, ib, 9, 11, 10, 11);
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(9));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::Br(1)); // continue with same i
    f.instruction(&I::End);

    // Case 2: is < start && end < ie -> split into [is, start) and [end, ie)
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32LtU);
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32LtU);
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    // left half: intervals[i].end = start
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Store(memarg(ib + 4)));
    // right half if room: shift tail right by 1
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(MAX_INTERVALS as i32));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::LocalSet(9)); // j = n
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::I32LeU);
    f.instruction(&I::BrIf(1)); // stop when j <= i + 1
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalSet(11)); // j - 1
    copy_interval(&mut f, ib, 9, 11, 10, 11);
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalSet(9));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    // write intervals[i + 1] = (end, ie, pl, inst)
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(10));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Store(memarg(ib)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Store(memarg(ib + 4)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::I32Store(memarg(ib + 8)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::I32Store(memarg(ib + 12)));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(3)); // n += 1
    f.instruction(&I::End);
    f.instruction(&I::Br(2)); // break outer block
    f.instruction(&I::End);

    // Case 3: is < start -> clip right end to start, advance i
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Store(memarg(ib + 4)));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(2));
    f.instruction(&I::Br(1));
    f.instruction(&I::End);

    // Case 4: right survives -> clip left start to end, done
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Store(memarg(ib)));
    f.instruction(&I::Br(1));
    f.instruction(&I::End); // outer loop
    f.instruction(&I::End); // outer block

    // Save n_intervals and bump generation.
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Store(memarg(r.data.base)));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base + 8)));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::I32Store(memarg(r.data.base + 8)));
    f.instruction(&I::End);
    f
}

/// `(offset, len) -> ()`: unbind every slot whose bound candidate depends
/// on a byte in the range (wrapping at the 16 MiB window).
pub(crate) fn invalidate(inv_span: u32) -> Function {
    // params: 0=offset, 1=len; locals: 2=clamped_len, 3=end
    let mut f = Function::new([(2, ValType::I32)]);
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::I32LtU);
    f.instruction(&I::Select);
    f.instruction(&I::LocalSet(2));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalTee(3));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::I32LeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::Call(inv_span));
    f.instruction(&I::Else);
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::Call(inv_span));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::I32Sub);
    f.instruction(&I::Call(inv_span));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f
}

/// `(p, start, end, inst) -> ()`: invalidate `[start, end)`, record/coalesce
/// placement `p`'s provenance interval, and bind every candidate of `p` whose
/// full footprint is now covered.
pub(crate) fn publish_span(r: &Refs, inv_span: u32, cover: u32) -> Function {
    // params: 0=p, 1=start, 2=end, 3=inst
    // locals: 4=n, 5=pos, 6=ptr, 7=merge_prev, 8=merge_next, 9=j, 10=td, 11=ts
    //         12=k, 13=k_end, 14=dense, 15=f, 16=f_end, 17=ok
    let mut f = Function::new([(14, ValType::I32)]);
    let ib = r.data.intervals_base;

    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::Call(inv_span));

    // Load n; find pos = first i with intervals[i].start >= end.
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base)));
    f.instruction(&I::LocalSet(4)); // n
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(5)); // pos = 0
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(ib)));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(5));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);

    // merge_prev = pos > 0 && intervals[pos-1].end == start && intervals[pos-1].placement == p
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(7));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(6));
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Eq);
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(ib + 8)));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Eq);
    f.instruction(&I::I32And);
    f.instruction(&I::LocalSet(7));
    f.instruction(&I::End);

    // merge_next = pos < n && intervals[pos].start == end && intervals[pos].placement == p
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(8));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(6));
    f.instruction(&I::I32Load(memarg(ib)));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Eq);
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(ib + 8)));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Eq);
    f.instruction(&I::I32And);
    f.instruction(&I::LocalSet(8));
    f.instruction(&I::End);

    // Insert or coalesce into intervals.
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    // Both: extend prev to next.end, delete pos.
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(10));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::I32Store(memarg(ib + 4)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Store(memarg(ib + 12)));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalSet(4));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::LocalSet(9));
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(11));
    copy_interval(&mut f, ib, 9, 11, 10, 11);
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(9));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::Else);
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::If(BlockType::Empty));
    // merge_prev only: intervals[pos-1].end = end, inst = inst
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(10));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Store(memarg(ib + 4)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Store(memarg(ib + 12)));
    f.instruction(&I::Else);
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::If(BlockType::Empty));
    // merge_next only: intervals[pos].start = start, inst = inst
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(10));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Store(memarg(ib)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Store(memarg(ib + 12)));
    f.instruction(&I::Else);
    // Fresh insert at pos if room.
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Const(MAX_INTERVALS as i32));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalSet(9)); // j = n
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32LeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalSet(11));
    copy_interval(&mut f, ib, 9, 11, 10, 11);
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalSet(9));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(10));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Store(memarg(ib)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Store(memarg(ib + 4)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Store(memarg(ib + 8)));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Store(memarg(ib + 12)));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(4));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::End);

    // Save n_intervals.
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Store(memarg(r.data.base)));
    // Increment binding epoch so active lifted frames detect replacement.
    f.instruction(&I::GlobalGet(r.epoch_global));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::GlobalSet(r.epoch_global));

    // Rebind candidates of placement p whose full footprint is now covered.
    if r.cand_table.is_some() {
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::I32Const(3));
        f.instruction(&I::I32Shl);
        f.instruction(&I::LocalTee(6));
        f.instruction(&I::I32Load(memarg(r.data.slices_base)));
        f.instruction(&I::LocalTee(12)); // k = first
        f.instruction(&I::LocalGet(6));
        f.instruction(&I::I32Load(memarg(r.data.slices_base + 4)));
        f.instruction(&I::I32Add);
        f.instruction(&I::LocalSet(13)); // k_end

        f.instruction(&I::Block(BlockType::Empty));
        f.instruction(&I::Loop(BlockType::Empty));
        f.instruction(&I::LocalGet(12));
        f.instruction(&I::LocalGet(13));
        f.instruction(&I::I32GeU);
        f.instruction(&I::BrIf(1));

        f.instruction(&I::LocalGet(12));
        f.instruction(&I::I32Const(4));
        f.instruction(&I::I32Shl);
        f.instruction(&I::LocalTee(6));
        f.instruction(&I::I32Load(memarg(r.data.cands_base + 4)));
        f.instruction(&I::LocalSet(14)); // dense

        // Skip if already bound to k + 1.
        f.instruction(&I::LocalGet(14));
        f.instruction(&I::I32Const(2));
        f.instruction(&I::I32Shl);
        f.instruction(&I::I32Load(memarg(r.data.bound_base)));
        f.instruction(&I::LocalGet(12));
        f.instruction(&I::I32Const(1));
        f.instruction(&I::I32Add);
        f.instruction(&I::I32Ne);
        f.instruction(&I::If(BlockType::Empty));

        f.instruction(&I::LocalGet(6));
        f.instruction(&I::I32Load(memarg(r.data.cands_base + 8)));
        f.instruction(&I::LocalTee(15)); // f = fp_start
        f.instruction(&I::LocalGet(6));
        f.instruction(&I::I32Load(memarg(r.data.cands_base + 12)));
        f.instruction(&I::I32Add);
        f.instruction(&I::LocalSet(16)); // f_end
        f.instruction(&I::I32Const(1));
        f.instruction(&I::LocalSet(17)); // ok = 1

        f.instruction(&I::Block(BlockType::Empty));
        f.instruction(&I::Loop(BlockType::Empty));
        f.instruction(&I::LocalGet(15));
        f.instruction(&I::LocalGet(16));
        f.instruction(&I::I32GeU);
        f.instruction(&I::BrIf(1));
        f.instruction(&I::LocalGet(15));
        f.instruction(&I::I32Const(3));
        f.instruction(&I::I32Shl);
        f.instruction(&I::LocalSet(10));
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::LocalGet(10));
        f.instruction(&I::I32Load(memarg(r.data.footprints_base)));
        f.instruction(&I::LocalGet(10));
        f.instruction(&I::I32Load(memarg(r.data.footprints_base + 4)));
        f.instruction(&I::Call(cover));
        f.instruction(&I::I32Eqz);
        f.instruction(&I::If(BlockType::Empty));
        f.instruction(&I::I32Const(0));
        f.instruction(&I::LocalSet(17));
        f.instruction(&I::Br(2));
        f.instruction(&I::End);
        f.instruction(&I::LocalGet(15));
        f.instruction(&I::I32Const(1));
        f.instruction(&I::I32Add);
        f.instruction(&I::LocalSet(15));
        f.instruction(&I::Br(0));
        f.instruction(&I::End);
        f.instruction(&I::End);

        f.instruction(&I::LocalGet(17));
        f.instruction(&I::If(BlockType::Empty));
        // bound[dense] = k + 1
        f.instruction(&I::LocalGet(14));
        f.instruction(&I::I32Const(2));
        f.instruction(&I::I32Shl);
        f.instruction(&I::LocalGet(12));
        f.instruction(&I::I32Const(1));
        f.instruction(&I::I32Add);
        f.instruction(&I::I32Store(memarg(r.data.bound_base)));
        f.instruction(&I::End);
        f.instruction(&I::End); // if not already bound

        f.instruction(&I::LocalGet(12));
        f.instruction(&I::I32Const(1));
        f.instruction(&I::I32Add);
        f.instruction(&I::LocalSet(12));
        f.instruction(&I::Br(0));
        f.instruction(&I::End);
        f.instruction(&I::End);
    }

    f.instruction(&I::End);
    f
}

/// `(p, offset, len) -> ()`: publish `[offset, offset+len)` of placement `p`,
/// splitting across the 16 MiB window wraparound if needed.
pub(crate) fn publish_any(r: &Refs, pub_span: u32) -> Function {
    // params: 0=p, 1=offset, 2=len; locals: 3=inst, 4=clamped_len, 5=end
    let mut f = Function::new([(3, ValType::I32)]);
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    // inst = next_instance++
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base + 4)));
    f.instruction(&I::LocalTee(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::I32Store(memarg(r.data.base + 4)));
    f.instruction(&I::Drop);

    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::I32LtU);
    f.instruction(&I::Select);
    f.instruction(&I::LocalSet(4));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalTee(5));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::I32LeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::Call(pub_span));
    f.instruction(&I::Else);
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::Call(pub_span));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(WINDOW));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::Call(pub_span));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f
}

/// `(addr, len, lba, sector_off) -> ()`: native/disc write notification.
/// Always invalidates `[addr & WINDOW_MASK, +len)`; if `lba >= 0` matches a
/// declared disc extent loading at that exact window address, publishes the
/// valid slice of that placement.
pub(crate) fn native_write(r: &Refs, invalidate: u32, publish_any: u32) -> Function {
    // params: 0=addr, 1=len, 2=lba, 3=sec_off
    // locals: 4=off, 5=i, 6=ptr, 7=eb, 8=avail, 9=pub_len
    let mut f = Function::new([(6, ValType::I32)]);
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(WINDOW_MASK as i32));
    f.instruction(&I::I32And);
    f.instruction(&I::LocalTee(4));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::Call(invalidate));

    if r.data.n_extents == 0 {
        f.instruction(&I::End);
        return f;
    }
    // Unknown source (lba < 0): invalidation alone is complete.
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32LtS);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(5)); // i = 0
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(r.data.n_extents as i32));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));

    // ptr = i * 24
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(24));
    f.instruction(&I::I32Mul);
    f.instruction(&I::LocalTee(6));
    // lba_start <= lba && lba < lba_end
    f.instruction(&I::I32Load(memarg(r.data.extents_base)));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32LeU);
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(r.data.extents_base + 4)));
    f.instruction(&I::I32LtU);
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    // eb = (lba - lba_start) * 2048 + sec_off
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(r.data.extents_base)));
    f.instruction(&I::I32Sub);
    f.instruction(&I::I32Const(11));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalTee(7)); // eb
    // eb < byte_len && off == vram_offset + eb
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(r.data.extents_base + 12)));
    f.instruction(&I::I32LtU);
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(r.data.extents_base + 16)));
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::I32Add);
    f.instruction(&I::I32Const(WINDOW_MASK as i32));
    f.instruction(&I::I32And);
    f.instruction(&I::I32Eq);
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    // avail = byte_len - eb; pub_len = min(len, avail)
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(r.data.extents_base + 12)));
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalTee(8));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32LtU);
    f.instruction(&I::Select);
    f.instruction(&I::LocalSet(9));
    // publish_any(placement, off, pub_len)
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Load(memarg(r.data.extents_base + 8)));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::Call(publish_any));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(5));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::End);
    f
}

/// `(off) -> i32`: return index `i` of the active provenance interval covering
/// window offset `off` (`start <= off < end`), or `-1` if unbound.
pub(crate) fn find_interval(r: &Refs) -> Function {
    // param: 0=off; locals: 1=i, 2=n, 3=ptr
    let mut f = Function::new([(3, ValType::I32)]);
    let ib = r.data.intervals_base;
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base)));
    f.instruction(&I::LocalSet(2)); // n
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(1)); // i = 0

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));

    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(3));
    // if start > off: sorted, so no later interval can cover off
    f.instruction(&I::I32Load(memarg(ib)));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32GtU);
    f.instruction(&I::BrIf(1));

    // if off < end: return i
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(1));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);

    f.instruction(&I::I32Const(-1));
    f.instruction(&I::End);
    f
}

/// `(start, end) -> i32`: return 1 iff every byte in `[start, end)` is covered
/// by a contiguous union of known placement intervals (no unbound holes).
pub(crate) fn intervals_any_cover(r: &Refs) -> Function {
    // params: 0=start, 1=end; locals: 2=cur, 3=i, 4=n, 5=ptr, 6=is, 7=ie
    let mut f = Function::new([(6, ValType::I32)]);
    let ib = r.data.intervals_base;
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalSet(2)); // cur = start
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(r.data.base)));
    f.instruction(&I::LocalSet(4)); // n
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(3)); // i = 0

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    // if cur >= end: return 1
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32GeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    // if i >= n: break (return 0)
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));

    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(5));
    f.instruction(&I::I32Load(memarg(ib)));
    f.instruction(&I::LocalSet(6)); // is
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::LocalSet(7)); // ie

    // if ie <= cur: i += 1; continue
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32LeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(3));
    f.instruction(&I::Br(1));
    f.instruction(&I::End);

    // if is > cur: gap -> return 0
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32GtU);
    f.instruction(&I::BrIf(1));

    // cur = ie; i += 1
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::LocalSet(2));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(3));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);

    f.instruction(&I::I32Const(0));
    f.instruction(&I::End);
    f
}

/// `(pc, placement) -> i32`: return 1 iff `placement` currently owns `pc`.
pub(crate) fn binding_owns(r: &Refs, find_iv: u32) -> Function {
    // params: 0=pc, 1=placement; local: 2=idx
    let mut f = Function::new([(1, ValType::I32)]);
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(WINDOW_MASK as i32));
    f.instruction(&I::I32And);
    f.instruction(&I::Call(find_iv));
    f.instruction(&I::LocalTee(2));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32LtS);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(r.data.intervals_base + 8)));
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Eq);
    f.instruction(&I::End);
    f
}

/// `(idx, val) -> ()`: store word `idx` of continuation handoff state.
pub(crate) fn cont_put(r: &Refs) -> Function {
    let mut f = Function::new([]);
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Store(memarg(r.data.cont_state_base)));
    f.instruction(&I::End);
    f
}

/// `(idx, a, b, c, d) -> ()`: store 4 consecutive words of continuation state.
pub(crate) fn cont_put4(r: &Refs) -> Function {
    let mut f = Function::new([(1, ValType::I32)]);
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalSet(5));
    for (k, param) in [(0u32, 1u32), (4, 2), (8, 3), (12, 4)] {
        f.instruction(&I::LocalGet(5));
        f.instruction(&I::LocalGet(param));
        f.instruction(&I::I32Store(memarg(r.data.cont_state_base + k)));
    }
    f.instruction(&I::End);
    f
}

/// `(idx) -> i32`: load word `idx` of continuation handoff state.
pub(crate) fn cont_get(r: &Refs) -> Function {
    let mut f = Function::new([]);
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(r.data.cont_state_base)));
    f.instruction(&I::End);
    f
}

/// `(pc) -> i64`: compiled-handle continuation trampoline loop. Looks up the
/// placement owning `pc`, finds its compiled call-free `psxw_c_*` continuation
/// covering `pc`, invokes it with `(pc, lim_s, lim_e)`, and handles its return
/// status:
/// - `0`: handoff (`pc = CONT_STATE[0]`, loop)
/// - `1`: return (`CONT_STATE[2..3]`)
/// - `2..=5`: non-tail call (indirect/bios/kernel/syscall), preserving
///   `CONT_STATE[0..34]` across the call in Wasm locals (safe under nested
///   continuations and Asyncify thread switches!)
/// - `6..=8`: tail call (indirect/bios/kernel)
/// - `9`: `ReturnFromException`
#[allow(clippy::too_many_arguments)]
pub(crate) fn cont_trampoline(
    r: &Refs,
    find_iv: u32,
    indirect: u32,
    bios: u32,
    kernel: u32,
    syscall: u32,
    rfe: u32,
    rfe_tag: u32,
) -> Function {
    // param: 0=pc
    // locals:
    //   1=off, 2=iv, 3=lim_s, 4=lim_e, 5=pl, 6=lo, 7=hi, 8=mid, 9=ptr, 10=tbl_idx
    //   11=status, 12=ct, 13=ca
    //   14..=47 = saved[0..34] (CONT_STATE[0..34] preserved across calls)
    //   48 = ret64 (i64)
    let mut f = Function::new([(47, ValType::I32), (1, ValType::I64)]);
    let ib = r.data.intervals_base;
    let cs = r.data.cont_state_base;
    let Some(cand_table) = r.cand_table else {
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::Call(r.untranslated));
        f.instruction(&I::End);
        return f;
    };

    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(WINDOW_MASK as i32));
    f.instruction(&I::I32And);
    f.instruction(&I::LocalTee(1)); // off
    f.instruction(&I::Call(find_iv));
    f.instruction(&I::LocalTee(2)); // iv
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32LtS);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::Call(r.untranslated));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(2));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(9));
    f.instruction(&I::I32Load(memarg(ib)));
    f.instruction(&I::LocalSet(3)); // lim_s
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Load(memarg(ib + 4)));
    f.instruction(&I::LocalSet(4)); // lim_e
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Load(memarg(ib + 8)));
    f.instruction(&I::LocalSet(5)); // pl

    // Look up [start_off, end_off, tbl_idx] in CONT_SLICE[pl] (sorted by start_off).
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(3));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(9));
    f.instruction(&I::I32Load(memarg(r.data.cont_slices_base)));
    f.instruction(&I::LocalTee(6)); // lo = first
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Load(memarg(r.data.cont_slices_base + 4)));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(7)); // hi = first + count
    f.instruction(&I::I32Const(-1));
    f.instruction(&I::LocalSet(10)); // tbl_idx = -1

    // Binary search over [lo, hi) for start_off <= off < end_off.
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    // mid = lo + ((hi - lo) >> 1)
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Sub);
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalTee(8));
    // ptr = mid * 12
    f.instruction(&I::I32Const(12));
    f.instruction(&I::I32Mul);
    f.instruction(&I::LocalTee(9));
    // if off < meta.start_off: hi = mid
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Load(memarg(r.data.cont_meta_base)));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::LocalSet(7));
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    // if off >= meta.end_off: lo = mid + 1
    f.instruction(&I::LocalGet(1));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Load(memarg(r.data.cont_meta_base + 4)));
    f.instruction(&I::I32GeU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(6));
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    // Found!
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32Load(memarg(r.data.cont_meta_base + 8)));
    f.instruction(&I::LocalSet(10));
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(10));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32LtS);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::Call(r.untranslated));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // Invoke call-free continuation: (pc, lim_s, lim_e) -> status.
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::LocalGet(3));
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::CallIndirect { type_index: r.cont_ty, table_index: cand_table });
    f.instruction(&I::LocalTee(11)); // status

    // status == 0: HANDOFF (pc = CONT_STATE[0]; loop)
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(cs)));
    f.instruction(&I::LocalSet(0));
    f.instruction(&I::Br(1)); // continue outer loop
    f.instruction(&I::End);

    // status == 1: RETURN ((u64)CONT_STATE[2] | ((u64)CONT_STATE[3] << 32))
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(cs + 8)));
    f.instruction(&I::I64ExtendI32U);
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(cs + 12)));
    f.instruction(&I::I64ExtendI32U);
    f.instruction(&I::I64Const(32));
    f.instruction(&I::I64Shl);
    f.instruction(&I::I64Or);
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // status == 9: ReturnFromException
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(9));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::Call(rfe));
    f.instruction(&I::Throw(rfe_tag));
    f.instruction(&I::End);

    // Load ct = CONT_STATE[34], ca = CONT_STATE[35]
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(cs + 34 * 4)));
    f.instruction(&I::LocalSet(12));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(cs + 35 * 4)));
    f.instruction(&I::LocalSet(13));

    // status == 6: tail Indirect
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(6));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(13));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(cs + 8)));
    f.instruction(&I::GlobalSet(r.chain_global));
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(12));
    for k in 4..8u32 {
        f.instruction(&I::I32Const(0));
        f.instruction(&I::I32Load(memarg(cs + k * 4)));
    }
    f.instruction(&I::Call(indirect));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // status == 7: tail Bios
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(7));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(12));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Load(memarg(cs + 9 * 4)));
    for k in 4..8u32 {
        f.instruction(&I::I32Const(0));
        f.instruction(&I::I32Load(memarg(cs + k * 4)));
    }
    f.instruction(&I::Call(bios));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // status == 8: tail Kernel
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(8));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(12));
    for k in 4..8u32 {
        f.instruction(&I::I32Const(0));
        f.instruction(&I::I32Load(memarg(cs + k * 4)));
    }
    f.instruction(&I::Call(kernel));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // status in 2..=5: non-tail call. Preserve CONT_STATE[0..34] in locals 14..=47.
    for k in 0..34u32 {
        f.instruction(&I::I32Const(0));
        f.instruction(&I::I32Load(memarg(cs + k * 4)));
        f.instruction(&I::LocalSet(14 + k));
    }

    // Perform the call based on status (2=indirect, 3=bios, 4=kernel, 5=syscall).
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(13));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(14 + 2));
    f.instruction(&I::GlobalSet(r.chain_global));
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(12));
    for k in 4..8u32 {
        f.instruction(&I::LocalGet(14 + k));
    }
    f.instruction(&I::Call(indirect));
    f.instruction(&I::LocalSet(48));
    f.instruction(&I::Else);
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(3));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(12));
    f.instruction(&I::LocalGet(14 + 9));
    for k in 4..8u32 {
        f.instruction(&I::LocalGet(14 + k));
    }
    f.instruction(&I::Call(bios));
    f.instruction(&I::LocalSet(48));
    f.instruction(&I::Else);
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(12));
    for k in 4..8u32 {
        f.instruction(&I::LocalGet(14 + k));
    }
    f.instruction(&I::Call(kernel));
    f.instruction(&I::LocalSet(48));
    f.instruction(&I::Else);
    // status == 5: syscall
    for k in 4..8u32 {
        f.instruction(&I::LocalGet(14 + k));
    }
    f.instruction(&I::Call(syscall));
    f.instruction(&I::LocalSet(14 + 2));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::End);

    // For status != 5, unpack ret64 into saved[2] (v0) and saved[3] (v1).
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(5));
    f.instruction(&I::I32Ne);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(48));
    f.instruction(&I::I32WrapI64);
    f.instruction(&I::LocalSet(14 + 2));
    f.instruction(&I::LocalGet(48));
    f.instruction(&I::I64Const(32));
    f.instruction(&I::I64ShrU);
    f.instruction(&I::I32WrapI64);
    f.instruction(&I::LocalSet(14 + 3));
    f.instruction(&I::End);

    // Rare post-call tail transfer (ca & 2): tail-call saved[0] and return.
    f.instruction(&I::LocalGet(13));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(13));
    f.instruction(&I::I32Const(8));
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(14));
    f.instruction(&I::LocalGet(14 + 9));
    for k in 4..8u32 {
        f.instruction(&I::LocalGet(14 + k));
    }
    f.instruction(&I::Call(bios));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(13));
    f.instruction(&I::I32Const(16));
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(14));
    for k in 4..8u32 {
        f.instruction(&I::LocalGet(14 + k));
    }
    f.instruction(&I::Call(kernel));
    f.instruction(&I::Return);
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(13));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32And);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(14 + 2));
    f.instruction(&I::GlobalSet(r.chain_global));
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(14));
    for k in 4..8u32 {
        f.instruction(&I::LocalGet(14 + k));
    }
    f.instruction(&I::Call(indirect));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // Restore saved[0..34] -> CONT_STATE[0..34], set pc = saved[0], and loop.
    for k in 0..34u32 {
        f.instruction(&I::I32Const(0));
        f.instruction(&I::LocalGet(14 + k));
        f.instruction(&I::I32Store(memarg(cs + k * 4)));
    }
    f.instruction(&I::LocalGet(14));
    f.instruction(&I::LocalSet(0));
    f.instruction(&I::Br(0));
    f.instruction(&I::End); // loop
    f.instruction(&I::I64Const(0));
    f.instruction(&I::End);
    f
}

/// `(addr, a0, a1, a2, a3) -> i64`: slow path from `Synth::Bound` when
/// `bound[dense] == 0`. Verifies the entry placement's candidate footprint is
/// 100% covered by known placements (rejecting unbound/patched holes at
/// `addr`), initializes continuation state, and enters `cont_trampoline`.
pub(crate) fn cont_entry(r: &Refs, find_iv: u32, any_cover: u32, trampoline: u32) -> Function {
    // params: 0=addr, 1=a0, 2=a1, 3=a2, 4=a3
    // locals: 5=off, 6=iv, 7=pl, 8=k, 9=k_end, 10=ptr, 11=f, 12=f_end, 13=found, 14=fp_ptr
    let mut f = Function::new([(10, ValType::I32)]);
    let ib = r.data.intervals_base;

    f.instruction(&I::LocalGet(0));
    f.instruction(&I::I32Const(WINDOW_MASK as i32));
    f.instruction(&I::I32And);
    f.instruction(&I::LocalTee(5)); // off
    f.instruction(&I::Call(find_iv));
    f.instruction(&I::LocalTee(6)); // iv
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32LtS);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::Call(r.untranslated));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // pl = intervals[iv].placement
    f.instruction(&I::LocalGet(6));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(ib + 8)));
    f.instruction(&I::LocalSet(7));

    // Find candidate of `pl` matching table_index(addr) = off >> 2.
    f.instruction(&I::LocalGet(7));
    f.instruction(&I::I32Const(3));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(10));
    f.instruction(&I::I32Load(memarg(r.data.slices_base)));
    f.instruction(&I::LocalTee(8)); // k
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::I32Load(memarg(r.data.slices_base + 4)));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(9)); // k_end
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(13)); // found = 0

    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::LocalGet(9));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(10));
    f.instruction(&I::I32Load(memarg(r.data.cands_base)));
    f.instruction(&I::LocalGet(5));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::I32Eq);
    f.instruction(&I::If(BlockType::Empty));
    // Verify every range in this candidate's footprint is covered by SOME known placement.
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::I32Load(memarg(r.data.cands_base + 8)));
    f.instruction(&I::LocalTee(11)); // f
    f.instruction(&I::LocalGet(10));
    f.instruction(&I::I32Load(memarg(r.data.cands_base + 12)));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(12)); // f_end
    f.instruction(&I::I32Const(1));
    f.instruction(&I::LocalSet(13)); // found = 1
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::LocalGet(12));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(3));
    f.instruction(&I::I32Shl);
    f.instruction(&I::LocalTee(14));
    f.instruction(&I::I32Load(memarg(r.data.footprints_base)));
    f.instruction(&I::LocalGet(14));
    f.instruction(&I::I32Load(memarg(r.data.footprints_base + 4)));
    f.instruction(&I::Call(any_cover));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(13));
    f.instruction(&I::Br(2));
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(11));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(11));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::Br(2)); // done searching candidate
    f.instruction(&I::End);
    f.instruction(&I::LocalGet(8));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(8));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(13));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(0));
    f.instruction(&I::Call(r.untranslated));
    f.instruction(&I::Return);
    f.instruction(&I::End);

    // Zero CONT_STATE[0..38], set entry o32 registers (a0..a3, gp, sp).
    f.instruction(&I::I32Const(r.data.cont_state_base as i32));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32Const(38 * 4));
    f.instruction(&I::MemoryFill(0));
    for (idx, param) in [(4u32, 1u32), (5, 2), (6, 3), (7, 4)] {
        f.instruction(&I::I32Const(0));
        f.instruction(&I::LocalGet(param));
        f.instruction(&I::I32Store(memarg(r.data.cont_state_base + idx * 4)));
    }
    f.instruction(&I::I32Const(0));
    f.instruction(&I::GlobalGet(r.gp_global));
    f.instruction(&I::I32Store(memarg(r.data.cont_state_base + 28 * 4)));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::GlobalGet(r.sp_global));
    f.instruction(&I::I32Store(memarg(r.data.cont_state_base + 29 * 4)));

    f.instruction(&I::LocalGet(0));
    f.instruction(&I::Call(trampoline));
    f.instruction(&I::End);
    f
}

/// `(state_ptr) -> ()`: dispatch a declared source-owned C continuation slot
/// (`psxw_continue_<slot>`) to the handler registered for the placement
/// currently published at `anchor`.
pub(crate) fn c_continuation(r: &Refs, anchor: u32, find_iv: u32, handlers: &[(usize, u32)]) -> Function {
    // param: 0=state_ptr; locals: 1=iv, 2=pl
    let mut f = Function::new([(2, ValType::I32)]);
    f.instruction(&I::I32Const(slot(anchor) as i32));
    f.instruction(&I::Call(find_iv));
    f.instruction(&I::LocalTee(1));
    f.instruction(&I::I32Const(0));
    f.instruction(&I::I32LtS);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(anchor as i32));
    f.instruction(&I::Call(r.untranslated));
    f.instruction(&I::Drop);
    f.instruction(&I::Return);
    f.instruction(&I::End);

    f.instruction(&I::LocalGet(1));
    f.instruction(&I::I32Const(4));
    f.instruction(&I::I32Shl);
    f.instruction(&I::I32Load(memarg(r.data.intervals_base + 8)));
    f.instruction(&I::LocalSet(2)); // pl

    for &(p, func_idx) in handlers {
        f.instruction(&I::LocalGet(2));
        f.instruction(&I::I32Const(p as i32));
        f.instruction(&I::I32Eq);
        f.instruction(&I::If(BlockType::Empty));
        f.instruction(&I::LocalGet(0));
        f.instruction(&I::Call(func_idx));
        f.instruction(&I::Return);
        f.instruction(&I::End);
    }
    f.instruction(&I::I32Const(anchor as i32));
    f.instruction(&I::Call(r.untranslated));
    f.instruction(&I::Drop);
    f.instruction(&I::End);
    f
}

/// How an instrumented operation is called.
pub(crate) enum Shape {
    /// `(a0..a3) -> i64`.
    O32,
    /// A C function: its parameters, where each o32 argument word comes
    /// from (those whose position is proven), and where v0 comes from
    /// ([`marshal::c_shape`]).
    C { params: u32, words: Vec<Word>, v0: marshal::V0 },
}

impl Shape {
    /// Whether it returns a first o32 word a rule can read.
    fn returns(&self) -> bool {
        match self {
            Shape::O32 => true,
            Shape::C { v0, .. } => *v0 != marshal::V0::None,
        }
    }
}

/// The wrapper's locals.
struct Locals {
    params: u32,
    res: Option<u32>,
    sp0: u32,
    dst: u32,
    len: u32,
    so: u32,
    sel: u32,
    ok: u32,
    rel: u32,
    /// Argument words captured at entry, before the body can change them:
    /// o32 stack words, and a C function's (a struct copy is memory).
    captured: BTreeMap<u32, u32>,
}

/// An instrumented operation: `inner` with the same signature, the rules'
/// effects at entry and on return. Arguments are read as o32 words; the
/// call itself is unchanged.
#[allow(clippy::too_many_arguments)]
pub(crate) fn operation(
    r: &Refs,
    name: &str,
    shape: &Shape,
    sig_results: &[ValType],
    inner: u32,
    rules: &[usize],
    sp_global: u32,
    publish_any: u32,
    invalidate: u32,
) -> anyhow::Result<Function> {
    let rules: Vec<(usize, &Rule)> = rules.iter().map(|&i| (i, &r.binding.rules[i])).collect();
    let mut used: Vec<&Value> = Vec::new();
    for (_, rule) in &rules {
        used.extend([&rule.destination, &rule.length]);
        if let Effect::Publish { target, source_offset } = &rule.effect {
            if let Target::Selector { value, .. } = target {
                used.push(value);
            }
            if let Offset::Value(v) | Offset::DeriveChecked(v) = source_offset {
                used.push(v);
            }
        }
    }
    let params = match shape {
        Shape::O32 => 4,
        Shape::C { params, .. } => *params,
    };
    let result_ty = sig_results.first().copied();
    let mut next = params;
    let res = result_ty.map(|_| {
        next += 1;
        next - 1
    });
    let first = next;
    let mut l = Locals { params, res, sp0: first, dst: first + 1, len: first + 2, so: first + 3, sel: first + 4, ok: first + 5, rel: first + 6, captured: BTreeMap::new() };
    next = first + 7;
    for v in &used {
        let arg = match v {
            Value::Arg(a) | Value::Field { arg: a, .. } => *a,
            _ => continue,
        };
        if let Shape::C { words, .. } = shape {
            anyhow::ensure!(
                (arg as usize) < words.len(),
                "binding.invalid_fact: {name} has {} argument words; a rule reads arg:{arg}",
                words.len()
            );
        }
        let capture = matches!(shape, Shape::C { .. }) || arg >= 4;
        if capture && !l.captured.contains_key(&arg) {
            l.captured.insert(arg, next);
            next += 1;
        }
        if matches!(v, Value::Return) {
            anyhow::ensure!(shape.returns(), "binding.invalid_fact: {name} returns nothing; a rule reads `return`");
        }
    }
    for (_, rule) in &rules {
        anyhow::ensure!(
            rule.success == Success::Always || shape.returns(),
            "binding.invalid_fact: rule `{}` tests the result of {name}, which returns nothing",
            rule.id
        );
    }
    let mut groups = Vec::new();
    if let Some(t) = result_ty {
        groups.push((1, t));
    }
    groups.push((next - first, ValType::I32));
    let mut f = Function::new(groups);
    // Capture argument words before the call can change them.
    f.instruction(&I::GlobalGet(sp_global));
    f.instruction(&I::LocalSet(l.sp0));
    for (&arg, &local) in &l.captured {
        match shape {
            Shape::O32 => marshal::load_word(&mut f, r.window, l.sp0, 16 + 4 * (arg - 4)),
            Shape::C { words, .. } => c_word(&mut f, r.window, words, arg),
        }
        f.instruction(&I::LocalSet(local));
    }
    for &(i, rule) in rules.iter().filter(|(_, r)| r.event == Event::Enter) {
        apply(&mut f, r, shape, &l, i, rule, publish_any, invalidate);
    }
    for p in 0..l.params {
        f.instruction(&I::LocalGet(p));
    }
    f.instruction(&I::Call(inner));
    if let Some(res) = l.res {
        f.instruction(&I::LocalSet(res));
    }
    for &(i, rule) in rules.iter().filter(|(_, r)| r.event == Event::Return) {
        apply(&mut f, r, shape, &l, i, rule, publish_any, invalidate);
    }
    if let Some(res) = l.res {
        f.instruction(&I::LocalGet(res));
    }
    f.instruction(&I::End);
    Ok(f)
}

/// `psxw_binding_site_<marker>(destination, length, source_offset,
/// selector, request_key)`: the rule's effect with the authored C's
/// normalized values, checked against the placement's layout and the
/// rule's cases like any other publication.
pub(crate) fn marker(r: &Refs, rule: usize, publish_any: u32, invalidate: u32) -> Function {
    let shape = Shape::C { params: 5, words: (0..5).map(Word::Param).collect(), v0: marshal::V0::None };
    let first = 5;
    let l = Locals {
        params: 5,
        res: None,
        sp0: first,
        dst: first + 1,
        len: first + 2,
        so: first + 3,
        sel: first + 4,
        ok: first + 5,
        rel: first + 6,
        captured: BTreeMap::new(),
    };
    let mut f = Function::new([(7, ValType::I32)]);
    let rule_ = &r.binding.rules[rule];
    // What the rule declares literally, the C must pass: a destination as
    // its backing bytes (an alias names the same ones).
    for (word, expected) in &rule_.checks {
        let backing = |f: &mut Function| {
            if *word == 0 {
                marshal::mask(f);
            }
        };
        f.instruction(&I::LocalGet(*word));
        backing(&mut f);
        value(&mut f, r.window, &shape, &l, expected);
        backing(&mut f);
        f.instruction(&I::I32Ne);
        f.instruction(&I::If(BlockType::Empty));
        fault(&mut f, r, rule, binding_cause::MARKER_MISMATCH, *word);
        f.instruction(&I::End);
    }
    apply(&mut f, r, &shape, &l, rule, rule_, publish_any, invalidate);
    f.instruction(&I::End);
    f
}

/// Push the first o32 return word: what [`marshal::o32_to_c`] returns in v0.
fn return_word(f: &mut Function, shape: &Shape, l: &Locals) {
    if let Shape::C { v0: marshal::V0::Sret, .. } = shape {
        f.instruction(&I::LocalGet(0));
        return;
    }
    let res = l.res.expect("validated: a result");
    f.instruction(&I::LocalGet(res));
    match shape {
        Shape::O32 => {
            f.instruction(&I::I32WrapI64);
        }
        Shape::C { v0, .. } => match v0 {
            marshal::V0::Result(wasmparser::ValType::I64) => {
                f.instruction(&I::I32WrapI64);
            }
            marshal::V0::Result(wasmparser::ValType::F32) => {
                f.instruction(&I::I32ReinterpretF32);
            }
            marshal::V0::Result(wasmparser::ValType::F64) => {
                f.instruction(&I::I64ReinterpretF64);
                f.instruction(&I::I32WrapI64);
            }
            _ => {}
        },
    }
}

/// Push o32 argument word `k`: as captured at entry, else from the
/// parameters (o32 `a0..a3`, or a `c_marker`'s values).
fn arg_word(f: &mut Function, window: u32, shape: &Shape, l: &Locals, k: u32) {
    if let Some(&local) = l.captured.get(&k) {
        f.instruction(&I::LocalGet(local));
        return;
    }
    match shape {
        Shape::O32 => {
            f.instruction(&I::LocalGet(k));
        }
        Shape::C { words, .. } => c_word(f, window, words, k),
    }
}

/// Push a C function's o32 argument word `k` from its parameters.
fn c_word(f: &mut Function, window: u32, words: &[Word], k: u32) {
    {
        match words[k as usize] {
            Word::Param(n) => {
                f.instruction(&I::LocalGet(n));
            }
            Word::Lo(n) => {
                f.instruction(&I::LocalGet(n));
                f.instruction(&I::I32WrapI64);
            }
            Word::Hi(n) => {
                f.instruction(&I::LocalGet(n));
                f.instruction(&I::I64Const(32));
                f.instruction(&I::I64ShrU);
                f.instruction(&I::I32WrapI64);
            }
            Word::F32(n) => {
                f.instruction(&I::LocalGet(n));
                f.instruction(&I::I32ReinterpretF32);
            }
            Word::F64Lo(n) | Word::F64Hi(n) => {
                f.instruction(&I::LocalGet(n));
                f.instruction(&I::I64ReinterpretF64);
                if matches!(words[k as usize], Word::F64Hi(_)) {
                    f.instruction(&I::I64Const(32));
                    f.instruction(&I::I64ShrU);
                }
                f.instruction(&I::I32WrapI64);
            }
            Word::Mem(n, off) => marshal::load_word(f, window, n, off),
            Word::Pad => {
                f.instruction(&I::I32Const(0));
            }
        }
    }
}

fn value(f: &mut Function, window: u32, shape: &Shape, l: &Locals, v: &Value) {
    match v {
        Value::Const(c) => {
            f.instruction(&I::I32Const(*c as i32));
        }
        Value::Arg(k) => arg_word(f, window, shape, l, *k),
        Value::Return => return_word(f, shape, l),
        Value::Load(addr) => {
            f.instruction(&I::I32Const((addr & WINDOW_MASK) as i32));
            f.instruction(&I::I32Load(memarg(window)));
        }
        Value::Field { arg, offset } => {
            arg_word(f, window, shape, l, *arg);
            f.instruction(&I::I32Const(*offset as i32));
            f.instruction(&I::I32Add);
            f.instruction(&I::I32Const(WINDOW_MASK as i32));
            f.instruction(&I::I32And);
            f.instruction(&I::I32Load(memarg(window)));
        }
    }
}

fn fault(f: &mut Function, r: &Refs, rule: usize, cause: u32, value_local: u32) {
    f.instruction(&I::I32Const(rule as i32));
    f.instruction(&I::I32Const(cause as i32));
    f.instruction(&I::LocalGet(value_local));
    f.instruction(&I::Call(r.fault));
    f.instruction(&I::Unreachable);
}

/// One rule's effect, if its operation succeeded.
#[allow(clippy::too_many_arguments)]
fn apply(f: &mut Function, r: &Refs, shape: &Shape, l: &Locals, index: usize, rule: &Rule, publish_any: u32, invalidate: u32) {
    let w = r.window;
    match rule.success {
        Success::Always => {
            f.instruction(&I::I32Const(1));
        }
        Success::Zero | Success::Nonzero => {
            return_word(f, shape, l);
            f.instruction(&I::I32Eqz);
            if rule.success == Success::Nonzero {
                f.instruction(&I::I32Eqz);
            }
        }
    }
    f.instruction(&I::If(BlockType::Empty));
    value(f, w, shape, l, &rule.destination);
    f.instruction(&I::LocalSet(l.dst));
    value(f, w, shape, l, &rule.length);
    f.instruction(&I::LocalSet(l.len));
    match &rule.effect {
        Effect::Invalidate => {
            f.instruction(&I::LocalGet(l.dst));
            f.instruction(&I::I32Const(WINDOW_MASK as i32));
            f.instruction(&I::I32And);
            f.instruction(&I::LocalGet(l.len));
            f.instruction(&I::Call(invalidate));
        }
        Effect::Publish { target, source_offset } => {
            if let Offset::Value(v) | Offset::DeriveChecked(v) = source_offset {
                value(f, w, shape, l, v);
                f.instruction(&I::LocalSet(l.so));
            }
            let publish_to = |f: &mut Function, p: usize| {
                check_destination(f, r, l, index, &r.binding.placements[p], source_offset);
                f.instruction(&I::I32Const(p as i32));
                f.instruction(&I::LocalGet(l.dst));
                f.instruction(&I::I32Const(WINDOW_MASK as i32));
                f.instruction(&I::I32And);
                f.instruction(&I::LocalGet(l.len));
                f.instruction(&I::Call(publish_any));
            };
            match target {
                Target::Placement(p) => publish_to(f, *p),
                Target::Selector { value: sel, cases } => {
                    value(f, w, shape, l, sel);
                    f.instruction(&I::LocalSet(l.sel));
                    f.instruction(&I::Block(BlockType::Empty));
                    for &(v, p) in cases {
                        f.instruction(&I::LocalGet(l.sel));
                        f.instruction(&I::I32Const(v as i32));
                        f.instruction(&I::I32Eq);
                        f.instruction(&I::If(BlockType::Empty));
                        publish_to(f, p);
                        f.instruction(&I::Br(1));
                        f.instruction(&I::End);
                    }
                    fault(f, r, index, binding_cause::UNKNOWN_SELECTOR, l.sel);
                    f.instruction(&I::End);
                }
            }
        }
    }
    f.instruction(&I::End);
}

/// Reject a publication outside the placement's layout: the destination
/// must be where its source offset loads, within one segment.
fn check_destination(f: &mut Function, r: &Refs, l: &Locals, rule: usize, p: &Placement, offset: &Offset) {
    let dstm = |f: &mut Function| {
        f.instruction(&I::LocalGet(l.dst));
        f.instruction(&I::I32Const(WINDOW_MASK as i32));
        f.instruction(&I::I32And);
    };
    f.instruction(&I::I32Const(0));
    f.instruction(&I::LocalSet(l.ok));
    for (file, vram) in &p.segments {
        let base = vram & WINDOW_MASK;
        let size = file.end - file.start;
        match offset {
            Offset::Value(_) => {
                // file.start <= so < file.end
                f.instruction(&I::LocalGet(l.so));
                f.instruction(&I::I32Const(file.start as i32));
                f.instruction(&I::I32Sub);
                f.instruction(&I::I32Const(size as i32));
                f.instruction(&I::I32LtU);
                // dst == base + (so - file.start)
                dstm(f);
                f.instruction(&I::LocalGet(l.so));
                f.instruction(&I::I32Const(file.start as i32));
                f.instruction(&I::I32Sub);
                f.instruction(&I::I32Const(base as i32));
                f.instruction(&I::I32Add);
                f.instruction(&I::I32Eq);
                f.instruction(&I::I32And);
                // len <= file.end - so
                f.instruction(&I::LocalGet(l.len));
                f.instruction(&I::I32Const(file.end as i32));
                f.instruction(&I::LocalGet(l.so));
                f.instruction(&I::I32Sub);
                f.instruction(&I::I32LeU);
                f.instruction(&I::I32And);
            }
            Offset::Derive | Offset::DeriveChecked(_) => {
                // rel = dst - base; rel <= size && len <= size - rel
                dstm(f);
                f.instruction(&I::I32Const(base as i32));
                f.instruction(&I::I32Sub);
                f.instruction(&I::LocalTee(l.rel));
                f.instruction(&I::I32Const(size as i32));
                f.instruction(&I::I32LeU);
                f.instruction(&I::LocalGet(l.len));
                f.instruction(&I::I32Const(size as i32));
                f.instruction(&I::LocalGet(l.rel));
                f.instruction(&I::I32Sub);
                f.instruction(&I::I32LeU);
                f.instruction(&I::I32And);
                if matches!(offset, Offset::DeriveChecked(_)) {
                    // so == file.start + rel
                    f.instruction(&I::LocalGet(l.so));
                    f.instruction(&I::I32Const(file.start as i32));
                    f.instruction(&I::LocalGet(l.rel));
                    f.instruction(&I::I32Add);
                    f.instruction(&I::I32Eq);
                    f.instruction(&I::I32And);
                }
            }
        }
        f.instruction(&I::If(BlockType::Empty));
        f.instruction(&I::I32Const(1));
        f.instruction(&I::LocalSet(l.ok));
        f.instruction(&I::End);
    }
    f.instruction(&I::LocalGet(l.ok));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::If(BlockType::Empty));
    fault(f, r, rule, binding_cause::BAD_DESTINATION, l.dst);
    f.instruction(&I::End);
}
