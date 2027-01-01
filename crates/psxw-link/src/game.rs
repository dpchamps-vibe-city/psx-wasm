//! The game-mode link (plans/M02): every container's C and generated code
//! into the guest module that `wasm-merge` joins with `runtime.wasm`.
//!
//! - Each guest function's entry is chosen by its tier: an adapter thunk
//!   (`psx.adapter(id, …)`), the C function's o32 wrapper, or its
//!   translation.
//! - Function pointers are MIPS addresses; the dispatch table maps each
//!   address to its entry. Where overlays share an address, the entry is a
//!   stub that compares the code resident in RAM with each candidate's
//!   original words (D7). A reference in a proven closed flow is instead a
//!   handle into the private native table ([`crate::native`], D74).
//! - C calls C directly when the signatures agree; every other edge goes
//!   through o32 adapters.
//! - Every loop header spends the safepoint budget.

use crate::layout::{Layout, Rodata};
use crate::link::{Input, Linked};
use crate::marshal;
use crate::mods::{Impl, Layer, ModSpec, PatchValue};
use crate::object::{FuncType, NameClass, SymbolKind, WasmObject, classify_name};
use crate::rewrite::{self, Lowered, Resolver};
use anyhow::{Context as _, Result, bail, ensure};
use psxw_abi::{TABLE_LEN, WINDOW_MASK, guest, psx, table_index};
use psxw_inputs::AddressMap;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use wasm_encoder::{
    BlockType, Catch, CodeSection, ConstExpr, CustomSection, DataSection, ElementSection, Elements, EntityType,
    ExportKind, ExportSection, Function, FunctionSection, GlobalSection, GlobalType, ImportSection, Instruction as I,
    MemArg, MemorySection, MemoryType, Module, NameMap, NameSection, RefType, TableSection, TableType, TagKind,
    TagSection, TagType, TypeSection, ValType,
};
use wasmparser::ValType as V;

/// How a guest function is implemented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Decompiled C: function `func` (defined index) of input `input`.
    C { input: usize, func: u32 },
    /// Translated: `psxw_t_*` function `func` of generated input `input`.
    Lift { input: usize, func: u32 },
    /// Runtime adapter number `id`.
    Adapter(u32),
}

#[derive(Debug, Clone)]
pub struct GameSpec {
    /// Every guest function: (container, address) → tier.
    pub tiers: BTreeMap<(String, u32), Tier>,
    /// Loop iterations between safepoints.
    pub budget: u32,
    /// Trap on guest accesses to the I/O window.
    pub debug_io: bool,
    /// Functions of device libraries (D40): their I/O-window accesses go
    /// to the runtime's devices (`psx.io_access`).
    pub device_funcs: BTreeSet<(String, u32)>,
    pub main: String,
    /// Initial guest memory pages (the runtime grows it).
    pub min_pages: u64,
    /// The guest window's wasm address: psxw-abi `WINDOW_BASE`, or
    /// `DEBUG_WINDOW_BASE` in a debug build (`min_pages` must reach past
    /// its end).
    pub window_base: u32,
    /// Carry the inputs' DWARF into the module, through the guest passes
    /// ([`crate::dwarf`]).
    pub debug_info: bool,
    /// Functions whose entry calls `psx.probe(addr)`.
    pub probes: Vec<(String, u32)>,
    /// Mods (plans/M11): their inputs, hook chains and data patches.
    pub mods: Option<ModSpec>,
    /// A moddable base (plans/M11 phase 2): each of these functions'
    /// entries checks its hook slot (its index here), which mods loaded at
    /// run time fill.
    pub slots: Option<Vec<(String, u32)>>,
    /// The game switches threads (D57): the build instruments the module
    /// with Asyncify, which exports the control functions; otherwise the
    /// link exports stubs.
    pub threads: bool,
    /// Explicit binding (plans/dispatch-binding A): covered addresses are
    /// looked up in bindings that declared operations publish. `None`: the
    /// legacy dispatch for every address.
    pub binding: Option<crate::binding::Binding>,
    /// Lifted functions' argument registers that can carry a native handle
    /// (plans/dispatch-binding B), by (container, address) and register.
    pub lifted_params: BTreeMap<(String, u32), BTreeMap<u8, crate::native::LiftedParam>>,
}

/// A moddable base's tables, by index.
pub mod tables {
    pub const DISPATCH: u32 = 0;
    /// Hook slots, then the next links mods' layers call (funcref; grows).
    pub const CHAIN: u32 = 1;
    /// Each slot's function entry, hooks included, in its own type: what a
    /// mod's call to a game function goes through.
    pub const ENTRIES: u32 = 2;
    /// Each slot's function without hooks: the bottom of its chain.
    pub const RAW: u32 = 3;
    /// Mods' `psxmod_init` and `psxmod_loaded`, called in load order.
    pub const ON_INIT: u32 = 4;
    pub const ON_LOADED: u32 = 5;
    /// Room for this many mods' init and loaded functions.
    pub const MAX_MODS: u32 = 256;
}

/// A moddable base's exports (plans/M11 phase 2).
pub mod exports {
    pub const DISPATCH: &str = "psxmod_dispatch";
    pub const CHAIN: &str = "psxmod_chain";
    pub const ENTRIES: &str = "psxmod_entries";
    pub const RAW: &str = "psxmod_raw";
    pub const ON_INIT: &str = "psxmod_on_init";
    pub const ON_LOADED: &str = "psxmod_on_loaded";
    /// Mutable i32 globals: how many entries of the two tables are used.
    pub const N_INIT: &str = "psxmod_n_init";
    pub const N_LOADED: &str = "psxmod_n_loaded";
    /// The custom section listing the slots, one line each:
    /// `<container> <address> c <params>-><results>` or `... o32`.
    pub const SLOTS_SECTION: &str = "psxmod.slots";
    /// Each slot's tier, a line each in the slots' order: `c`, `lift` or
    /// `adapter` (script mods, plans/M12).
    pub const TIERS_SECTION: &str = "psxmod.tiers";
    /// Versioned JSON metadata describing explicit placements for overlay
    /// residency and data patches (M5, replaces `psxmod.resident`).
    pub const BINDINGS_SECTION: &str = "psxmod.bindings";
    /// Legacy two-word residency section, rejected by M5+ hosts.
    pub const LEGACY_RESIDENT_SECTION: &str = "psxmod.resident";
    /// Exported query `(placement, start_off, len) -> load_instance` (0 if
    /// not fully published for that placement).
    pub const BINDING_INSTANCE: &str = "psxmod_binding_instance";
}

/// The `psx.*` imports, in import order, with their signatures.
/// The guest's one exception tag, `() -> ()`: ReturnFromException.
const RFE_TAG: u32 = 0;

pub(crate) fn psx_imports() -> Vec<(&'static str, Vec<V>, Vec<V>)> {
    let i = V::I32;
    vec![
        (psx::SAFEPOINT, vec![], vec![]),
        (psx::UNTRANSLATED, vec![i], vec![V::I64]),
        (psx::BIOS, vec![i; 6], vec![V::I64]),
        (psx::SYSCALL, vec![i; 4], vec![i]),
        (psx::BREAK, vec![i], vec![]),
        (psx::OVERFLOW, vec![i], vec![]),
        (psx::BAD_JUMP, vec![i, i], vec![]),
        (psx::KERNEL_CALL, vec![i; 5], vec![V::I64]),
        (psx::COP0_READ, vec![i], vec![i]),
        (psx::COP0_WRITE, vec![i, i], vec![]),
        (psx::RFE, vec![], vec![]),
        (psx::GTE_MFC2, vec![i], vec![i]),
        (psx::GTE_CFC2, vec![i], vec![i]),
        (psx::GTE_MTC2, vec![i, i], vec![]),
        (psx::GTE_CTC2, vec![i, i], vec![]),
        (psx::GTE_EXEC, vec![i], vec![]),
        (psx::IO_ACCESS, vec![i, i], vec![]),
        (psx::IO_TRAP, vec![i, i], vec![]),
        (psx::ADAPTER, vec![i; 6], vec![V::I64]),
        (psx::PROBE, vec![i], vec![]),
        (psx::RETURN_FROM_EXCEPTION, vec![], vec![]),
        (psx::MOD_LOG, vec![i, i], vec![]),
        (psx::BINDING_FAULT, vec![i; 3], vec![]),
    ]
}

/// C names of the runtime services, and the `psx` import each lowers to.
pub(crate) fn service(name: &str) -> Option<&'static str> {
    Some(match name {
        "psxw_bios" => psx::BIOS,
        "psxw_syscall" => psx::SYSCALL,
        "__psxw_break" => psx::BREAK,
        "psxw_trap_overflow" => psx::OVERFLOW,
        "psxw_bad_jump" => psx::BAD_JUMP,
        "psxw_kernel_call" => psx::KERNEL_CALL,
        "psxw_cop0_read" => psx::COP0_READ,
        "psxw_cop0_write" => psx::COP0_WRITE,
        "psxw_rfe" => psx::RFE,
        "psx_gte_mfc2" => psx::GTE_MFC2,
        "psx_gte_cfc2" => psx::GTE_CFC2,
        "psx_gte_mtc2" => psx::GTE_MTC2,
        "psx_gte_ctc2" => psx::GTE_CTC2,
        "psx_gte_exec" => psx::GTE_EXEC,
        _ => return None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Synth {
    /// C call through o32 to the entry `target` (function index).
    ToO32 { input: usize, name: String, sig: FuncType, target: u32 },
    /// C call through o32 to a covered slot via shared `BoundDispatch`.
    ToO32Bound { input: usize, name: String, sig: FuncType, dense: u32, addr: u32 },
    /// o32 wrapper around a C function.
    O32Wrap { input: usize, func: u32 },
    /// Runtime adapter `id` in place of the function at guest address
    /// `addr` (D61: the adapter reads its object's relocated operands there).
    AdapterThunk { id: u32, addr: u32 },
    /// A saved BIOS table entry, calling the original native function.
    BiosThunk(u32),
    /// A saved native kernel verifier or handler.
    KernelThunk(u32),
    /// `(off) -> dense` (or `-1`): binary search over covered slot offsets.
    FindSlot,
    /// Shared `(a0..a3, dense, addr) -> i64` explicit-binding slot dispatcher.
    BoundDispatch,
    /// A covered address: through its current binding.
    Bound(u32),
    /// A covered address with a caller-scoped mod hook for `caller`.
    BoundFrom { addr: u32, caller: (String, u32) },
    /// `(placement, start_off, len) -> load_instance`: provenance query for mods.
    BindingInstance,
    /// An instrumented operation around function index `inner`, the
    /// implementation of (container, addr).
    Operation { container: String, addr: u32, inner: u32 },
    /// `(p, rs, re) -> i32`: whether placement `p`'s intervals cover `[rs, re)`.
    IntervalsCover,
    /// `(p, start, end) -> ()`: unbind candidates of `p` overlapping `[start, end)`.
    UnbindPlacement,
    /// `(start, end) -> ()`: remove non-wrapping `[start, end)` from intervals.
    InvalidateSpan,
    /// `(offset, len) -> ()`: unbind implementations depending on an invalidated range.
    Invalidate,
    /// `(p, start, end, inst) -> ()`: publish non-wrapping `[start, end)` of `p`.
    PublishSpan,
    /// `(p, offset, len) -> ()`: publish a range of placement `p`.
    PublishAny,
    /// `(addr, len, lba, sec_off) -> ()`: native/disc write publication.
    NativeWrite,
    /// `(addr, width) -> ()`: selective guest store invalidation check.
    StoreCheck,
    /// `(off) -> i32`: index of interval covering `off`, or `-1`.
    FindInterval,
    /// `(start, end) -> i32`: 1 iff `[start, end)` is covered by known intervals.
    IntervalsAnyCover,
    /// `(pc, placement) -> i32`: 1 iff `placement` currently owns `pc`.
    BindingOwns,
    /// `(idx, val) -> ()`: store word `idx` of continuation handoff state.
    ContPut,
    /// `(idx, a, b, c, d) -> ()`: store 4 words of continuation handoff state.
    ContPut4,
    /// `(idx) -> i32`: load word `idx` of continuation handoff state.
    ContGet,
    /// `(pc) -> i64`: compiled-handle lifted continuation trampoline.
    ContTrampoline,
    /// `(addr, a0..a3) -> i64`: mixed-range continuation entry / unbound trap.
    ContEntry,
    /// `(state_ptr) -> ()`: declared C continuation slot dispatcher.
    CContinuation(usize),
    /// A `c_marker` site authored C calls: rule `rule`'s effect.
    Marker(usize),
    /// C `call_indirect` with a signature (the MIPS address trails).
    ICall(FuncType),
    /// The same through the native table (a native handle trails).
    NCall(FuncType),
    /// Lifted code's `psxw_call_native(handle, a0..a3)`: through the native
    /// table.
    NativeIndirect,
    /// [`Synth::ToO32`] that sets the representation word `rep` (bit k: a
    /// native handle in argument register k) just before calling `target`,
    /// a lifted translation that reads it on entry.
    ToO32Rep { input: usize, name: String, sig: FuncType, target: u32, rep: u32 },
    /// `psxw_call_indirect(addr, a0..a3)` and `guest_invoke`.
    Indirect,
    /// `(addr) -> table_index`: canonicalize a guest callable pointer per
    /// Contract 5 and verify its dispatch slot is populated, else trap via
    /// `psx.untranslated(addr)`.
    CheckCallable,
    /// `guest_invoke_irq`: `Indirect` catching ReturnFromException.
    InvokeIrq,
    /// `psxw_return_from_exception`: tell the runtime, then throw.
    Throw,
    Support(String, FuncType),
    Division(&'static str, crate::link::Division),
    InlineCopy,
    SpGet,
    SpSet,
    GpGet,
    GpSet,
    /// `guest.guest_window`: the window's wasm address.
    Window,
    /// `guest.guest_budget_reset()`: the safepoint budget starts over.
    BudgetReset,
    /// `guest.guest_budget_get()` and `guest_budget_set(v)`: the safepoint
    /// budget left, read and written (D63).
    BudgetGet,
    BudgetSet,
    /// Asyncify's control function `name` for a guest that never switches
    /// threads (D57): the state is always normal, and the rest trap.
    AsyncifyStub(&'static str),
    /// o32 wrapper around the C-typed function index `callee` (signature
    /// `sig`), with the prototype facts of `name` in input `input`.
    O32WrapOf { callee: u32, sig: FuncType, input: usize, name: String },
    /// A C-typed hook layer with the hooked function's signature `sig`
    /// (prototype facts of `name` in `input`): befores, `core` (a patch or
    /// the next link), afters; each with whether it takes no arguments.
    CLayer { befores: Vec<(u32, bool)>, core: u32, afters: Vec<(u32, bool)>, sig: FuncType, input: usize, name: String },
    /// An o32 hook layer; each after takes the result first when `returns`.
    O32Layer { befores: Vec<u32>, core: u32, afters: Vec<u32>, returns: bool },
    /// A mod's C function entered from an o32 chain; `hook`: a wrapping
    /// patch's id.
    ModWrap { input: usize, func: u32, hook: Option<i32> },
    /// A mod's `after` entered from an o32 layer.
    ModAfter { input: usize, func: u32, result: bool },
    /// A mod's call to the next link of an o32 chain (its `original`).
    Transparent { input: usize, name: String, sig: FuncType, next: u32, id: i32 },
    /// `guest.psxmod_init`: data patches to the executable.
    ModInit,
    /// `guest.psxmod_loaded(addr, len)`: data patches to overlays.
    ModLoaded,
    /// A moddable base's C-typed slot entry: the hook in slot `slot`, else
    /// the function `callee`.
    SlotC { slot: u32, callee: u32, sig: FuncType },
    /// The same for an o32 function.
    SlotO32 { slot: u32, raw: u32 },
}

/// A hooked function's entries.
#[derive(Debug, Clone)]
struct Head {
    /// The C-typed entry and its signature (a C function's chain).
    c: Option<(u32, FuncType)>,
    /// The o32 entry.
    o32: u32,
}

/// What a mod's `original` name calls.
#[derive(Debug, Clone)]
enum Bound {
    /// The next link of a C-typed chain.
    C(u32, FuncType),
    /// The next link of an o32 chain, inside the wrapping patch `id`.
    O32 { next: u32, id: i32 },
}

/// A chain's link while it is built.
#[derive(Debug, Clone, Copy)]
enum Link {
    C(u32),
    O32(u32),
}

struct Ctx<'a> {
    map: &'a AddressMap,
    inputs: &'a [Input],
    view: Vec<(&'a str, &'a WasmObject)>,
    layout: Layout,
    spec: &'a GameSpec,
    types: Vec<FuncType>,
    type_ix: HashMap<FuncType, u32>,
    imports: HashMap<&'static str, u32>,
    nimports: u32,
    guest: HashMap<(usize, u32), u32>,
    guest_order: Vec<(usize, u32)>,
    synth: Vec<Synth>,
    synth_ix: HashMap<Synth, u32>,
    sp: u32,
    gp: u32,
    budget: u32,
    /// GCC's static chain between lifted functions (psxw_rt.h).
    chain: u32,
    o32_ty: u32,
    /// (input, function) of every device-library function.
    device: HashSet<(usize, u32)>,
    /// C→C calls routed through o32 because clang's C-level kinds differ.
    abi_mismatches: BTreeSet<String>,
    /// Generated calls to addresses no container defines (reported together).
    unresolved: BTreeSet<String>,
    /// Per input, the mod it belongs to (index into `ModSpec::mods`).
    mod_of: Vec<Option<usize>>,
    /// The mod stack pointer and the o32 hook frame (`$sp` at a wrapping
    /// patch's entry, and its id); globals that exist only with mods.
    mod_sp: u32,
    hook_sp: u32,
    hook_id: u32,
    /// The first of the overlay data patches' pending flags (globals).
    pending: u32,
    /// Synthetic MIPS addresses of mod functions: (input, local function).
    synthetic: BTreeMap<(usize, u32), u32>,
    /// Hooked functions' entries: (container, address, from-caller).
    heads: HashMap<(String, u32, Option<(String, u32)>), Head>,
    /// Mods' `original` names: (mod, name).
    bindings: HashMap<(usize, String), Bound>,
    /// Each game function's (container, address), for `from` scopes.
    caller_of: HashMap<(usize, u32), (String, u32)>,
    /// A moddable base's hook-count globals (init, loaded).
    moddable: Option<(u32, u32)>,
    /// Static + initial provenance data for the binding engine.
    binding_data: Option<crate::binding::EngineData>,
    /// Link-local funcref table holding every binding candidate's entry
    /// followed by lifted continuation functions.
    cand_table: Option<u32>,
    /// Compiled `psxw_c_*` continuation function index by `(container, addr)`.
    cont_funcs: HashMap<(String, u32), u32>,
    /// Functions `ref.func` names (declared for the table updates).
    declared: BTreeSet<u32>,
    /// Each guest function's own body index, before any wrapper takes its
    /// place in `guest`.
    body: HashMap<(usize, u32), u32>,
    /// Code references by how they bind ([`crate::Linked::references`]).
    references: BTreeMap<&'static str, usize>,
    /// Native references (plans/dispatch-binding B) and the native table's
    /// index, after the module's other tables.
    native: crate::native::Plan,
    native_table: u32,
    /// The representation word's global (`psxw_rep_take`).
    rep: u32,
    /// Monotonic binding epoch global: incremented on every provenance
    /// interval change so active lifted frames detect replacement in O(1).
    epoch: u32,
    cont_ty: u32,
}

impl Ctx<'_> {
    fn intern(&mut self, t: &FuncType) -> u32 {
        if let Some(&i) = self.type_ix.get(t) {
            return i;
        }
        let i = self.types.len() as u32;
        self.types.push(t.clone());
        self.type_ix.insert(t.clone(), i);
        i
    }

    fn synth(&mut self, s: Synth) -> u32 {
        if let Some(&i) = self.synth_ix.get(&s) {
            return i;
        }
        let i = self.nimports + self.guest_order.len() as u32 + self.synth.len() as u32;
        self.synth.push(s.clone());
        self.synth_ix.insert(s, i);
        i
    }

    fn import(&self, name: &str) -> u32 {
        self.imports[name]
    }

    /// A covered address: a changing slot (plans/dispatch-binding A).
    fn covered(&self, addr: u32) -> bool {
        self.spec.binding.as_ref().is_some_and(|b| b.covers(addr))
    }

    /// Count a call or transfer to `addr` (in `container`, when the caller
    /// locates it) by how it binds.
    fn reference(&mut self, container: Option<&str>, addr: u32) {
        let main = container == Some(self.spec.main.as_str());
        let class = if self.covered(addr) {
            "slot"
        } else if main {
            "fixed"
        } else {
            // An uncovered overlay's entry: no residency check at all.
            "legacy-unique"
        };
        *self.references.entry(class).or_default() += 1;
    }

    /// Whether `name`, called from `container`, is a function a binding
    /// rule instruments or one at a changing slot: a call to it must stay
    /// a call. The build's own test ([`crate::binding::Boundaries`]).
    fn keeps_call(&self, container: &str, name: &str) -> bool {
        self.spec.binding.as_ref().is_some_and(|b| b.boundaries.keeps(self.map, container, name))
    }

    fn lookup_reference(&mut self) {
        *self.references.entry("lookup").or_default() += 1;
    }

    /// The o32 entry of the function at (container, addr): its hook chain
    /// when it has one.
    fn entry(&mut self, container: &str, addr: u32) -> Option<u32> {
        if self.covered(addr) {
            return Some(self.synth(Synth::Bound(addr)));
        }
        if let Some(h) = self.heads.get(&(container.to_string(), addr, None)) {
            return Some(h.o32);
        }
        self.entry_raw(container, addr)
    }

    /// The function's own o32 entry, without hooks or overlay dispatch.
    fn entry_raw(&mut self, container: &str, addr: u32) -> Option<u32> {
        if psxw_abi::BIOS_STAND_INS.contains(&addr) && addr & 3 == 0 {
            return Some(self.synth(Synth::BiosThunk(addr)));
        }
        if psxw_abi::KERNEL_STAND_INS.contains(&addr) && addr & 3 == 0 {
            return Some(self.synth(Synth::KernelThunk(addr)));
        }
        let tier = *self.spec.tiers.get(&(container.to_string(), addr))?;
        Some(match tier {
            Tier::Lift { input, func } => self.guest[&(input, func)],
            Tier::C { input, func } => self.synth(Synth::O32Wrap { input, func }),
            Tier::Adapter(id) => self.synth(Synth::AdapterThunk { id, addr }),
        })
    }

    /// A hooked function's entries as seen from a caller.
    fn head(&self, container: &str, addr: u32, caller: Option<&(String, u32)>) -> Option<&Head> {
        caller
            .and_then(|k| self.heads.get(&(container.to_string(), addr, Some(k.clone()))))
            .or_else(|| self.heads.get(&(container.to_string(), addr, None)))
    }

    /// [`Ctx::entry`] for a call from `caller`, whose `from`-scoped hooks
    /// apply.
    fn entry_from(&mut self, container: &str, addr: u32, caller: Option<&(String, u32)>) -> Option<u32> {
        if self.covered(addr) {
            if let Some(caller) = caller {
                let has_scoped = self
                    .spec
                    .binding
                    .as_ref()
                    .and_then(|b| b.candidates(addr))
                    .is_some_and(|cs| cs.iter().any(|c| self.heads.contains_key(&(c.container.clone(), c.addr, Some(caller.clone())))));
                if has_scoped {
                    return Some(self.synth(Synth::BoundFrom { addr, caller: caller.clone() }));
                }
            }
            return Some(self.synth(Synth::Bound(addr)));
        }
        match self.head(container, addr, caller) {
            Some(h) => Some(h.o32),
            None => self.entry_raw(container, addr),
        }
    }

    /// A function mod `m` defines that symbol `symbol` of input `input`
    /// names: the input's own definition, else a global one in another of
    /// the mod's objects. (input, local function).
    fn mod_function(&self, m: usize, input: usize, symbol: u32) -> Option<(usize, u32)> {
        let inp = &self.inputs[input];
        let s = &inp.obj.symbols[symbol as usize];
        if s.kind != SymbolKind::Function {
            return None;
        }
        if s.defined {
            let local = s.index? - inp.obj.num_imported_funcs();
            return Some((input, local));
        }
        let spec = self.spec.mods.as_ref()?;
        for &j in &spec.mods[m].inputs {
            let o = &self.inputs[j].obj;
            if let Some(t) = o.symbols.iter().find(|t| t.kind == SymbolKind::Function && t.defined && !t.local && t.name == s.name) {
                return Some((j, t.index? - o.num_imported_funcs()));
            }
        }
        None
    }

    /// The synthetic MIPS address of a mod function a symbol names.
    fn mod_func_addr(&self, m: usize, input: usize, symbol: u32) -> Option<u32> {
        let k = self.mod_function(m, input, symbol)?;
        self.synthetic.get(&k).copied()
    }

    /// A declaration's mod function: (input, local function).
    fn impl_func(&self, imp: &Impl) -> Result<(usize, u32)> {
        let o = &self.inputs[imp.input].obj;
        let s = o
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Function && s.defined && s.name == imp.function)
            .with_context(|| format!("{} defines no function {}", self.inputs[imp.input].label, imp.function))?;
        let index = s.index.context("function symbol without index")?;
        Ok((imp.input, index - o.num_imported_funcs()))
    }

    fn func_sig(&self, input: usize, func: u32) -> FuncType {
        let o = &self.inputs[input].obj;
        o.types[o.funcs[func as usize].ty as usize].clone()
    }

    /// What a call through the dispatch table to `addr` reaches: a
    /// stand-in, a changing slot's binding, an overlay stub (an address
    /// more than one container defines), else its one function's generic
    /// entry. A call into an overlay slot from outside it, and a lifted
    /// pointer call whose target is known (`psxw_p_`), bind this way.
    fn dynamic_entry(&mut self, addr: u32) -> Option<u32> {
        if psxw_abi::BIOS_STAND_INS.contains(&addr) && addr & 3 == 0 {
            return Some(self.synth(Synth::BiosThunk(addr)));
        }
        if psxw_abi::KERNEL_STAND_INS.contains(&addr) && addr & 3 == 0 {
            return Some(self.synth(Synth::KernelThunk(addr)));
        }
        if self.covered(addr) {
            return Some(self.synth(Synth::Bound(addr)));
        }
        let c = self.spec.tiers.keys().find(|(_, a)| *a == addr).map(|(c, _)| c.clone())?;
        self.entry(&c, addr)
    }

    /// Container whose code holds `addr`, as seen from `from`.
    fn home(&self, from: &str, addr: u32) -> Option<Option<String>> {
        self.map.home(from, addr)
    }
}

/// The callee a generated call symbol names: `psxw_f_[<container>_]<addr>`
/// (that container's function; main's without one) or `psxw_d_<addr>`
/// (`None`: resolved at run time).
pub fn parse_generated(name: &str, main: &str) -> Option<(Option<String>, u32)> {
    if let Some(rest) = name.strip_prefix("psxw_d_") {
        return u32::from_str_radix(rest, 16).ok().map(|a| (None, a));
    }
    let rest = name.strip_prefix("psxw_f_")?;
    let (container, hex) = match rest.rsplit_once('_') {
        Some((c, h)) => (c.to_string(), h),
        None => (main.to_string(), rest),
    };
    u32::from_str_radix(hex, 16).ok().map(|a| (Some(container), a))
}

/// A devirtualized pointer call's callee, `psxw_p_[<container>_]<addr>`
/// (main's without a container): bound as the dispatch table binds a
/// guest pointer to the address ([`Ctx::dynamic_entry`]).
pub fn parse_pointer(name: &str, main: &str) -> Option<(String, u32)> {
    let rest = name.strip_prefix("psxw_p_")?;
    let (container, hex) = match rest.rsplit_once('_') {
        Some((c, h)) => (c.to_string(), h),
        None => (main.to_string(), rest),
    };
    u32::from_str_radix(hex, 16).ok().map(|a| (container, a))
}

struct R<'c, 'a> {
    ctx: &'c mut Ctx<'a>,
    input: usize,
    /// The function being rewritten (index into the input's functions).
    func: u32,
}

impl Resolver for R<'_, '_> {
    fn call(&mut self, symbol: u32, sig: &FuncType, last_const: Option<i32>) -> Result<Lowered> {
        let inputs = self.ctx.inputs;
        let inp = &inputs[self.input];
        let s = &inp.obj.symbols[symbol as usize];
        let name = s.name.clone();
        let container = inp.container.clone();
        match name.as_str() {
            "psxw_sp_get" => return Ok(Lowered::Instrs(vec![I::GlobalGet(self.ctx.sp)])),
            "psxw_sp_set" => return Ok(Lowered::Instrs(vec![I::GlobalSet(self.ctx.sp)])),
            "psxw_gp_get" => return Ok(Lowered::Instrs(vec![I::GlobalGet(self.ctx.gp)])),
            "psxw_gp_set" => return Ok(Lowered::Instrs(vec![I::GlobalSet(self.ctx.gp)])),
            "psxw_chain_get" => return Ok(Lowered::Instrs(vec![I::GlobalGet(self.ctx.chain)])),
            "psxw_chain_set" => return Ok(Lowered::Instrs(vec![I::GlobalSet(self.ctx.chain)])),
            "psxw_call_indirect" => {
                self.ctx.lookup_reference();
                return Ok(Lowered::Call(self.ctx.synth(Synth::Indirect)));
            }
            // The representation word, cleared as it is read.
            "psxw_rep_take" if inp.generated => {
                return Ok(Lowered::Instrs(vec![I::GlobalGet(self.ctx.rep), I::I32Const(0), I::GlobalSet(self.ctx.rep)]));
            }
            "psxw_call_native" if inp.generated => {
                *self.ctx.references.entry("native-call").or_default() += 1;
                return Ok(Lowered::Call(self.ctx.synth(Synth::NativeIndirect)));
            }
            "psxw_store_check" if inp.generated => {
                if self.ctx.spec.binding.as_ref().and_then(|b| b.covered_bounds).is_some() {
                    return Ok(Lowered::Call(self.ctx.synth(Synth::StoreCheck)));
                }
                return Ok(Lowered::Instrs(vec![I::Drop, I::Drop]));
            }
            "psxw_binding_epoch" if inp.generated => {
                if self.ctx.binding_data.as_ref().is_some_and(|bd| bd.placement_of.contains_key(&container)) {
                    return Ok(Lowered::Instrs(vec![I::GlobalGet(self.ctx.epoch)]));
                }
                return Ok(Lowered::Instrs(vec![I::I32Const(0)]));
            }
            "psxw_binding_owns" if inp.generated => {
                if let Some(p) = self.ctx.binding_data.as_ref().and_then(|bd| bd.placement_of.get(&container).copied()) {
                    let owns = self.ctx.synth(Synth::BindingOwns);
                    return Ok(Lowered::Instrs(vec![I::I32Const(p as i32), I::Call(owns)]));
                }
                return Ok(Lowered::Instrs(vec![I::Drop, I::I32Const(1)]));
            }
            "psxw_cont_put" if inp.generated => {
                if self.ctx.binding_data.as_ref().is_some_and(|bd| bd.placement_of.contains_key(&container)) {
                    return Ok(Lowered::Call(self.ctx.synth(Synth::ContPut)));
                }
                return Ok(Lowered::Instrs(vec![I::Drop, I::Drop]));
            }
            "psxw_cont_put4" if inp.generated => {
                if self.ctx.binding_data.as_ref().is_some_and(|bd| bd.placement_of.contains_key(&container)) {
                    return Ok(Lowered::Call(self.ctx.synth(Synth::ContPut4)));
                }
                return Ok(Lowered::Instrs(vec![I::Drop, I::Drop, I::Drop, I::Drop, I::Drop]));
            }
            "psxw_cont_get" if inp.generated => {
                if self.ctx.binding_data.as_ref().is_some_and(|bd| bd.placement_of.contains_key(&container)) {
                    return Ok(Lowered::Call(self.ctx.synth(Synth::ContGet)));
                }
                return Ok(Lowered::Instrs(vec![I::Drop, I::I32Const(0)]));
            }
            "psxw_cont_trampoline" if inp.generated => {
                if self.ctx.binding_data.as_ref().is_some_and(|bd| bd.placement_of.contains_key(&container)) {
                    return Ok(Lowered::Call(self.ctx.synth(Synth::ContTrampoline)));
                }
                return Ok(Lowered::Instrs(vec![I::Drop, I::I64Const(0)]));
            }
            "psxw_return_from_exception" => return Ok(Lowered::Call(self.ctx.synth(Synth::Throw))),
            _ => {}
        }
        if let Some(imp) = service(&name) {
            return Ok(Lowered::Call(self.ctx.import(imp)));
        }
        if let Some(slot_name) = name.strip_prefix(psxw_inputs::dispatch::CONTINUE_PREFIX).filter(|_| !s.defined) {
            let idx = self
                .ctx
                .spec
                .binding
                .as_ref()
                .and_then(|b| b.c_continuations.iter().position(|c| c.slot == slot_name))
                .with_context(|| {
                    format!(
                        "binding.missing_c_continuation: {} calls {name}, which no [[dispatch.c_continuations]] declares",
                        inp.label
                    )
                })?;
            ensure!(
                sig.params == [V::I32] && sig.results.is_empty(),
                "binding.c_state_mismatch: {} calls {name} as {sig:?}; include psxw_binding.h for its declaration",
                inp.label
            );
            return Ok(Lowered::Call(self.ctx.synth(Synth::CContinuation(idx))));
        }
        if let Some(m) = name.strip_prefix(psxw_inputs::dispatch::SITE_PREFIX).filter(|_| !s.defined) {
            let rule = self.ctx.spec.binding.as_ref().and_then(|b| b.markers.get(m).copied());
            let rule = rule.with_context(|| format!("binding.invalid_fact: {} calls {name}, which no rule declares as its c_marker", inp.label))?;
            ensure!(
                sig.params == [V::I32; 5] && sig.results.is_empty(),
                "binding.invalid_fact: {} calls {name} as {sig:?}; include psxw_binding.h for its declaration",
                inp.label
            );
            return Ok(Lowered::Call(self.ctx.synth(Synth::Marker(rule))));
        }
        // A guest function a binding rule instruments, or one at a
        // changing slot, is called, never lowered to an intrinsic: its
        // events must happen, and its binding decides what runs.
        let lower = !self.ctx.keeps_call(&container, &name);
        if lower && ["abs", "labs", "fabs"].contains(&name.as_str()) && !s.defined {
            return Ok(Lowered::Call(self.ctx.synth(Synth::Support(name, sig.clone()))));
        }
        if lower && name == "memcpy" && last_const.is_some() && inp.gcc.is_some_and(|g| g.builtin_memcpy) && !s.defined {
            return Ok(Lowered::Call(self.ctx.synth(Synth::InlineCopy)));
        }
        if let Some(op) = crate::link::division_intrinsic(&name) {
            return Ok(crate::link::lower_division(self, op));
        }
        if let Some(m) = self.ctx.mod_of[self.input] {
            if let Some(l) = self.mod_call(m, symbol, sig)? {
                return Ok(l);
            }
        }
        let caller = self.ctx.caller_of.get(&(self.input, self.func)).cloned();
        if let Some((c, addr)) = parse_pointer(&name, &self.ctx.spec.main) {
            self.ctx.reference(Some(&c), addr);
            // What a guest pointer to the address reaches through the
            // dispatch table: a stand-in, a changing slot's binding, an
            // overlay stub, else the generic entry (never a caller's
            // scoped hook). The lifter devirtualizes only an address in
            // one container's text.
            if self.ctx.covered(addr) {
                if let Some(dense) = self.ctx.binding_data.as_ref().and_then(|bd| bd.slot_dense.get(&crate::binding::slot(addr)).copied()) {
                    let bd = self.ctx.synth(Synth::BoundDispatch);
                    return Ok(Lowered::Instrs(vec![I::I32Const(dense as i32), I::I32Const(addr as i32), I::Call(bd)]));
                }
            }
            return match self.ctx.dynamic_entry(addr) {
                Some(f) => Ok(Lowered::Call(f)),
                None => {
                    self.ctx.unresolved.insert(format!("{}: {name}", inp.label));
                    Ok(Lowered::Instrs(vec![
                        I::Drop,
                        I::Drop,
                        I::Drop,
                        I::Drop,
                        I::I32Const(addr as i32),
                        I::Call(self.ctx.import(psx::UNTRANSLATED)),
                    ]))
                }
            };
        }
        if let Some((c, addr)) = parse_generated(&name, &self.ctx.spec.main) {
            self.ctx.reference(c.as_deref(), addr);
            if self.ctx.covered(addr) {
                let has_scoped = c.is_some()
                    && caller.as_ref().is_some_and(|caller| {
                        self.ctx
                            .spec
                            .binding
                            .as_ref()
                            .and_then(|b| b.candidates(addr))
                            .is_some_and(|cs| cs.iter().any(|cand| self.ctx.heads.contains_key(&(cand.container.clone(), cand.addr, Some(caller.clone())))))
                    });
                if !has_scoped {
                    if let Some(dense) = self.ctx.binding_data.as_ref().and_then(|bd| bd.slot_dense.get(&crate::binding::slot(addr)).copied()) {
                        let bd = self.ctx.synth(Synth::BoundDispatch);
                        return Ok(Lowered::Instrs(vec![I::I32Const(dense as i32), I::I32Const(addr as i32), I::Call(bd)]));
                    }
                }
            }
            let e = match c {
                Some(c) => self.ctx.entry_from(&c, addr, caller.as_ref()),
                None => self.ctx.dynamic_entry(addr),
            };
            return match e {
                Some(f) => Ok(Lowered::Call(f)),
                None => {
                    // Listed after the link with every other such call.
                    self.ctx.unresolved.insert(format!("{}: {name}", inp.label));
                    Ok(Lowered::Instrs(vec![
                        I::Drop,
                        I::Drop,
                        I::Drop,
                        I::Drop,
                        I::I32Const(addr as i32),
                        I::Call(self.ctx.import(psx::UNTRANSLATED)),
                    ]))
                }
            };
        }
        // Helpers defined in the same object with no guest address.
        let callee = match classify_name(&name) {
            NameClass::Guest(n) => n.to_string(),
            NameClass::SignatureThunk { target } => target.to_string(),
            NameClass::MainWrapper => bail!("call to clang's main wrapper {name}"),
        };
        if let Some(local) = crate::native::local_helper(self.ctx.map, inp, symbol) {
            if let Some(&i) = self.ctx.guest.get(&(self.input, local)) {
                return Ok(Lowered::Call(i));
            }
        }
        let resolved = self.ctx.map.resolve(&container, &callee);
        let addr = resolved.with_context(|| format!("function {callee} has no address"))?.addr;
        let home = self.ctx.home(&container, addr).with_context(|| format!("{callee} at {addr:#x} is not code"))?;
        self.ctx.reference(home.as_deref(), addr);
        // C→C with matching signatures: a plain call. Matching means clang's
        // C-level kinds as well as the wasm types: a struct by value and a
        // scalar are both i32 in wasm (a pointer to a copy; the value) but
        // the same o32 word on the PS1, so a decomp can declare a function
        // either way and still match. Such a call goes through o32.
        let mismatch = |ctx: &Ctx, c: &str| -> Option<String> {
            let Some(Tier::C { input, func }) = ctx.spec.tiers.get(&(c.to_string(), addr)) else { return None };
            let o = &ctx.inputs[*input].obj;
            let def = o.func_symbol(func + o.num_imported_funcs())?;
            let NameClass::Guest(n) = classify_name(&def.name) else { return None };
            let declared = ctx.inputs[self.input].protos.get(&callee)?;
            let defined = ctx.inputs[*input].protos.get(n)?;
            abi_differs(declared, defined).then(|| {
                format!(
                    "{} calls {callee} as {:?} -> {:?}; {} defines {:?} -> {:?}",
                    ctx.inputs[self.input].label,
                    declared.params,
                    declared.ret,
                    ctx.inputs[*input].label,
                    defined.params,
                    defined.ret
                )
            })
        };
        let direct = |ctx: &Ctx, c: &str| -> Option<u32> {
            match ctx.spec.tiers.get(&(c.to_string(), addr))? {
                Tier::C { input, func } => {
                    let o = &ctx.inputs[*input].obj;
                    (o.types[o.funcs[*func as usize].ty as usize] == *sig && !ctx.covered(addr))
                        .then(|| ctx.guest[&(*input, *func)])
                }
                _ => None,
            }
        };
        // A hooked function: its chain's C entry when the signatures agree,
        // else its o32 entry. (A covered slot goes through its binding.)
        let covered = self.ctx.covered(addr);
        if let Some(c) = home.as_ref().filter(|_| !covered) {
            if let Some(h) = self.ctx.head(c, addr, caller.as_ref()).cloned() {
                if let Some((ci, csig)) = &h.c {
                    match mismatch(self.ctx, c) {
                        None if csig == sig => return Ok(Lowered::Call(*ci)),
                        Some(m) => {
                            self.ctx.abi_mismatches.insert(m);
                        }
                        None => {}
                    }
                }
                let target = h.o32;
                return Ok(Lowered::Call(self.ctx.synth(Synth::ToO32 { input: self.input, name: callee, sig: sig.clone(), target })));
            }
        }
        if covered {
            let has_scoped = caller.as_ref().is_some_and(|caller| {
                self.ctx
                    .spec
                    .binding
                    .as_ref()
                    .and_then(|b| b.candidates(addr))
                    .is_some_and(|cs| cs.iter().any(|cand| self.ctx.heads.contains_key(&(cand.container.clone(), cand.addr, Some(caller.clone())))))
            });
            if !has_scoped {
                if let Some(dense) = self.ctx.binding_data.as_ref().and_then(|bd| bd.slot_dense.get(&crate::binding::slot(addr)).copied()) {
                    return Ok(Lowered::Call(self.ctx.synth(Synth::ToO32Bound {
                        input: self.input,
                        name: callee,
                        sig: sig.clone(),
                        dense,
                        addr,
                    })));
                }
            }
        }
        let target = match &home {
            Some(c) => {
                let differs = mismatch(self.ctx, c);
                match (differs, direct(self.ctx, c)) {
                    (None, Some(i)) => return Ok(Lowered::Call(i)),
                    (Some(m), Some(_)) => {
                        self.ctx.abi_mismatches.insert(m);
                    }
                    _ => {}
                }
                self.ctx.entry_from(c, addr, caller.as_ref())
            }
            None if covered => self.ctx.entry_from(&container, addr, caller.as_ref()),
            None => self.ctx.dynamic_entry(addr),
        }
        .with_context(|| format!("{callee} ({addr:#010x}) has no implementation"))?;
        Ok(Lowered::Call(self.ctx.synth(Synth::ToO32 { input: self.input, name: callee, sig: sig.clone(), target })))
    }

    fn call_indirect(&mut self, sig: &FuncType) -> Result<u32> {
        self.ctx.lookup_reference();
        Ok(self.ctx.synth(Synth::ICall(sig.clone())))
    }

    fn call_at(&mut self, symbol: u32, sig: &FuncType, last_const: Option<i32>, site: u32) -> Result<Lowered> {
        let Some(&(target, rep)) = self.ctx.native.transports.get(&(self.input, site)) else {
            return self.call(symbol, sig, last_const);
        };
        let s = &self.ctx.inputs[self.input].obj.symbols[symbol as usize];
        let NameClass::Guest(name) = classify_name(&s.name) else { bail!("a native transport call to {}", s.name) };
        *self.ctx.references.entry("native-transport").or_default() += 1;
        let name = name.to_string();
        Ok(Lowered::Call(self.ctx.synth(Synth::ToO32Rep { input: self.input, name, sig: sig.clone(), target, rep })))
    }

    fn call_indirect_at(&mut self, sig: &FuncType, site: u32) -> Result<u32> {
        if !self.ctx.native.calls.contains(&(self.input, site)) {
            return self.call_indirect(sig);
        }
        *self.ctx.references.entry("native-call").or_default() += 1;
        Ok(self.ctx.synth(Synth::NCall(sig.clone())))
    }

    fn func_ref(&mut self, symbol: u32, site: u32) -> Result<u32> {
        if let Some(&h) = self.ctx.native.code.get(&(self.input, site)) {
            *self.ctx.references.entry("native").or_default() += 1;
            return Ok(h);
        }
        self.func_addr(symbol).map_err(|e| match self.ctx.native.retained.get(&(self.input, site)) {
            Some(why) => e.context(format!("its reference flow keeps the guest representation ({why})")),
            None => e,
        })
    }

    fn global(&mut self, symbol: u32) -> Result<u32> {
        let inputs = self.ctx.inputs;
        let s = &inputs[self.input].obj.symbols[symbol as usize];
        match s.name.as_str() {
            "__stack_pointer" if self.ctx.mod_of[self.input].is_some() => Ok(self.ctx.mod_sp),
            "__stack_pointer" => Ok(self.ctx.sp),
            other => bail!("guest code uses global {other}"),
        }
    }

    fn data_addr(&mut self, symbol: u32) -> Result<u32> {
        self.ctx.layout.data_addr(&self.ctx.view, self.ctx.map, self.input, symbol)
    }

    fn func_addr(&mut self, symbol: u32) -> Result<u32> {
        // A function's address taken: a guest address, looked up when called.
        self.ctx.lookup_reference();
        let inputs = self.ctx.inputs;
        if let Some(m) = self.ctx.mod_of[self.input] {
            if let Some(a) = self.ctx.mod_func_addr(m, self.input, symbol) {
                return Ok(a);
            }
        }
        let s = &inputs[self.input].obj.symbols[symbol as usize];
        let name = match classify_name(&s.name) {
            NameClass::Guest(n) | NameClass::SignatureThunk { target: n } => n,
            NameClass::MainWrapper => bail!("address of clang's main wrapper"),
        };
        self.ctx
            .map
            .resolve(&self.ctx.inputs[self.input].container, name)
            .map(|r| r.addr)
            .with_context(|| format!("function pointer to {name}, which has no address"))
    }

    fn type_index(&mut self, ty: u32) -> u32 {
        let t = self.ctx.inputs[self.input].obj.types[ty as usize].clone();
        self.ctx.intern(&t)
    }

    fn window_base(&self) -> u32 {
        self.ctx.spec.window_base
    }

    fn dirty_map(&self) -> Option<u32> {
        None
    }

    fn mark_range(&mut self) -> u32 {
        unreachable!("no dirty map in game mode")
    }

    fn division(&mut self, op: &'static str) -> Option<u32> {
        let d = self.ctx.inputs[self.input].gcc?.division;
        Some(self.ctx.synth(Synth::Division(op, d)))
    }

    fn prologue(&mut self, func_symbol: Option<&str>) -> Result<Vec<I<'static>>> {
        let inputs = self.ctx.inputs;
        let inp = &inputs[self.input];
        let mut out = Vec::new();
        if self.ctx.mod_of[self.input].is_some() {
            return Ok(out);
        }
        // A watched function: by its guest name (C) or its translation's.
        let addr = func_symbol.and_then(|n| match n.strip_prefix("psxw_t_") {
            Some(rest) => u32::from_str_radix(rest.rsplit('_').next()?, 16).ok(),
            None => match classify_name(n) {
                NameClass::Guest(g) if !inp.generated => self.ctx.map.resolve(&inp.container, g).map(|r| r.addr),
                _ => None,
            },
        });
        if let Some(a) = addr {
            if self.ctx.spec.probes.iter().any(|(c, pa)| *c == inp.container && *pa == a) {
                out.push(I::I32Const(a as i32));
                out.push(I::Call(self.ctx.import(psx::PROBE)));
            }
        }
        let is_main = func_symbol.is_some_and(|n| classify_name(n) == NameClass::Guest("main"));
        if !(is_main && inp.gcc.is_some_and(|g| g.main_calls_main)) {
            return Ok(out);
        }
        let container = inp.container.clone();
        let Some(r) = self.ctx.map.resolve(&container, "__main") else { return Ok(out) };
        let target = self.ctx.entry(&container, r.addr).context("__main has no implementation")?;
        let sig = FuncType { params: vec![], results: vec![] };
        let stub = self.ctx.synth(Synth::ToO32 { input: self.input, name: "__main".into(), sig, target });
        out.push(I::Call(stub));
        Ok(out)
    }

    fn loop_entry(&mut self) -> Vec<I<'static>> {
        // A mod's loops don't move the game's virtual time.
        if self.ctx.mod_of[self.input].is_some() {
            return Vec::new();
        }
        let (b, n) = (self.ctx.budget, self.ctx.spec.budget as i32);
        vec![
            I::GlobalGet(b),
            I::I32Const(1),
            I::I32Sub,
            I::GlobalSet(b),
            I::GlobalGet(b),
            I::I32Eqz,
            I::If(BlockType::Empty),
            I::I32Const(n),
            I::GlobalSet(b),
            I::Call(self.ctx.import(psx::SAFEPOINT)),
            I::End,
        ]
    }

    fn io_check(&mut self) -> Option<u32> {
        if self.ctx.device.contains(&(self.input, self.func)) {
            Some(self.ctx.import(psx::IO_ACCESS))
        } else {
            self.ctx.spec.debug_io.then(|| self.ctx.import(psx::IO_TRAP))
        }
    }
}

impl R<'_, '_> {
    /// A call from mod code that the mod itself answers: `psxmod_log`, an
    /// `original` name, or a function the mod defines (in this object, then
    /// in its others). `None`: a game function, resolved as the game's
    /// calls are.
    fn mod_call(&mut self, m: usize, symbol: u32, sig: &FuncType) -> Result<Option<Lowered>> {
        let inputs = self.ctx.inputs;
        let inp = &inputs[self.input];
        let s = &inp.obj.symbols[symbol as usize];
        let name = s.name.clone();
        if name == "psxmod_log" && !s.defined {
            return Ok(Some(Lowered::Call(self.ctx.import(psx::MOD_LOG))));
        }
        if let Some(b) = self.ctx.bindings.get(&(m, name.clone())).cloned() {
            return Ok(Some(match b {
                Bound::C(f, t) => {
                    ensure!(t == *sig, "{}: {name} is called as {sig:?}, but the function it wraps is {t:?}", inp.label);
                    Lowered::Call(f)
                }
                Bound::O32 { next, id } => {
                    Lowered::Call(self.ctx.synth(Synth::Transparent { input: self.input, name, sig: sig.clone(), next, id }))
                }
            }));
        }
        let Some((j, f)) = self.ctx.mod_function(m, self.input, symbol) else { return Ok(None) };
        let o = &inputs[j].obj;
        let t = &o.types[o.funcs[f as usize].ty as usize];
        ensure!(t == sig, "{}: {name} is called as {sig:?} but defined as {t:?} in {}", inp.label, inputs[j].label);
        Ok(Some(Lowered::Call(self.ctx.guest[&(j, f)])))
    }
}

/// Whether a call through `declared` reaches `defined` differently in wasm
/// than on the PS1, where both are the same o32 call: a struct passed by
/// value (or returned through a hidden pointer) on one side only, or
/// variadic on one side only. Narrow integers pass alike, and an
/// unprototyped declaration (`f()`) says nothing about the parameters.
pub fn abi_differs(declared: &psxw_cc::protos::Proto, defined: &psxw_cc::protos::Proto) -> bool {
    use psxw_cc::protos::Kind;
    let unprototyped = declared.params.is_empty() && declared.variadic;
    if unprototyped {
        return false;
    }
    let aggregate = |k: &Kind| matches!(k, Kind::ByVal { .. } | Kind::Sret { .. });
    let n = declared.params.len().max(defined.params.len());
    let params = (0..n).any(|i| {
        let (a, b) = (declared.params.get(i), defined.params.get(i));
        (a.is_some_and(aggregate) || b.is_some_and(aggregate)) && a != b
    });
    params || declared.variadic != defined.variadic
}

pub(crate) fn o32() -> FuncType {
    FuncType { params: vec![V::I32; 4], results: vec![V::I64] }
}

/// Emit a Wasm `block (result i32)` that resolves guest address in local `a`
/// to its canonical dispatch-table index (`psxw_abi::callable_index`), or `-1`
/// if invalid. Uses scratch local `tmp`.
pub(crate) fn emit_callable_index_block(f: &mut Function, a: u32, tmp: u32) {
    f.instruction(&I::Block(BlockType::Result(ValType::I32)));
    // Null or misaligned -> -1.
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(3));
    f.instruction(&I::I32And);
    f.instruction(&I::I32Or);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::I32Const(-1));
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    // RAM: KUSEG (0x0000_0000), KSEG0 (0x8000_0000), KSEG1 (0xA000_0000).
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(0xFFE0_0000u32 as i32));
    f.instruction(&I::I32And);
    f.instruction(&I::LocalTee(tmp));
    f.instruction(&I::I32Eqz);
    f.instruction(&I::LocalGet(tmp));
    f.instruction(&I::I32Const(0x8000_0000u32 as i32));
    f.instruction(&I::I32Eq);
    f.instruction(&I::I32Or);
    f.instruction(&I::LocalGet(tmp));
    f.instruction(&I::I32Const(0xA000_0000u32 as i32));
    f.instruction(&I::I32Eq);
    f.instruction(&I::I32Or);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(0x001F_FFFC));
    f.instruction(&I::I32And);
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    // Registered synthetic mod code (SYNTHETIC_CODE).
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(psxw_abi::SYNTHETIC_CODE.start as i32));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalTee(tmp));
    f.instruction(&I::I32Const((psxw_abi::SYNTHETIC_CODE.end - psxw_abi::SYNTHETIC_CODE.start) as i32));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(tmp));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::I32Const(psxw_abi::SYNTHETIC_TABLE_BASE as i32));
    f.instruction(&I::I32Add);
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    // Native BIOS stand-ins (BIOS_STAND_INS).
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(psxw_abi::BIOS_STAND_INS.start as i32));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalTee(tmp));
    f.instruction(&I::I32Const((psxw_abi::BIOS_STAND_INS.end - psxw_abi::BIOS_STAND_INS.start) as i32));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(tmp));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::I32Const(psxw_abi::BIOS_TABLE_BASE as i32));
    f.instruction(&I::I32Add);
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    // Native kernel stand-ins (KERNEL_STAND_INS).
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(psxw_abi::KERNEL_STAND_INS.start as i32));
    f.instruction(&I::I32Sub);
    f.instruction(&I::LocalTee(tmp));
    f.instruction(&I::I32Const((psxw_abi::KERNEL_STAND_INS.end - psxw_abi::KERNEL_STAND_INS.start) as i32));
    f.instruction(&I::I32LtU);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(tmp));
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::I32Const(psxw_abi::KERNEL_TABLE_BASE as i32));
    f.instruction(&I::I32Add);
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    // Scratchpad text (0x1F80_0000 / 0x9F80_0000 / 0xBF80_0000).
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(0xFFFF_FC00u32 as i32));
    f.instruction(&I::I32And);
    f.instruction(&I::LocalTee(tmp));
    f.instruction(&I::I32Const(0x1F80_0000));
    f.instruction(&I::I32Eq);
    f.instruction(&I::LocalGet(tmp));
    f.instruction(&I::I32Const(0x9F80_0000u32 as i32));
    f.instruction(&I::I32Eq);
    f.instruction(&I::I32Or);
    f.instruction(&I::LocalGet(tmp));
    f.instruction(&I::I32Const(0xBF80_0000u32 as i32));
    f.instruction(&I::I32Eq);
    f.instruction(&I::I32Or);
    f.instruction(&I::If(BlockType::Empty));
    f.instruction(&I::LocalGet(a));
    f.instruction(&I::I32Const(0x0000_03FC));
    f.instruction(&I::I32And);
    f.instruction(&I::I32Const(2));
    f.instruction(&I::I32ShrU);
    f.instruction(&I::I32Const(psxw_abi::SCRATCHPAD_TABLE_BASE as i32));
    f.instruction(&I::I32Add);
    f.instruction(&I::Br(1));
    f.instruction(&I::End);
    f.instruction(&I::I32Const(-1));
    f.instruction(&I::End);
}

fn body(ctx: &mut Ctx, s: &Synth) -> Result<(FuncType, Function, String)> {
    let sp = ctx.sp;
    let window = ctx.spec.window_base;
    Ok(match s.clone() {
        Synth::ToO32 { input, name, sig, target } => {
            let proto = ctx.inputs[input].protos.get(&name);
            let (kinds, variadic) = marshal::param_kinds(&sig, proto);
            let calls = proto.map_or(&[][..], |p| &p.va_calls);
            let (words, _) = marshal::call_words(&kinds, variadic, calls)
                .with_context(|| format!("{}: variadic calls to {name}", ctx.inputs[input].label))?;
            let f = marshal::c_to_o32(&sig, &words, sp, window, &|_| {}, &|_, _| {}, &|f| {
                f.instruction(&I::Call(target));
            });
            (sig, f, format!("o32_call:{name}"))
        }
        Synth::ToO32Bound { input, name, sig, dense, addr } => {
            let proto = ctx.inputs[input].protos.get(&name);
            let (kinds, variadic) = marshal::param_kinds(&sig, proto);
            let calls = proto.map_or(&[][..], |p| &p.va_calls);
            let (words, _) = marshal::call_words(&kinds, variadic, calls)
                .with_context(|| format!("{}: variadic calls to {name}", ctx.inputs[input].label))?;
            let bd = ctx.synth(Synth::BoundDispatch);
            let f = marshal::c_to_o32(&sig, &words, sp, window, &|_| {}, &|_, _| {}, &|f| {
                f.instruction(&I::I32Const(dense as i32));
                f.instruction(&I::I32Const(addr as i32));
                f.instruction(&I::Call(bd));
            });
            (sig, f, format!("o32_call:{name}"))
        }
        Synth::O32Wrap { input, func } => {
            let obj = &ctx.inputs[input].obj;
            let sig = obj.types[obj.funcs[func as usize].ty as usize].clone();
            let name = obj.func_symbol(func + obj.num_imported_funcs()).map_or_else(String::new, |s| s.name.clone());
            let guest_name = match classify_name(&name) {
                NameClass::Guest(n) => n.to_string(),
                _ => name.clone(),
            };
            let proto = ctx.inputs[input].protos.get(&guest_name);
            let callee = ctx.guest[&(input, func)];
            (o32(), marshal::o32_to_c(&sig, proto, callee, sp, window), format!("o32:{guest_name}"))
        }
        Synth::BiosThunk(addr) => {
            let mut f = Function::new([]);
            if addr == psxw_abi::BIOS_RETURN_FROM_EXCEPTION {
                f.instruction(&I::Call(ctx.import(psx::RETURN_FROM_EXCEPTION)));
                f.instruction(&I::Throw(RFE_TAG));
            } else {
                f.instruction(&I::I32Const(addr as i32));
                f.instruction(&I::I32Const(0));
                for l in 0..4 {
                    f.instruction(&I::LocalGet(l));
                }
                f.instruction(&I::Call(ctx.import(psx::BIOS)));
            }
            f.instruction(&I::End);
            (o32(), f, format!("bios@{addr:08X}"))
        }
        Synth::KernelThunk(addr) => {
            let mut f = Function::new([]);
            f.instruction(&I::I32Const(addr as i32));
            for l in 0..4 {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::Call(ctx.import(psx::KERNEL_CALL)));
            f.instruction(&I::End);
            (o32(), f, format!("kernel@{addr:08X}"))
        }
        Synth::AdapterThunk { id, addr } => {
            let mut f = Function::new([]);
            f.instruction(&I::I32Const(id as i32));
            f.instruction(&I::I32Const(addr as i32));
            for l in 0..4 {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::Call(ctx.import(psx::ADAPTER)));
            f.instruction(&I::End);
            (o32(), f, format!("adapter#{id}@{addr:08X}"))
        }
        Synth::FindSlot => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32], results: vec![V::I32] }, crate::binding::find_slot(&refs), "binding_find_slot".into())
        }
        Synth::BoundDispatch => {
            let cont_entry = ctx.synth(Synth::ContEntry);
            let refs = binding_refs(ctx);
            (
                FuncType { params: vec![V::I32; 6], results: vec![V::I64] },
                crate::binding::bound_dispatch(&refs, cont_entry),
                "binding_dispatch".into(),
            )
        }
        Synth::Bound(addr) => {
            let bound_dispatch = ctx.synth(Synth::BoundDispatch);
            let cont_entry = ctx.synth(Synth::ContEntry);
            let refs = binding_refs(ctx);
            (o32(), crate::binding::lookup(&refs, addr, bound_dispatch, cont_entry), format!("binding:{addr:08X}"))
        }
        Synth::BoundFrom { addr, caller } => {
            let cont_entry = ctx.synth(Synth::ContEntry);
            let mut scoped = Vec::new();
            if let Some(bd) = &ctx.binding_data {
                for (k, (c, a)) in bd.cand_entries.iter().enumerate() {
                    if crate::binding::slot(*a) == crate::binding::slot(addr) {
                        if let Some(h) = ctx.heads.get(&(c.clone(), *a, Some(caller.clone()))) {
                            scoped.push((k as u32 + 1, h.o32));
                        }
                    }
                }
            }
            let refs = binding_refs(ctx);
            (
                o32(),
                crate::binding::lookup_from(&refs, addr, &scoped, cont_entry),
                format!("binding:{addr:08X}:from:{}:{:08X}", caller.0, caller.1),
            )
        }
        Synth::BindingInstance => {
            if ctx.spec.binding.is_some() {
                let refs = binding_refs(ctx);
                (
                    FuncType { params: vec![V::I32; 3], results: vec![V::I32] },
                    crate::binding::binding_instance(&refs),
                    exports::BINDING_INSTANCE.into(),
                )
            } else {
                let mut f = Function::new([]);
                f.instruction(&I::I32Const(0));
                f.instruction(&I::End);
                (FuncType { params: vec![V::I32; 3], results: vec![V::I32] }, f, exports::BINDING_INSTANCE.into())
            }
        }
        Synth::FindInterval => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32], results: vec![V::I32] }, crate::binding::find_interval(&refs), "binding_find_interval".into())
        }
        Synth::IntervalsAnyCover => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 2], results: vec![V::I32] }, crate::binding::intervals_any_cover(&refs), "binding_any_cover".into())
        }
        Synth::BindingOwns => {
            let find_iv = ctx.synth(Synth::FindInterval);
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 2], results: vec![V::I32] }, crate::binding::binding_owns(&refs, find_iv), "binding_owns".into())
        }
        Synth::ContPut => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 2], results: vec![] }, crate::binding::cont_put(&refs), "cont_put".into())
        }
        Synth::ContPut4 => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 5], results: vec![] }, crate::binding::cont_put4(&refs), "cont_put4".into())
        }
        Synth::ContGet => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32], results: vec![V::I32] }, crate::binding::cont_get(&refs), "cont_get".into())
        }
        Synth::ContTrampoline => {
            let find_iv = ctx.synth(Synth::FindInterval);
            let indirect = ctx.synth(Synth::Indirect);
            let bios = ctx.import(psx::BIOS);
            let kernel = ctx.import(psx::KERNEL_CALL);
            let syscall = ctx.import(psx::SYSCALL);
            let rfe = ctx.import(psx::RETURN_FROM_EXCEPTION);
            let refs = binding_refs(ctx);
            (
                FuncType { params: vec![V::I32], results: vec![V::I64] },
                crate::binding::cont_trampoline(&refs, find_iv, indirect, bios, kernel, syscall, rfe, RFE_TAG),
                "cont_trampoline".into(),
            )
        }
        Synth::ContEntry => {
            let find_iv = ctx.synth(Synth::FindInterval);
            let any_cover = ctx.synth(Synth::IntervalsAnyCover);
            let trampoline = ctx.synth(Synth::ContTrampoline);
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 5], results: vec![V::I64] }, crate::binding::cont_entry(&refs, find_iv, any_cover, trampoline), "cont_entry".into())
        }
        Synth::CContinuation(idx) => {
            let find_iv = ctx.synth(Synth::FindInterval);
            let slot = ctx.spec.binding.as_ref().expect("binding").c_continuations[idx].clone();
            let mut handlers = Vec::new();
            for (p, container, func_name) in &slot.handlers {
                let func_idx = ctx
                    .inputs
                    .iter()
                    .enumerate()
                    .filter(|(_, inp)| !inp.generated && inp.container == *container)
                    .find_map(|(i, inp)| {
                        inp.obj
                            .symbols
                            .iter()
                            .find(|s| s.kind == SymbolKind::Function && s.defined && s.name == *func_name)
                            .and_then(|s| s.index)
                            .and_then(|si| ctx.guest.get(&(i, si - inp.obj.num_imported_funcs())).copied())
                    })
                    .with_context(|| {
                        format!(
                            "binding.missing_c_continuation: slot `{}` handler `{container}:{func_name}` not linked",
                            slot.slot
                        )
                    })?;
                handlers.push((*p, func_idx));
            }
            let refs = binding_refs(ctx);
            (
                FuncType { params: vec![V::I32], results: vec![] },
                crate::binding::c_continuation(&refs, slot.anchor, find_iv, &handlers),
                format!("c_continuation:{}", slot.slot),
            )
        }
        Synth::IntervalsCover => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 3], results: vec![V::I32] }, crate::binding::intervals_cover(&refs), "binding_intervals_cover".into())
        }
        Synth::UnbindPlacement => {
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 3], results: vec![] }, crate::binding::unbind_placement(&refs), "binding_unbind_placement".into())
        }
        Synth::InvalidateSpan => {
            let unbind = ctx.synth(Synth::UnbindPlacement);
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 2], results: vec![] }, crate::binding::invalidate_span(&refs, unbind), "binding_invalidate_span".into())
        }
        Synth::Invalidate => {
            let inv_span = ctx.synth(Synth::InvalidateSpan);
            (FuncType { params: vec![V::I32; 2], results: vec![] }, crate::binding::invalidate(inv_span), "binding_invalidate".into())
        }
        Synth::PublishSpan => {
            let inv_span = ctx.synth(Synth::InvalidateSpan);
            let cover = ctx.synth(Synth::IntervalsCover);
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 4], results: vec![] }, crate::binding::publish_span(&refs, inv_span, cover), "binding_publish_span".into())
        }
        Synth::PublishAny => {
            let pub_span = ctx.synth(Synth::PublishSpan);
            let refs = binding_refs(ctx);
            (FuncType { params: vec![V::I32; 3], results: vec![] }, crate::binding::publish_any(&refs, pub_span), "binding_publish".into())
        }
        Synth::NativeWrite => {
            if ctx.spec.binding.is_some() {
                let invalidate = ctx.synth(Synth::Invalidate);
                let publish_any = ctx.synth(Synth::PublishAny);
                let refs = binding_refs(ctx);
                (FuncType { params: vec![V::I32; 4], results: vec![] }, crate::binding::native_write(&refs, invalidate, publish_any), "psxw_native_write".into())
            } else {
                let mut f = Function::new([]);
                f.instruction(&I::End);
                (FuncType { params: vec![V::I32; 4], results: vec![] }, f, "psxw_native_write".into())
            }
        }
        Synth::StoreCheck => {
            let mut f = Function::new([(1, ValType::I32)]);
            if let Some((min, len)) = ctx.spec.binding.as_ref().and_then(|b| b.covered_bounds) {
                let invalidate = ctx.synth(Synth::Invalidate);
                f.instruction(&I::LocalGet(0));
                f.instruction(&I::I32Const(WINDOW_MASK as i32));
                f.instruction(&I::I32And);
                f.instruction(&I::LocalTee(2));
                f.instruction(&I::I32Const(min as i32));
                f.instruction(&I::I32Sub);
                f.instruction(&I::I32Const(len as i32));
                f.instruction(&I::I32LtU);
                f.instruction(&I::If(BlockType::Empty));
                f.instruction(&I::LocalGet(2));
                f.instruction(&I::LocalGet(1));
                f.instruction(&I::Call(invalidate));
                f.instruction(&I::End);
            }
            f.instruction(&I::End);
            (FuncType { params: vec![V::I32; 2], results: vec![] }, f, "binding_store_check".into())
        }
        Synth::Marker(rule) => {
            let invalidate = ctx.synth(Synth::Invalidate);
            let publish_any = ctx.synth(Synth::PublishAny);
            let refs = binding_refs(ctx);
            let f = crate::binding::marker(&refs, rule, publish_any, invalidate);
            (FuncType { params: vec![V::I32; 5], results: vec![] }, f, format!("binding_site:{}", ctx.spec.binding.as_ref().unwrap().rules[rule].id))
        }
        Synth::Operation { container, addr, inner } => {
            let b = ctx.spec.binding.as_ref().context("an operation without a binding plan")?;
            let rules = b.operations.get(&(container.clone(), addr)).cloned().unwrap_or_default();
            let what = format!("{container} {addr:#010x}");
            let (sig, shape) = match ctx.spec.tiers.get(&(container.clone(), addr)) {
                Some(Tier::Lift { .. }) => (o32(), crate::binding::Shape::O32),
                Some(&Tier::C { input, func }) => {
                    // The words and v0 its o32 wrapper uses: rules read the
                    // original's o32 values whoever calls it.
                    let sig = ctx.func_sig(input, func);
                    let name = guest_name(ctx, input, func);
                    let s = marshal::c_shape(&sig, ctx.inputs[input].protos.get(&name));
                    let words = s.words[..s.proven as usize].to_vec();
                    (sig.clone(), crate::binding::Shape::C { params: sig.params.len() as u32, words, v0: s.v0 })
                }
                _ => bail!("binding.unimplemented_rule: {what} is an adapter; operations at native boundaries are milestone C"),
            };
            let invalidate = ctx.synth(Synth::Invalidate);
            let publish_any = ctx.synth(Synth::PublishAny);
            let results: Vec<ValType> = sig.results.iter().map(|&t| marshal::val(t)).collect();
            let refs = binding_refs(ctx);
            let f = crate::binding::operation(&refs, &what, &shape, &results, inner, &rules, ctx.sp, publish_any, invalidate)?;
            (sig, f, format!("operation:{container}:{addr:08X}"))
        }
        Synth::ICall(sig) => {
            let (kinds, _) = marshal::param_kinds(&sig, None);
            let (words, _) = marshal::words(&kinds, false);
            let mut helper = sig.clone();
            helper.params.push(V::I32);
            let target = sig.params.len() as u32;
            let indirect = ctx.synth(Synth::Indirect);
            let f = marshal::c_to_o32(&helper, &words, sp, window, &|f| {
                // Push target addr ahead of a0..a3 so Synth::Indirect(addr, a0..a3) consumes all five.
                f.instruction(&I::LocalGet(target));
            }, &|_, _| {}, &|f| {
                f.instruction(&I::Call(indirect));
            });
            (helper, f, "icall".into())
        }
        Synth::NativeIndirect => {
            // (handle, a0..a3) -> i64, the o32 arguments as lifted code
            // passes them; a handle outside the table is rejected first.
            let (fault, o32_ty, table) = (ctx.import(psx::BINDING_FAULT), ctx.o32_ty, ctx.native_table);
            let n = ctx.native.handles.len() as i32;
            let mut f = Function::new([]);
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::I32Const(1));
            f.instruction(&I::I32Sub);
            f.instruction(&I::I32Const(n));
            f.instruction(&I::I32GeU);
            f.instruction(&I::If(BlockType::Empty));
            f.instruction(&I::I32Const(0));
            f.instruction(&I::I32Const(psxw_abi::binding_cause::NATIVE_HANDLE as i32));
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::Call(fault));
            f.instruction(&I::Unreachable);
            f.instruction(&I::End);
            if n == 0 {
                f.instruction(&I::Unreachable);
            } else {
                for l in 1..5 {
                    f.instruction(&I::LocalGet(l));
                }
                f.instruction(&I::LocalGet(0));
                f.instruction(&I::CallIndirect { type_index: o32_ty, table_index: table });
            }
            f.instruction(&I::End);
            (FuncType { params: vec![V::I32; 5], results: vec![V::I64] }, f, "native_call_lifted".into())
        }
        Synth::ToO32Rep { input, name, sig, target, rep } => {
            let proto = ctx.inputs[input].protos.get(&name);
            let (kinds, variadic) = marshal::param_kinds(&sig, proto);
            let calls = proto.map_or(&[][..], |p| &p.va_calls);
            let (words, _) = marshal::call_words(&kinds, variadic, calls)
                .with_context(|| format!("{}: variadic calls to {name}", ctx.inputs[input].label))?;
            let g = ctx.rep;
            // Set right before the call: nothing runs between it and the
            // translation's entry, which takes it.
            let f = marshal::c_to_o32(&sig, &words, sp, window, &|_| {}, &|f, _| {
                f.instruction(&I::I32Const(rep as i32));
                f.instruction(&I::GlobalSet(g));
            }, &|f| {
                f.instruction(&I::Call(target));
            });
            (sig, f, format!("o32_call_native:{name}"))
        }
        Synth::NCall(sig) => {
            let (kinds, _) = marshal::param_kinds(&sig, None);
            let (words, _) = marshal::words(&kinds, false);
            let mut helper = sig.clone();
            helper.params.push(V::I32);
            let target = sig.params.len() as u32;
            let (fault, o32_ty, table) = (ctx.import(psx::BINDING_FAULT), ctx.o32_ty, ctx.native_table);
            let n = ctx.native.handles.len() as i32;
            // A handle outside 1..=n is rejected before the target runs.
            let check = |f: &mut Function| {
                f.instruction(&I::LocalGet(target));
                f.instruction(&I::I32Const(1));
                f.instruction(&I::I32Sub);
                f.instruction(&I::I32Const(n));
                f.instruction(&I::I32GeU);
                f.instruction(&I::If(BlockType::Empty));
                f.instruction(&I::I32Const(0));
                f.instruction(&I::I32Const(psxw_abi::binding_cause::NATIVE_HANDLE as i32));
                f.instruction(&I::LocalGet(target));
                f.instruction(&I::Call(fault));
                f.instruction(&I::Unreachable);
                f.instruction(&I::End);
            };
            let f = marshal::c_to_o32(&helper, &words, sp, window, &check, &|_, _| {}, &|f| {
                f.instruction(&I::LocalGet(target));
                f.instruction(&I::CallIndirect { type_index: o32_ty, table_index: table });
            });
            (helper, f, "native_call".into())
        }
        Synth::CheckCallable => {
            // local 0: addr; local 1: scratch / resolved index.
            // Returns canonical table index >= 0 if valid (Contract 5), else -1.
            let mut f = Function::new([(1, ValType::I32)]);
            emit_callable_index_block(&mut f, 0, 1);
            f.instruction(&I::End);
            (FuncType { params: vec![V::I32], results: vec![V::I32] }, f, "check_callable".into())
        }
        Synth::Indirect => {
            let check = ctx.synth(Synth::CheckCallable);
            let untranslated = ctx.import(psx::UNTRANSLATED);
            let use_slot_lookup =
                ctx.spec.slots.is_none() && ctx.binding_data.as_ref().is_some_and(|bd| bd.n_slots > 0);
            let find_slot = use_slot_lookup.then(|| ctx.synth(Synth::FindSlot));
            let bound_dispatch = use_slot_lookup.then(|| ctx.synth(Synth::BoundDispatch));
            // params: 0=addr, 1..4=a0..a3; locals: 5=idx, 6=dense
            let mut f = Function::new([(2, ValType::I32)]);
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::Call(check));
            f.instruction(&I::LocalTee(5));
            f.instruction(&I::I32Const(0));
            f.instruction(&I::I32LtS);
            f.instruction(&I::If(BlockType::Empty));
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::Call(untranslated));
            f.instruction(&I::Return);
            f.instruction(&I::End);
            if let (Some(find_slot), Some(bound_dispatch)) = (find_slot, bound_dispatch) {
                f.instruction(&I::LocalGet(5));
                f.instruction(&I::I32Const(psxw_abi::SYNTHETIC_TABLE_BASE as i32));
                f.instruction(&I::I32LtU);
                f.instruction(&I::If(BlockType::Empty));
                f.instruction(&I::LocalGet(5));
                f.instruction(&I::I32Const(2));
                f.instruction(&I::I32Shl);
                f.instruction(&I::Call(find_slot));
                f.instruction(&I::LocalTee(6));
                f.instruction(&I::I32Const(0));
                f.instruction(&I::I32GeS);
                f.instruction(&I::If(BlockType::Empty));
                for l in 1..5 {
                    f.instruction(&I::LocalGet(l));
                }
                f.instruction(&I::LocalGet(6));
                f.instruction(&I::LocalGet(0));
                f.instruction(&I::Call(bound_dispatch));
                f.instruction(&I::Return);
                f.instruction(&I::End);
                f.instruction(&I::End);
            }
            f.instruction(&I::LocalGet(5));
            f.instruction(&I::TableGet(0));
            f.instruction(&I::RefIsNull);
            f.instruction(&I::If(BlockType::Empty));
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::Call(untranslated));
            f.instruction(&I::Return);
            f.instruction(&I::End);
            for l in 1..5 {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::LocalGet(5));
            f.instruction(&I::CallIndirect { type_index: ctx.o32_ty, table_index: 0 });
            f.instruction(&I::End);
            (FuncType { params: vec![V::I32; 5], results: vec![V::I64] }, f, "call_indirect".into())
        }
        Synth::InvokeIrq => {
            // Locals 5 and 6: $sp and $gp at the call, restored when a
            // ReturnFromException unwinds (it returns to the interrupted
            // context, as the BIOS restores the saved registers). With
            // mods, 7..9: the mod stack and the hook frame, likewise.
            let mod_globals = if ctx.spec.mods.is_some() { vec![ctx.mod_sp, ctx.hook_sp, ctx.hook_id] } else { vec![] };
            let mut f = Function::new([(2 + mod_globals.len() as u32, ValType::I32)]);
            f.instruction(&I::GlobalGet(ctx.sp));
            f.instruction(&I::LocalSet(5));
            f.instruction(&I::GlobalGet(ctx.gp));
            f.instruction(&I::LocalSet(6));
            for (k, &g) in mod_globals.iter().enumerate() {
                f.instruction(&I::GlobalGet(g));
                f.instruction(&I::LocalSet(7 + k as u32));
            }
            let indirect = ctx.synth(Synth::Indirect);
            f.instruction(&I::Block(BlockType::Empty));
            f.instruction(&I::TryTable(BlockType::Result(ValType::I64), vec![Catch::One { tag: RFE_TAG, label: 0 }].into()));
            for l in 0..5 {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::Call(indirect));
            f.instruction(&I::End);
            f.instruction(&I::Return);
            f.instruction(&I::End);
            f.instruction(&I::LocalGet(5));
            f.instruction(&I::GlobalSet(ctx.sp));
            f.instruction(&I::LocalGet(6));
            f.instruction(&I::GlobalSet(ctx.gp));
            for (k, &g) in mod_globals.iter().enumerate() {
                f.instruction(&I::LocalGet(7 + k as u32));
                f.instruction(&I::GlobalSet(g));
            }
            f.instruction(&I::I64Const(0));
            f.instruction(&I::End);
            (FuncType { params: vec![V::I32; 5], results: vec![V::I64] }, f, "invoke_irq".into())
        }
        Synth::Throw => {
            let mut f = Function::new([]);
            f.instruction(&I::Call(ctx.import(psx::RETURN_FROM_EXCEPTION)));
            f.instruction(&I::Throw(RFE_TAG));
            f.instruction(&I::End);
            (FuncType { params: vec![], results: vec![] }, f, "return_from_exception".into())
        }
        Synth::Support(name, sig) => (sig.clone(), crate::bodies::support(&name), name),
        Synth::Division(op, conv) => {
            let brk = ctx.import(psx::BREAK);
            let sig = FuncType { params: vec![V::I32; 2], results: vec![V::I32] };
            (sig, crate::bodies::division(op, conv, brk), format!("r3000_{op}"))
        }
        Synth::InlineCopy => {
            let sig = FuncType { params: vec![V::I32; 3], results: vec![V::I32] };
            (sig, crate::bodies::inline_copy(window, None), "builtin_memcpy".into())
        }
        Synth::Window => {
            let mut f = Function::new([]);
            f.instruction(&I::I32Const(window as i32));
            f.instruction(&I::End);
            (FuncType { params: vec![], results: vec![V::I32] }, f, "guest_window".into())
        }
        Synth::BudgetReset => {
            let mut f = Function::new([]);
            f.instruction(&I::I32Const(ctx.spec.budget as i32));
            f.instruction(&I::GlobalSet(ctx.budget));
            f.instruction(&I::End);
            (FuncType { params: vec![], results: vec![] }, f, guest::BUDGET_RESET.into())
        }
        Synth::BudgetGet => {
            let mut f = Function::new([]);
            f.instruction(&I::GlobalGet(ctx.budget));
            f.instruction(&I::End);
            (FuncType { params: vec![], results: vec![V::I32] }, f, guest::BUDGET_GET.into())
        }
        Synth::BudgetSet => {
            let mut f = Function::new([]);
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::GlobalSet(ctx.budget));
            f.instruction(&I::End);
            (FuncType { params: vec![V::I32], results: vec![] }, f, guest::BUDGET_SET.into())
        }
        Synth::AsyncifyStub(name) => {
            let mut f = Function::new([]);
            let name: &'static str = name;
            let ty = if name == guest::ASYNCIFY_GET_STATE {
                f.instruction(&I::I32Const(0));
                FuncType { params: vec![], results: vec![V::I32] }
            } else {
                f.instruction(&I::Unreachable);
                let starts = [guest::ASYNCIFY_START_UNWIND, guest::ASYNCIFY_START_REWIND];
                FuncType { params: if starts.contains(&name) { vec![V::I32] } else { vec![] }, results: vec![] }
            };
            f.instruction(&I::End);
            (ty, f, name.to_string())
        }
        Synth::SpGet | Synth::GpGet => {
            let g = if *s == Synth::SpGet { ctx.sp } else { ctx.gp };
            let mut f = Function::new([]);
            f.instruction(&I::GlobalGet(g));
            f.instruction(&I::End);
            (FuncType { params: vec![], results: vec![V::I32] }, f, "reg_get".into())
        }
        Synth::SpSet | Synth::GpSet => {
            let g = if *s == Synth::SpSet { ctx.sp } else { ctx.gp };
            let mut f = Function::new([]);
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::GlobalSet(g));
            f.instruction(&I::End);
            (FuncType { params: vec![V::I32], results: vec![] }, f, "reg_set".into())
        }
        Synth::O32WrapOf { callee, sig, input, name } => {
            let proto = ctx.inputs[input].protos.get(&name);
            (o32(), marshal::o32_to_c(&sig, proto, callee, sp, window), format!("o32:hook:{name}"))
        }
        Synth::CLayer { befores, core, afters, sig, input, name } => {
            let proto = ctx.inputs[input].protos.get(&name);
            (sig.clone(), c_layer(ctx.mod_sp, window, proto, &befores, core, &afters, &sig), format!("hook:{name}"))
        }
        Synth::O32Layer { befores, core, afters, returns } => (o32(), o32_layer(&befores, core, &afters, returns), "hook:o32".into()),
        Synth::ModWrap { input, func, hook } => {
            let sig = ctx.func_sig(input, func);
            let name = guest_name(ctx, input, func);
            let proto = ctx.inputs[input].protos.get(&name);
            let g = marshal::WrapGlobals { sp, scratch: ctx.mod_sp, hook: hook.map(|id| (ctx.hook_sp, ctx.hook_id, id)), window };
            let callee = ctx.guest[&(input, func)];
            (o32(), marshal::o32_to_c_with(&sig, proto, callee, marshal::Shape::O32, g), format!("o32:mod:{name}"))
        }
        Synth::ModAfter { input, func, result } => {
            let sig = ctx.func_sig(input, func);
            let name = guest_name(ctx, input, func);
            let proto = ctx.inputs[input].protos.get(&name);
            let g = marshal::WrapGlobals { sp, scratch: ctx.mod_sp, hook: None, window };
            let callee = ctx.guest[&(input, func)];
            let mut params = if result { vec![V::I64] } else { vec![] };
            params.extend([V::I32; 4]);
            let f = marshal::o32_to_c_with(&sig, proto, callee, marshal::Shape::After { result }, g);
            (FuncType { params, results: vec![] }, f, format!("o32:after:{name}"))
        }
        Synth::Transparent { input, name, sig, next, id } => {
            let proto = ctx.inputs[input].protos.get(&name);
            let (kinds, variadic) = marshal::param_kinds(&sig, proto);
            let (words, _) = marshal::words(&kinds, variadic);
            let f = marshal::c_to_o32_transparent(&sig, &words, sp, window, (ctx.hook_sp, ctx.hook_id, id), next);
            (sig, f, format!("original:{name}"))
        }
        Synth::SlotC { slot, callee, sig } => {
            let tix = ctx.intern(&sig);
            let mut f = Function::new([]);
            let n = sig.params.len() as u32;
            f.instruction(&I::I32Const(slot as i32));
            f.instruction(&I::TableGet(tables::CHAIN));
            f.instruction(&I::RefIsNull);
            let bt = sig.results.first().map_or(BlockType::Empty, |&t| BlockType::Result(marshal::val(t)));
            f.instruction(&I::If(bt));
            for l in 0..n {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::Call(callee));
            f.instruction(&I::Else);
            for l in 0..n {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::I32Const(slot as i32));
            f.instruction(&I::CallIndirect { type_index: tix, table_index: tables::CHAIN });
            f.instruction(&I::End);
            f.instruction(&I::End);
            (sig, f, format!("slot:{slot}"))
        }
        Synth::SlotO32 { slot, raw } => {
            let mut f = Function::new([]);
            f.instruction(&I::I32Const(slot as i32));
            f.instruction(&I::TableGet(tables::CHAIN));
            f.instruction(&I::RefIsNull);
            f.instruction(&I::If(BlockType::Result(ValType::I64)));
            for l in 0..4 {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::Call(raw));
            f.instruction(&I::Else);
            for l in 0..4 {
                f.instruction(&I::LocalGet(l));
            }
            f.instruction(&I::I32Const(slot as i32));
            f.instruction(&I::CallIndirect { type_index: ctx.o32_ty, table_index: tables::CHAIN });
            f.instruction(&I::End);
            f.instruction(&I::End);
            (o32(), f, format!("slot:{slot}"))
        }
        Synth::ModInit => (FuncType { params: vec![], results: vec![] }, mod_init(ctx)?, "psxmod_init".into()),
        Synth::ModLoaded => (FuncType { params: vec![V::I32; 2], results: vec![] }, mod_loaded(ctx)?, "psxmod_loaded".into()),
    })
}

/// What the binding bodies refer to.
fn binding_refs<'c>(ctx: &'c Ctx) -> crate::binding::Refs<'c> {
    crate::binding::Refs {
        binding: ctx.spec.binding.as_ref().expect("a binding plan"),
        data: ctx.binding_data.as_ref().expect("binding engine data"),
        cand_table: ctx.cand_table,
        untranslated: ctx.import(psx::UNTRANSLATED),
        fault: ctx.import(psx::BINDING_FAULT),
        o32_ty: ctx.o32_ty,
        cont_ty: ctx.cont_ty,
        epoch_global: ctx.epoch,
        sp_global: ctx.sp,
        gp_global: ctx.gp,
        chain_global: ctx.chain,
        window: ctx.spec.window_base,
    }
}

/// The guest name of a function (input, local function).
fn guest_name(ctx: &Ctx, input: usize, func: u32) -> String {
    let o = &ctx.inputs[input].obj;
    let name = o.func_symbol(func + o.num_imported_funcs()).map_or_else(String::new, |s| s.name.clone());
    match classify_name(&name) {
        NameClass::Guest(n) => n.to_string(),
        _ => name,
    }
}

/// An o32 hook layer: each before (an o32 wrapper, result dropped), then
/// `core`, then each after (taking the result first when `returns`), with
/// `a0..a3` and the guest `$sp` passed through untouched.
pub(crate) fn o32_layer(befores: &[u32], core: u32, afters: &[u32], returns: bool) -> Function {
    let mut f = Function::new([(1, ValType::I64)]);
    for &b in befores {
        for l in 0..4 {
            f.instruction(&I::LocalGet(l));
        }
        f.instruction(&I::Call(b));
        f.instruction(&I::Drop);
    }
    for l in 0..4 {
        f.instruction(&I::LocalGet(l));
    }
    f.instruction(&I::Call(core));
    f.instruction(&I::LocalSet(4));
    for &a in afters {
        if returns {
            f.instruction(&I::LocalGet(4));
        }
        for l in 0..4 {
            f.instruction(&I::LocalGet(l));
        }
        f.instruction(&I::Call(a));
    }
    f.instruction(&I::LocalGet(4));
    f.instruction(&I::End);
    f
}

/// A C-typed hook layer: the befores, then `core` (with copies of structs
/// passed by value, so the afters see the arguments as passed), then the
/// afters, each after taking the result first. `mod_sp`: the mod stack's
/// global; `window`: the guest window's wasm address; `proto`: the hooked
/// function's prototype facts.
pub(crate) fn c_layer(mod_sp: u32, window: u32, proto: Option<&psxw_cc::protos::Proto>, befores: &[(u32, bool)], core: u32, afters: &[(u32, bool)], sig: &FuncType) -> Function {
    let n = sig.params.len() as u32;
    let (kinds, _) = marshal::param_kinds(sig, proto);
    let byval: Vec<(u32, u32)> = if afters.iter().all(|(_, bare)| *bare) {
        Vec::new()
    } else {
        kinds.iter().enumerate().filter_map(|(i, k)| match k {
            psxw_cc::protos::Kind::ByVal { size, .. } => Some((i as u32, *size)),
            _ => None,
        }).collect()
    };
    // Locals: the result, the saved mod sp, one copy address per struct.
    let r = n;
    let save = n + 1;
    let copy = n + 2;
    let result = sig.results.first().map(|&t| marshal::val(t));
    let mut locals = vec![(1, result.unwrap_or(ValType::I32)), (1, ValType::I32)];
    if !byval.is_empty() {
        locals.push((byval.len() as u32, ValType::I32));
    }
    let mut f = Function::new(locals);
    for &(b, bare) in befores {
        if !bare {
            for l in 0..n {
                f.instruction(&I::LocalGet(l));
            }
        }
        f.instruction(&I::Call(b));
    }
    if !byval.is_empty() {
        f.instruction(&I::GlobalGet(mod_sp));
        f.instruction(&I::LocalSet(save));
        for (j, &(p, size)) in byval.iter().enumerate() {
            let at = copy + j as u32;
            f.instruction(&I::GlobalGet(mod_sp));
            f.instruction(&I::I32Const(size.div_ceil(8) as i32 * 8));
            f.instruction(&I::I32Sub);
            f.instruction(&I::LocalTee(at));
            f.instruction(&I::GlobalSet(mod_sp));
            for (l, _) in [(at, 0), (p, 0)] {
                f.instruction(&I::LocalGet(l));
                f.instruction(&I::I32Const(WINDOW_MASK as i32));
                f.instruction(&I::I32And);
                f.instruction(&I::I32Const(window as i32));
                f.instruction(&I::I32Add);
            }
            f.instruction(&I::I32Const(size as i32));
            f.instruction(&I::MemoryCopy { src_mem: 0, dst_mem: 0 });
        }
    }
    for l in 0..n {
        match byval.iter().position(|&(p, _)| p == l) {
            Some(j) => f.instruction(&I::LocalGet(copy + j as u32)),
            None => f.instruction(&I::LocalGet(l)),
        };
    }
    f.instruction(&I::Call(core));
    if result.is_some() {
        f.instruction(&I::LocalSet(r));
    }
    if !byval.is_empty() {
        f.instruction(&I::LocalGet(save));
        f.instruction(&I::GlobalSet(mod_sp));
    }
    for &(a, bare) in afters {
        if !bare {
            if result.is_some() {
                f.instruction(&I::LocalGet(r));
            }
            for l in 0..n {
                f.instruction(&I::LocalGet(l));
            }
        }
        f.instruction(&I::Call(a));
    }
    if result.is_some() {
        f.instruction(&I::LocalGet(r));
    }
    f.instruction(&I::End);
    f
}

/// The bytes a data patch writes.
fn patch_bytes(ctx: &Ctx, v: &PatchValue) -> Result<Vec<u8>> {
    Ok(match v {
        PatchValue::Bytes(b) => b.clone(),
        PatchValue::FnPtr(imp) => {
            let k = ctx.impl_func(imp)?;
            let a = ctx.synthetic.get(&k).with_context(|| format!("{} has no synthetic address", imp.function))?;
            a.to_le_bytes().to_vec()
        }
    })
}

pub(crate) fn store_byte(f: &mut Function, window: u32, addr: u32, b: u8) {
    f.instruction(&I::I32Const((addr & WINDOW_MASK) as i32));
    f.instruction(&I::I32Const(b as i32));
    f.instruction(&I::I32Store8(MemArg { offset: window as u64, align: 0, memory_index: 0 }));
}

/// `psxmod_init`: the executable's data patches, in load order, plus any
/// boot-published placement data patches.
fn mod_init(ctx: &mut Ctx) -> Result<Function> {
    if let Some((n, _)) = ctx.moddable {
        let t = ctx.intern(&FuncType { params: vec![], results: vec![] });
        return Ok(call_registered(n, tables::ON_INIT, t, 0));
    }
    let mut f = Function::new([(1, ValType::I32)]);
    for d in ctx.spec.mods.iter().flat_map(|m| &m.data).filter(|d| d.placement.is_none()) {
        for (k, b) in patch_bytes(ctx, &d.value)?.into_iter().enumerate() {
            store_byte(&mut f, ctx.spec.window_base, d.addr + k as u32, b);
        }
    }
    let patches = overlay_patches(ctx);
    if !patches.is_empty() {
        let query = ctx.synth(Synth::BindingInstance);
        for (d, g) in patches {
            let p = d.placement.expect("placement patch").placement as i32;
            let a = (d.addr & 0x1F_FFFF) as i32;
            f.instruction(&I::I32Const(p));
            f.instruction(&I::I32Const(a));
            f.instruction(&I::I32Const(d.len() as i32));
            f.instruction(&I::Call(query));
            f.instruction(&I::LocalTee(0));
            f.instruction(&I::I32Const(0));
            f.instruction(&I::I32Ne);
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::GlobalGet(g));
            f.instruction(&I::I32Ne);
            f.instruction(&I::I32And);
            f.instruction(&I::If(BlockType::Empty));
            for (k, b) in patch_bytes(ctx, &d.value)?.into_iter().enumerate() {
                store_byte(&mut f, ctx.spec.window_base, d.addr + k as u32, b);
            }
            f.instruction(&I::LocalGet(0));
            f.instruction(&I::GlobalSet(g));
            f.instruction(&I::End);
        }
    }
    f.instruction(&I::End);
    Ok(f)
}

/// A moddable base's `psxmod_init`/`psxmod_loaded`: call each mod's,
/// registered in `table` (type `ty`, `params` i32 parameters passed on),
/// in load order; global `n` counts them.
fn call_registered(n: u32, table: u32, ty: u32, params: u32) -> Function {
    let i = params;
    let mut f = Function::new([(1, ValType::I32)]);
    f.instruction(&I::Block(BlockType::Empty));
    f.instruction(&I::Loop(BlockType::Empty));
    f.instruction(&I::LocalGet(i));
    f.instruction(&I::GlobalGet(n));
    f.instruction(&I::I32GeU);
    f.instruction(&I::BrIf(1));
    for p in 0..params {
        f.instruction(&I::LocalGet(p));
    }
    f.instruction(&I::LocalGet(i));
    f.instruction(&I::CallIndirect { type_index: ty, table_index: table });
    f.instruction(&I::LocalGet(i));
    f.instruction(&I::I32Const(1));
    f.instruction(&I::I32Add);
    f.instruction(&I::LocalSet(i));
    f.instruction(&I::Br(0));
    f.instruction(&I::End);
    f.instruction(&I::End);
    f.instruction(&I::End);
    f
}

/// The overlay data patches, in order: each with its last-applied load-instance global.
fn overlay_patches<'a>(ctx: &Ctx<'a>) -> Vec<(&'a crate::mods::DataPatch, u32)> {
    ctx.spec
        .mods
        .iter()
        .flat_map(|m| &m.data)
        .filter(|d| d.placement.is_some())
        .enumerate()
        .map(|(k, d)| (d, ctx.pending + k as u32))
        .collect()
}

/// `psxmod_loaded(addr, len)`: apply each overlay data patch once its full
/// destination range is published for its placement, keyed by load instance
/// so ordinary game data writes never re-trigger it and reloads apply cleanly.
fn mod_loaded(ctx: &mut Ctx) -> Result<Function> {
    if let Some((_, n)) = ctx.moddable {
        let t = ctx.intern(&FuncType { params: vec![V::I32; 2], results: vec![] });
        return Ok(call_registered(n, tables::ON_LOADED, t, 2));
    }
    let mut f = Function::new([(1, ValType::I32)]);
    let inst = 2; // params 0=addr, 1=len; local 2=inst
    let patches = overlay_patches(ctx);
    if !patches.is_empty() {
        let query = ctx.synth(Synth::BindingInstance);
        for (d, g) in patches {
            let p = d.placement.expect("placement patch").placement as i32;
            let a = (d.addr & 0x1F_FFFF) as i32;
            f.instruction(&I::I32Const(p));
            f.instruction(&I::I32Const(a));
            f.instruction(&I::I32Const(d.len() as i32));
            f.instruction(&I::Call(query));
            f.instruction(&I::LocalTee(inst));
            f.instruction(&I::I32Const(0));
            f.instruction(&I::I32Ne);
            f.instruction(&I::LocalGet(inst));
            f.instruction(&I::GlobalGet(g));
            f.instruction(&I::I32Ne);
            f.instruction(&I::I32And);
            f.instruction(&I::If(BlockType::Empty));
            for (k, b) in patch_bytes(ctx, &d.value)?.into_iter().enumerate() {
                store_byte(&mut f, ctx.spec.window_base, d.addr + k as u32, b);
            }
            f.instruction(&I::LocalGet(inst));
            f.instruction(&I::GlobalSet(g));
            f.instruction(&I::End);
        }
    }
    f.instruction(&I::End);
    Ok(f)
}

/// The hook chains (plans/M11): every hooked function's entries, and the
/// next link each mod's `original` names.
fn build_chains(ctx: &mut Ctx) -> Result<()> {
    let Some(spec) = ctx.spec.mods.as_ref() else { return Ok(()) };
    let mut next_id = 1i32;
    for ((c, a), chains) in &spec.targets {
        let tier = *ctx.spec.tiers.get(&(c.clone(), *a)).with_context(|| format!("hooked {c} {a:#010x} is not a function"))?;
        // A C function's chain is C-typed, anything else's o32.
        let cfun = match tier {
            Tier::C { input, func } => Some((ctx.guest[&(input, func)], ctx.func_sig(input, func), input, func)),
            _ => None,
        };
        let bottom = match &cfun {
            Some((i, ..)) => Link::C(*i),
            None => Link::O32(ctx.entry_raw(c, *a).context("hooked function without an entry")?),
        };
        let what = format!("{c} {a:#010x}");
        let mut top = bottom;
        for l in &chains.default {
            top = realize(ctx, l, top, cfun.as_ref(), chains.returns, &mut next_id, &what)?;
        }
        let head = make_head(ctx, top, cfun.as_ref());
        ctx.heads.insert((c.clone(), *a, None), head);
        for (caller, layers) in &chains.from {
            let mut scoped = top;
            for l in layers {
                scoped = realize(ctx, l, scoped, cfun.as_ref(), chains.returns, &mut next_id, &what)?;
            }
            let head = make_head(ctx, scoped, cfun.as_ref());
            ctx.heads.insert((c.clone(), *a, Some(caller.clone())), head);
        }
    }
    Ok(())
}

fn make_head(ctx: &mut Ctx, top: Link, cfun: Option<&(u32, FuncType, usize, u32)>) -> Head {
    match (top, cfun) {
        (Link::C(i), Some((own, sig, input, func))) => {
            let o32 = if i == *own {
                ctx.synth(Synth::O32Wrap { input: *input, func: *func })
            } else {
                let name = guest_name(ctx, *input, *func);
                ctx.synth(Synth::O32WrapOf { callee: i, sig: sig.clone(), input: *input, name })
            };
            Head { c: Some((i, sig.clone())), o32 }
        }
        (Link::O32(i), _) | (Link::C(i), None) => Head { c: None, o32: i },
    }
}

/// One mod's layer over `next`.
fn realize(
    ctx: &mut Ctx,
    l: &Layer,
    next: Link,
    cfun: Option<&(u32, FuncType, usize, u32)>,
    returns: bool,
    next_id: &mut i32,
    what: &str,
) -> Result<Link> {
    let id = &ctx.spec.mods.as_ref().expect("mods").mods[l.module].id;
    let id = id.clone();
    let bind = |ctx: &mut Ctx, name: &str, b: Bound| -> Result<()> {
        ensure!(ctx.bindings.insert((l.module, name.to_string()), b).is_none(), "mod {id} names two next links {name}");
        Ok(())
    };
    match (cfun, next) {
        (Some((_, sig, finput, ffunc)), Link::C(next)) => {
            let core = match &l.patch {
                Some(p) => {
                    let (i, f) = ctx.impl_func(&p.imp)?;
                    let t = ctx.func_sig(i, f);
                    ensure!(t == *sig, "{id}: patch {} is {t:?}, but {what} is {sig:?}", p.imp.function);
                    if let Some(o) = &p.original {
                        bind(ctx, o, Bound::C(next, sig.clone()))?;
                    }
                    ctx.guest[&(i, f)]
                }
                None => next,
            };
            if l.befores.is_empty() && l.afters.is_empty() {
                return Ok(Link::C(core));
            }
            let unit = FuncType { params: vec![], results: vec![] };
            let mut befores = Vec::new();
            for b in &l.befores {
                let (i, f) = ctx.impl_func(&b.imp)?;
                let t = ctx.func_sig(i, f);
                let want = if b.bare { unit.clone() } else { FuncType { params: sig.params.clone(), results: vec![] } };
                ensure!(t == want, "{id}: before {} is {t:?}, but {what} takes {want:?}", b.imp.function);
                befores.push((ctx.guest[&(i, f)], b.bare));
            }
            let mut afters = Vec::new();
            for a in &l.afters {
                let (i, f) = ctx.impl_func(&a.imp)?;
                let t = ctx.func_sig(i, f);
                let mut params = sig.results.clone();
                params.extend(sig.params.iter().copied());
                let want = if a.bare { unit.clone() } else { FuncType { params, results: vec![] } };
                ensure!(t == want, "{id}: after {} is {t:?}, but {what} wants {want:?} (the result first)", a.imp.function);
                afters.push((ctx.guest[&(i, f)], a.bare));
            }
            let name = guest_name(ctx, *finput, *ffunc);
            Ok(Link::C(ctx.synth(Synth::CLayer { befores, core, afters, sig: sig.clone(), input: *finput, name })))
        }
        (None, Link::O32(next)) => {
            let core = match &l.patch {
                Some(p) => {
                    let (i, f) = ctx.impl_func(&p.imp)?;
                    let hook = match &p.original {
                        Some(o) => {
                            let hid = *next_id;
                            *next_id += 1;
                            bind(ctx, o, Bound::O32 { next, id: hid })?;
                            Some(hid)
                        }
                        None => None,
                    };
                    ctx.synth(Synth::ModWrap { input: i, func: f, hook })
                }
                None => next,
            };
            if l.befores.is_empty() && l.afters.is_empty() {
                return Ok(Link::O32(core));
            }
            let mut befores = Vec::new();
            for b in &l.befores {
                let (i, f) = ctx.impl_func(&b.imp)?;
                befores.push(ctx.synth(Synth::ModWrap { input: i, func: f, hook: None }));
            }
            let mut afters = Vec::new();
            for a in &l.afters {
                let (i, f) = ctx.impl_func(&a.imp)?;
                afters.push(ctx.synth(Synth::ModAfter { input: i, func: f, result: returns && !a.bare }));
            }
            Ok(Link::O32(ctx.synth(Synth::O32Layer { befores, core, afters, returns })))
        }
        _ => bail!("{what}: a chain mixes C and o32 links"),
    }
}

/// The first binding global: after sp, gp, the budget and the static
/// chain; the mod globals; a moddable base's counts.
fn binding_global_base(spec: &GameSpec) -> u32 {
    let patches = spec.mods.iter().flat_map(|m| &m.data).filter(|d| d.placement.is_some()).count() as u32;
    4 + if spec.mods.is_some() { 3 + patches } else { 0 } + if spec.slots.is_some() { 2 } else { 0 }
}

/// Link the guest module.
pub fn link(map: &AddressMap, rodata: Option<&Rodata>, spec: &GameSpec, inputs: &[Input]) -> Result<Linked> {
    let view: Vec<(&str, &WasmObject)> = inputs.iter().map(|i| (i.container.as_str(), &i.obj)).collect();
    // An empty mod set links exactly as no mods.
    let mods = spec.mods.as_ref().filter(|m| !m.is_empty());
    let mut mod_of: Vec<Option<usize>> = vec![None; inputs.len()];
    for (m, mi) in mods.iter().flat_map(|s| s.mods.iter().enumerate()) {
        for &i in &mi.inputs {
            *mod_of.get_mut(i).context("mod input out of range")? = Some(m);
        }
    }
    let layout = Layout::place_mods(&view, map, rodata, &mod_of)?;
    let spec_own;
    let spec = if spec.mods.is_some() && mods.is_none() {
        spec_own = GameSpec { mods: None, ..spec.clone() };
        &spec_own
    } else {
        spec
    };
    let mut ctx = Ctx {
        map,
        inputs,
        view,
        layout,
        spec,
        types: Vec::new(),
        type_ix: HashMap::new(),
        imports: HashMap::new(),
        nimports: 0,
        guest: HashMap::new(),
        guest_order: Vec::new(),
        synth: Vec::new(),
        synth_ix: HashMap::new(),
        sp: 0,
        gp: 1,
        budget: 2,
        chain: 3,
        abi_mismatches: BTreeSet::new(),
        unresolved: BTreeSet::new(),
        mod_of,
        mod_sp: 4,
        hook_sp: 5,
        hook_id: 6,
        pending: 7,
        synthetic: BTreeMap::new(),
        heads: HashMap::new(),
        bindings: HashMap::new(),
        caller_of: HashMap::new(),
        moddable: None,
        binding_data: None,
        cand_table: None,
        cont_funcs: HashMap::new(),
        declared: BTreeSet::new(),
        body: HashMap::new(),
        references: BTreeMap::new(),
        native: Default::default(),
        // After the dispatch table, and a moddable base's five.
        native_table: if spec.slots.is_some() { 6 } else { 1 },
        // After every other global.
        rep: binding_global_base(spec),
        epoch: binding_global_base(spec) + 1,
        o32_ty: 0,
        cont_ty: 0,
        device: spec
            .device_funcs
            .iter()
            .filter_map(|k| match spec.tiers.get(k) {
                Some(Tier::Lift { input, func } | Tier::C { input, func }) => Some((*input, *func)),
                _ => None,
            })
            .collect(),
    };
    ctx.o32_ty = ctx.intern(&o32());
    ctx.cont_ty = ctx.intern(&FuncType { params: vec![V::I32; 3], results: vec![V::I32] });
    let mut import_types = Vec::new();
    for (i, (name, params, results)) in psx_imports().into_iter().enumerate() {
        let t = ctx.intern(&FuncType { params, results });
        ctx.imports.insert(name, i as u32);
        import_types.push((name, t));
    }
    ctx.nimports = import_types.len() as u32;

    let needed_conts: BTreeSet<(&str, u32)> = spec
        .binding
        .iter()
        .flat_map(|b| b.cont_funcs.iter().map(|cf| (cf.container.as_str(), cf.addr)))
        .collect();
    for (i, inp) in inputs.iter().enumerate() {
        for f in 0..inp.obj.funcs.len() as u32 {
            let index = f + inp.obj.num_imported_funcs();
            let sym = inp.obj.func_symbol(index);
            if sym.is_some_and(|s| !matches!(classify_name(&s.name), NameClass::Guest(_))) {
                continue;
            }
            if inp.generated {
                if let Some(rest) = sym.and_then(|s| s.name.strip_prefix("psxw_c_")) {
                    let addr = rest.rsplit('_').next().and_then(|h| u32::from_str_radix(h, 16).ok());
                    let Some(addr) = addr.filter(|a| needed_conts.contains(&(inp.container.as_str(), *a))) else {
                        continue;
                    };
                    let out = ctx.nimports + ctx.guest_order.len() as u32;
                    ctx.guest.insert((i, f), out);
                    ctx.guest_order.push((i, f));
                    ctx.cont_funcs.insert((inp.container.clone(), addr), out);
                    continue;
                }
            }
            let out = ctx.nimports + ctx.guest_order.len() as u32;
            ctx.guest.insert((i, f), out);
            ctx.guest_order.push((i, f));
        }
    }
    ctx.body = ctx.guest.clone();
    // Explicit binding: each covered address's candidate global, after the
    // module's other globals; each instrumented operation's wrapper takes
    // its function's place, so every route into it (C, o32, hooks, the
    // table) reaches the instrumentation.
    if let Some(b) = &spec.binding {
        ctx.binding_data = Some(crate::binding::EngineData::build(b, spec.window_base));
        for (c, a) in b.operations.keys() {
            let (input, func) = match spec.tiers.get(&(c.clone(), *a)) {
                Some(Tier::Lift { input, func } | Tier::C { input, func }) => (*input, *func),
                _ => bail!("binding.unimplemented_rule: {c} {a:#010x} is not compiled guest code; operations at native boundaries are milestone C"),
            };
            let inner = ctx.guest[&(input, func)];
            let w = ctx.synth(Synth::Operation { container: c.clone(), addr: *a, inner });
            ctx.guest.insert((input, func), w);
        }
    }

    // Game functions' own addresses (`from` scopes), and mod functions'
    // synthetic ones, in input order.
    let has_mods = spec.mods.is_some();
    if has_mods {
        let mut next = psxw_abi::SYNTHETIC_CODE.start;
        for &(i, f) in &ctx.guest_order {
            let inp = &inputs[i];
            let index = f + inp.obj.num_imported_funcs();
            let Some(sym) = inp.obj.func_symbol(index) else { continue };
            if ctx.mod_of[i].is_some() {
                ensure!(next < psxw_abi::SYNTHETIC_CODE.end, "mods define more functions than synthetic addresses");
                ctx.synthetic.insert((i, f), next);
                next += 4;
                continue;
            }
            let key = match sym.name.strip_prefix("psxw_t_") {
                Some(rest) => rest.rsplit('_').next().and_then(|h| u32::from_str_radix(h, 16).ok()),
                None => match classify_name(&sym.name) {
                    NameClass::Guest(g) if !inp.generated => map.resolve(&inp.container, g).map(|r| r.addr),
                    _ => None,
                },
            };
            if let Some(a) = key {
                ctx.caller_of.insert((i, f), (inp.container.clone(), a));
            }
        }
        build_chains(&mut ctx)?;
    }
    // A moddable base: every slot's entries check it.
    let mut slot_sigs: Vec<Option<FuncType>> = Vec::new();
    let mut entries_raw: Vec<(u32, u32)> = Vec::new();
    if let Some(slots) = &spec.slots {
        ensure!(!has_mods, "a moddable base links no mods itself");
        ctx.moddable = Some((4, 5));
        for (s, (c, a)) in slots.iter().enumerate() {
            let s = s as u32;
            let tier = *spec.tiers.get(&(c.clone(), *a)).with_context(|| format!("slot {c} {a:#010x} is not a function"))?;
            let head = match tier {
                Tier::C { input, func } => {
                    let callee = ctx.guest[&(input, func)];
                    let sig = ctx.func_sig(input, func);
                    let entry = ctx.synth(Synth::SlotC { slot: s, callee, sig: sig.clone() });
                    let name = guest_name(&ctx, input, func);
                    let o32 = ctx.synth(Synth::O32WrapOf { callee: entry, sig: sig.clone(), input, name });
                    slot_sigs.push(Some(sig.clone()));
                    entries_raw.push((entry, callee));
                    Head { c: Some((entry, sig)), o32 }
                }
                _ => {
                    let raw = ctx.entry_raw(c, *a).context("slot without an entry")?;
                    let entry = ctx.synth(Synth::SlotO32 { slot: s, raw });
                    slot_sigs.push(None);
                    entries_raw.push((entry, raw));
                    Head { c: None, o32: entry }
                }
            };
            ctx.heads.insert((c.clone(), *a, None), head);
        }
    }

    // Native references (plans/dispatch-binding B): which reference flows
    // of the game's C are proven closed, before any site is lowered.
    let native = {
        let ctx = &ctx;
        let analysed = |i: usize| !inputs[i].generated && ctx.mod_of[i].is_none();
        let aux = |i: usize, s: u32| ctx.layout.defined.get(&(i, s)).is_some_and(|p| p.how == crate::layout::How::Aux);
        let helper = |i: usize, s: u32| crate::native::helper_function(map, &inputs[i], s).filter(|f| ctx.guest.contains_key(&(i, *f)));
        let target = |i: usize, s: u32| native_target(ctx, i, s);
        let transport = |i: usize, s: u32, sig: &FuncType| native_transport(ctx, i, s, sig);
        let facts = crate::native::Facts { analysed: &analysed, aux: &aux, helper: &helper, target: &target, transport: &transport };
        crate::native::analyze(inputs, &facts)?
    };
    crate::native::check(&native)?;
    ctx.native = native;

    let mut bodies = Vec::new();
    let mut names: Vec<(u32, String)> = Vec::new();
    // With debug info: where each input instruction landed, per function.
    let mut moved: HashMap<(usize, u32), Vec<(u32, u32)>> = HashMap::new();
    for &(i, f) in &ctx.guest_order.clone() {
        let obj = &inputs[i].obj;
        let ty = obj.types[obj.funcs[f as usize].ty as usize].clone();
        let tix = ctx.intern(&ty);
        let index = f + obj.num_imported_funcs();
        let name = obj.func_symbol(index).map_or_else(|| format!("{}#{f}", inputs[i].label), |s| s.name.clone());
        let mut ops = Vec::new();
        let track = spec.debug_info && !obj.debug.is_empty();
        let b = rewrite::rewrite_mapped(obj, f as usize, &mut R { ctx: &mut ctx, input: i, func: f }, track.then_some(&mut ops))
            .with_context(|| format!("{}: {name}", inputs[i].label))?;
        if track {
            moved.insert((i, f), ops);
        }
        names.push((ctx.body[&(i, f)], format!("{}:{name}", inputs[i].container)));
        bodies.push((tix, b));
    }

    // The native table: each handle's o32 entry, hooks included, as a
    // pointer call through its address would enter it; a helper's own.
    let mut native_entries = Vec::new();
    for id in ctx.native.handles.clone() {
        let e = match &id {
            crate::native::Identity::Guest { container, addr } => {
                ctx.entry(container, *addr).with_context(|| format!("native handle for {id}: no entry"))?
            }
            crate::native::Identity::Symbol { .. } => {
                let (input, func) = ctx.native.helpers[&id];
                ctx.synth(Synth::O32Wrap { input, func })
            }
        };
        native_entries.push(e);
    }
    // Table entries for every function with an address, and the exports.
    let mut elements: BTreeMap<u32, u32> = BTreeMap::new();
    for (c, addr) in spec.tiers.keys().cloned().collect::<Vec<_>>() {
        if spec.binding.as_ref().is_some_and(|b| b.covers(addr)) {
            if spec.slots.is_some() {
                elements.insert(table_index(addr), ctx.synth(Synth::Bound(addr)));
            }
            continue;
        }
        let e = ctx.entry(&c, addr).context("entry")?;
        elements.insert(table_index(addr), e);
    }
    // Mod functions, at their synthetic addresses.
    for (&(i, f), &addr) in &ctx.synthetic.clone() {
        let e = ctx.synth(Synth::ModWrap { input: i, func: f, hook: None });
        elements.insert(table_index(addr), e);
    }
    // Preserve the baseline masked dispatch. These ROM-shaped pointers
    // use otherwise reserved low-kernel slots, not a new address mapper.
    for addr in psxw_abi::BIOS_STAND_INS.step_by(4) {
        ensure!(
            !elements.contains_key(&table_index(addr)),
            "game code collides with BIOS stand-in {addr:#010x} at dispatch slot {:#x}",
            table_index(addr)
        );
        elements.insert(table_index(addr), ctx.synth(Synth::BiosThunk(addr)));
    }
    for addr in psxw_abi::KERNEL_STAND_INS.step_by(4) {
        ensure!(
            !elements.contains_key(&table_index(addr)),
            "game code collides with kernel stand-in {addr:#010x} at dispatch slot {:#x}",
            table_index(addr)
        );
        elements.insert(table_index(addr), ctx.synth(Synth::KernelThunk(addr)));
    }
    // Candidate + continuation table for the data-driven explicit-binding
    // provenance engine (always at `native_table + 1` so table index 1 stays
    // reserved for `native_table`).
    let mut cand_entries: Vec<u32> = Vec::new();
    if let Some(bd) = ctx.binding_data.clone() {
        if !bd.cand_entries.is_empty() || !bd.cont_entries.is_empty() {
            ctx.cand_table = Some(ctx.native_table + 1);
            for (c, a) in &bd.cand_entries {
                let e = match ctx.heads.get(&(c.clone(), *a, None)) {
                    Some(h) => h.o32,
                    None => ctx.entry_raw(c, *a).with_context(|| format!("{c} {a:#010x}: a binding candidate without an entry"))?,
                };
                cand_entries.push(e);
            }
            for (c, a) in &bd.cont_entries {
                let e = ctx
                    .cont_funcs
                    .get(&(c.clone(), *a))
                    .copied()
                    .with_context(|| format!("{c} {a:#010x}: lifted continuation function not compiled"))?;
                cand_entries.push(e);
            }
        }
    }
    let mod_init = ctx.synth(Synth::ModInit);
    let mod_loaded = ctx.synth(Synth::ModLoaded);
    let native_write = ctx.synth(Synth::NativeWrite);
    let binding_instance = ctx.synth(Synth::BindingInstance);
    let invoke = ctx.synth(Synth::Indirect);
    let invoke_irq = ctx.synth(Synth::InvokeIrq);
    let unit_ty = ctx.intern(&FuncType { params: vec![], results: vec![] });
    let reg_fns = [
        ("guest_sp_get", ctx.synth(Synth::SpGet)),
        ("guest_sp_set", ctx.synth(Synth::SpSet)),
        ("guest_gp_get", ctx.synth(Synth::GpGet)),
        ("guest_gp_set", ctx.synth(Synth::GpSet)),
        (guest::WINDOW, ctx.synth(Synth::Window)),
        (guest::BUDGET_RESET, ctx.synth(Synth::BudgetReset)),
        (guest::BUDGET_GET, ctx.synth(Synth::BudgetGet)),
        (guest::BUDGET_SET, ctx.synth(Synth::BudgetSet)),
    ];
    // Asyncify adds the real ones after the link when the game switches
    // threads (D57).
    let asyncify_stubs: Vec<(&str, u32)> = if spec.threads {
        Vec::new()
    } else {
        [
            guest::ASYNCIFY_START_UNWIND,
            guest::ASYNCIFY_STOP_UNWIND,
            guest::ASYNCIFY_START_REWIND,
            guest::ASYNCIFY_STOP_REWIND,
            guest::ASYNCIFY_GET_STATE,
        ]
        .into_iter()
        .map(|n| (n, ctx.synth(Synth::AsyncifyStub(n))))
        .collect()
    };

    let mut si = 0;
    while si < ctx.synth.len() {
        let s = ctx.synth[si].clone();
        let (ty, b, name) = body(&mut ctx, &s)?;
        let tix = ctx.intern(&ty);
        names.push((ctx.nimports + ctx.guest_order.len() as u32 + si as u32, name));
        bodies.push((tix, b));
        si += 1;
    }

    let mut module = Module::new();
    let mut types = TypeSection::new();
    for t in &ctx.types {
        types.ty().function(t.params.iter().map(|&v| marshal::val(v)), t.results.iter().map(|&v| marshal::val(v)));
    }
    module.section(&types);
    let mut imports = ImportSection::new();
    for (name, t) in &import_types {
        imports.import(psx::MODULE, name, EntityType::Function(*t));
    }
    module.section(&imports);
    let mut functions = FunctionSection::new();
    for (t, _) in &bodies {
        functions.function(*t);
    }
    module.section(&functions);
    let mut tables = TableSection::new();
    tables.table(TableType {
        element_type: RefType::FUNCREF,
        minimum: TABLE_LEN as u64,
        maximum: Some(TABLE_LEN as u64),
        table64: false,
        shared: false,
    });
    if let Some(slots) = &spec.slots {
        let n = slots.len() as u64;
        for (min, max) in [(n, None), (n, Some(n)), (n, Some(n)), (tables::MAX_MODS as u64, Some(tables::MAX_MODS as u64)), (tables::MAX_MODS as u64, Some(tables::MAX_MODS as u64))] {
            tables.table(TableType { element_type: RefType::FUNCREF, minimum: min, maximum: max, table64: false, shared: false });
        }
    }
    // `native_functions`: link-local, never exported; index 0 is null.
    // Always emitted when `cand_entries` is non-empty so `cand_table` sits at `native_table + 1`.
    if !native_entries.is_empty() || !cand_entries.is_empty() {
        let n = native_entries.len() as u64 + 1;
        tables.table(TableType { element_type: RefType::FUNCREF, minimum: n, maximum: Some(n), table64: false, shared: false });
    }
    // `binding_candidates`: link-local, never exported.
    if !cand_entries.is_empty() {
        let n = cand_entries.len() as u64;
        tables.table(TableType { element_type: RefType::FUNCREF, minimum: n, maximum: Some(n), table64: false, shared: false });
    }
    module.section(&tables);
    let mut memory = MemorySection::new();
    memory.memory(MemoryType { minimum: spec.min_pages, maximum: None, memory64: false, shared: false, page_size_log2: None });
    module.section(&memory);
    let mut tags = TagSection::new();
    tags.tag(TagType { kind: TagKind::Exception, func_type_idx: unit_ty });
    module.section(&tags);
    let mut globals = GlobalSection::new();
    let mut inits = vec![0, 0, spec.budget as i32, 0];
    if has_mods {
        // The mod stack (a guest address), the hook frame's sp and id, then
        // a pending flag per overlay data patch.
        inits.extend([(0x8000_0000u32 | psxw_abi::phys::MOD_STACK.end) as i32, 0, 0]);
        inits.extend(overlay_patches(&ctx).iter().map(|_| 0));
    }
    if spec.slots.is_some() {
        // How many mods' init and loaded functions are registered.
        inits.extend([0, 0]);
    }
    ensure!(inits.len() as u32 == ctx.rep, "the representation word out of place");
    inits.push(0); // rep
    inits.push(0); // binding epoch
    for init in inits {
        globals.global(GlobalType { val_type: ValType::I32, mutable: true, shared: false }, &ConstExpr::i32_const(init));
    }
    module.section(&globals);
    let mut ex = ExportSection::new();
    ex.export(guest::MEMORY, ExportKind::Memory, 0);
    ex.export(guest::INVOKE, ExportKind::Func, invoke);
    ex.export(guest::INVOKE_IRQ, ExportKind::Func, invoke_irq);
    ex.export(guest::MOD_INIT, ExportKind::Func, mod_init);
    ex.export(guest::MOD_LOADED, ExportKind::Func, mod_loaded);
    ex.export(guest::NATIVE_WRITE, ExportKind::Func, native_write);
    ex.export(exports::BINDING_INSTANCE, ExportKind::Func, binding_instance);
    for (n, f) in reg_fns.into_iter().chain(asyncify_stubs) {
        ex.export(n, ExportKind::Func, f);
    }
    ex.export(guest::SP, ExportKind::Global, ctx.sp);
    ex.export(guest::GP, ExportKind::Global, ctx.gp);
    if let Some((ni, nl)) = ctx.moddable {
        for (name, t) in [
            (exports::DISPATCH, tables::DISPATCH),
            (exports::CHAIN, tables::CHAIN),
            (exports::ENTRIES, tables::ENTRIES),
            (exports::RAW, tables::RAW),
            (exports::ON_INIT, tables::ON_INIT),
            (exports::ON_LOADED, tables::ON_LOADED),
        ] {
            ex.export(name, ExportKind::Table, t);
        }
        ex.export(exports::N_INIT, ExportKind::Global, ni);
        ex.export(exports::N_LOADED, ExportKind::Global, nl);
    }
    module.section(&ex);
    let mut elems = ElementSection::new();
    // Contiguous runs of table slots share a segment.
    let mut run: Vec<u32> = Vec::new();
    let mut run_start = 0;
    let flush = |elems: &mut ElementSection, start: u32, run: &mut Vec<u32>| {
        if !run.is_empty() {
            elems.active(Some(0), &ConstExpr::i32_const(start as i32), Elements::Functions(run.clone().into()));
            run.clear();
        }
    };
    for (&slot, &f) in &elements {
        if run.is_empty() || slot != run_start + run.len() as u32 {
            flush(&mut elems, run_start, &mut run);
            run_start = slot;
        }
        run.push(f);
    }
    flush(&mut elems, run_start, &mut run);
    if !ctx.declared.is_empty() {
        let declared: Vec<u32> = ctx.declared.iter().copied().collect();
        elems.declared(Elements::Functions(declared.into()));
    }
    if !native_entries.is_empty() {
        elems.active(Some(ctx.native_table), &ConstExpr::i32_const(1), Elements::Functions(native_entries.clone().into()));
    }
    if let Some(ct) = ctx.cand_table {
        elems.active(Some(ct), &ConstExpr::i32_const(0), Elements::Functions(cand_entries.clone().into()));
    }
    if !entries_raw.is_empty() {
        let entries: Vec<u32> = entries_raw.iter().map(|e| e.0).collect();
        let raws: Vec<u32> = entries_raw.iter().map(|e| e.1).collect();
        elems.active(Some(tables::ENTRIES), &ConstExpr::i32_const(0), Elements::Functions(entries.into()));
        elems.active(Some(tables::RAW), &ConstExpr::i32_const(0), Elements::Functions(raws.into()));
    }
    module.section(&elems);
    let mut code = CodeSection::new();
    for (_, b) in &bodies {
        code.function(b);
    }
    module.section(&code);
    let mut data = DataSection::new();
    if let Some(bd) = &ctx.binding_data {
        data.active(0, &ConstExpr::i32_const(bd.base as i32), bd.bytes.iter().copied());
    }
    let mut aux = Vec::new();
    for &(i, si, addr) in &ctx.layout.aux.clone() {
        let fa = |input: usize, r: &crate::object::Reloc| -> Result<u32> {
            // A cell of a native flow's pointer table holds its handle.
            if let Some(&h) = ctx.native.data.get(&(input, r.offset)) {
                return Ok(h);
            }
            let sym = r.symbol;
            if let Some(a) = ctx.mod_of[input].and_then(|m| ctx.mod_func_addr(m, input, sym)) {
                return Ok(a);
            }
            let s = &ctx.inputs[input].obj.symbols[sym as usize];
            let n = match classify_name(&s.name) {
                NameClass::Guest(n) | NameClass::SignatureThunk { target: n } => n,
                NameClass::MainWrapper => bail!("main wrapper"),
            };
            ctx.map.resolve(&ctx.inputs[input].container, n).map(|r| r.addr).context("function without address")
        };
        let bytes = ctx.layout.bytes_of(&ctx.view, map, i, si, &fa)?;
        data.active(0, &ConstExpr::i32_const((spec.window_base + (addr & WINDOW_MASK)) as i32), bytes);
        aux.push((inputs[i].label.clone(), inputs[i].obj.symbols[si as usize].name.clone(), addr));
    }
    module.section(&data);
    let mut fnames = NameMap::new();
    names.sort_by_key(|(i, _)| *i);
    for (i, n) in &names {
        fnames.append(*i, n);
    }
    let mut ns = NameSection::new();
    ns.functions(&fnames);
    module.section(&ns);
    module.section(&CustomSection { name: "psxw.abi".into(), data: psxw_abi::ABI_VERSION.to_le_bytes().to_vec().into() });
    let matched = ctx.layout.defined.values().filter(|p| p.how == crate::layout::How::Matched).count();
    let mut wasm = module.finish();
    if spec.debug_info {
        debug_info(&ctx, &moved, &mut wasm)?;
    }
    ensure!(
        ctx.unresolved.is_empty(),
        "{} generated calls go to addresses where no container defines a function:\n  {}",
        ctx.unresolved.len(),
        ctx.unresolved.iter().cloned().collect::<Vec<_>>().join("\n  ")
    );
    Ok(Linked {
        wasm,
        aux,
        matched,
        abi_mismatches: ctx.abi_mismatches.iter().cloned().collect(),
        references: ctx.references.clone(),
        native: ctx.native.report.clone(),
    })
}

/// A call from game input `input` to function symbol `symbol` that enters a
/// lifted translation directly, so it can pass native handles where the
/// lifter proved the argument registers' use (plans/dispatch-binding B):
/// a fixed target (as [`native_target`]), the lift tier, no hook chain or
/// wrapper in front of its translation. Each C argument lands where the
/// C → o32 call places it.
fn native_transport(ctx: &Ctx, input: usize, symbol: u32, sig: &FuncType) -> Option<crate::native::Transport> {
    use crate::native::{ArgFate, Identity, LiftedParam, Target};
    let inp = &ctx.inputs[input];
    let NameClass::Guest(name) = classify_name(&inp.obj.symbols[symbol as usize].name) else { return None };
    if crate::native::local_helper(ctx.map, inp, symbol).is_some() {
        return None;
    }
    let Target::Fixed { id: Identity::Guest { container, addr }, .. } = native_target(ctx, input, symbol) else { return None };
    let Some(&Tier::Lift { input: li, func: lf }) = ctx.spec.tiers.get(&(container.clone(), addr)) else { return None };
    let entry = ctx.body[&(li, lf)];
    if ctx.guest[&(li, lf)] != entry || ctx.heads.keys().any(|(c, a, _)| *c == container && *a == addr) {
        return None;
    }
    let params = ctx.spec.lifted_params.get(&(container.clone(), addr))?;
    let proto = inp.protos.get(name);
    let (kinds, variadic) = marshal::param_kinds(sig, proto);
    let calls = proto.map_or(&[][..], |p| &p.va_calls);
    let (words, _) = marshal::call_words(&kinds, variadic, calls).ok()?;
    let args = (0..sig.params.len() as u32)
        .map(|i| {
            let reg = (0..4u8).find(|&k| words.get(k as usize) == Some(&marshal::Word::Param(i)));
            match reg.and_then(|k| params.get(&k).map(|p| (k, p))) {
                Some((reg, LiftedParam::Native { jalrs, returned })) => ArgFate::Native { reg, jalrs: jalrs.clone(), returned: *returned },
                Some((reg, LiftedParam::Refused(r, why))) => ArgFate::Refused(*r, format!("a{reg}: {why}")),
                None => ArgFate::Escape,
            }
        })
        .collect();
    Some(crate::native::Transport { entry, callee: format!("{container} 0x{addr:08X}"), args })
}

/// The target of a function reference symbol `symbol` of game input
/// `input`, as the linker binds it (plans/dispatch-binding B). Fixed: a
/// main-image function outside every placement and overlay collision
/// (nothing else is ever bound at its address), or a source-only C helper.
fn native_target(ctx: &Ctx, input: usize, symbol: u32) -> crate::native::Target {
    use crate::native::{Identity, Reason, Target};
    let inp = &ctx.inputs[input];
    let s = &inp.obj.symbols[symbol as usize];
    let name = match classify_name(&s.name) {
        NameClass::Guest(n) | NameClass::SignatureThunk { target: n } => n,
        NameClass::MainWrapper => return Target::Guest(Reason::MissingUses, "clang's main wrapper".into()),
    };
    let Some(r) = ctx.map.resolve(&inp.container, name) else {
        return match crate::native::helper_function(ctx.map, inp, symbol).filter(|f| ctx.guest.contains_key(&(input, *f))) {
            Some(f) => Target::Fixed {
                id: Identity::Symbol { container: inp.container.clone(), tu: inp.label.clone(), symbol: name.to_string() },
                tier: "C helper".into(),
                evidence: "source-only, called only from its own object".into(),
                helper: Some((input, f)),
            },
            None => Target::Guest(Reason::MissingUses, format!("{name} has no address and isn't a source-only helper here (an alias, or defined elsewhere)")),
        };
    };
    let a = r.addr;
    if ctx.covered(a) {
        return Target::Guest(Reason::LateBinding, format!("0x{a:08X} is a changing slot: a guest pointer through its explicit binding"));
    }
    match ctx.home(&inp.container, a) {
        Some(Some(c)) if c == ctx.spec.main => match ctx.spec.tiers.get(&(c.clone(), a)) {
            Some(t) => {
                let tier = match t {
                    Tier::C { .. } => "C",
                    Tier::Lift { .. } => "lift",
                    Tier::Adapter(_) => "adapter",
                };
                let hooked = if ctx.heads.contains_key(&(c.clone(), a, None)) { " through its hook chain" } else { "" };
                Target::Fixed {
                    id: Identity::Guest { container: c, addr: a },
                    tier: format!("{tier}{hooked}"),
                    evidence: format!("boot image, no placement or overlay at the address; name resolved {:?}", r.via),
                    helper: None,
                }
            }
            None => Target::Guest(Reason::UnstableDependency, format!("0x{a:08X} has no compiled implementation")),
        },
        Some(Some(c)) => Target::Guest(Reason::UnstableDependency, format!("0x{a:08X} is in {c}, an image without a placement: no fixed binding")),
        _ => Target::Guest(Reason::UnstableDependency, format!("0x{a:08X} is in no image's code")),
    }
}

/// The inputs' DWARF, for where the guest passes put their code
/// ([`crate::dwarf`]), appended to `wasm`.
fn debug_info(ctx: &Ctx, moved: &HashMap<(usize, u32), Vec<(u32, u32)>>, wasm: &mut Vec<u8>) -> Result<()> {
    use wasm_encoder::Section;
    let starts = crate::dwarf::body_starts(wasm)?;
    let ends = crate::dwarf::opcode_ends(wasm)?;
    let mut by_input: BTreeMap<usize, Vec<crate::dwarf::FuncMap>> = BTreeMap::new();
    for (&(i, f), ops) in moved {
        let obj = &ctx.inputs[i].obj;
        let out = ctx.body[&(i, f)] - ctx.nimports;
        by_input.entry(i).or_default().push(crate::dwarf::FuncMap {
            from: (obj.funcs[f as usize].body.start - obj.code_start) as u32,
            to: starts[out as usize],
            ops: ops.clone(),
        });
    }
    let mut dwarf = crate::dwarf::Dwarf::new();
    for (i, funcs) in by_input {
        let code = crate::dwarf::CodeMap::new(funcs).exclude_expansions(&ends);
        let (view, map, layout) = (&ctx.view, ctx.map, &ctx.layout);
        let mut data_addr = |sym: u32| layout.data_addr(view, map, i, sym).ok();
        let (sp, mod_sp, is_mod) = (ctx.sp, ctx.mod_sp, ctx.mod_of[i].is_some());
        let obj = &ctx.inputs[i].obj;
        let mut global = |sym: u32| match obj.symbols.get(sym as usize).map(|s| s.name.as_str()) {
            Some("__stack_pointer") => Some(if is_mod { mod_sp } else { sp }),
            _ => None,
        };
        dwarf.add_object(obj, &code, &mut data_addr, &mut global).with_context(|| format!("{}: debug info", ctx.inputs[i].label))?;
    }
    for (name, data) in dwarf.finish()? {
        CustomSection { name: name.into(), data: data.into() }.append_to(wasm);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::abi_differs;
    use psxw_cc::protos::{Kind, Proto};

    fn proto(params: Vec<Kind>, variadic: bool) -> Proto {
        Proto { name: "f".into(), defined: false, ret: Kind::I32, params, variadic, va_calls: Vec::new() }
    }

    #[test]
    fn abi_differences() {
        let by_val = Kind::ByVal { size: 4, align: 2 };
        // A 4-byte struct by value against the word it occupies in o32.
        assert!(abi_differs(&proto(vec![Kind::Ptr, by_val], false), &proto(vec![Kind::Ptr, Kind::I32], false)));
        // Narrow integers and pointers pass alike; an unprototyped
        // declaration says nothing.
        assert!(!abi_differs(&proto(vec![Kind::I16 { signed: true }], false), &proto(vec![Kind::I32], false)));
        assert!(!abi_differs(&proto(vec![Kind::I32], false), &proto(vec![Kind::Ptr], false)));
        assert!(!abi_differs(&proto(vec![], true), &proto(vec![by_val], false)));
        // Variadic on one side only.
        assert!(abi_differs(&proto(vec![Kind::Ptr], true), &proto(vec![Kind::Ptr, Kind::I32], false)));
    }
}
