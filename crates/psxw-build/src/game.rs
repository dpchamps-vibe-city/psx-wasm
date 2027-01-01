//! `psxw build <game>`: the guest module from every container (decompiled
//! C, generated C, adapter bindings), merged with `runtime.wasm` into
//! `out/<game>/game.wasm`.

use anyhow::{Context as _, Result, bail, ensure};
use psxw_cc::protos::Proto;
use psxw_inputs::Workspace;
use psxw_inputs::boundary::{Boundary, Policy};
use psxw_inputs::identity::SigDb;
use psxw_lift::program::Source;
use psxw_link::game::{GameSpec, Tier};
use psxw_link::mods::ModSpec;
use psxw_link::object::{NameClass, SymbolKind, WasmObject, classify_name};
use psxw_link::{Gcc, Input};
use rayon::prelude::*;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// 2: `binding`, the explicit-binding plan and remaining legacy dispatch.
/// 3: `binding.native`, native references and their flows.
pub const SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Clone)]
pub struct Options {
    pub game: String,
    /// Trap on guest accesses to the I/O window.
    pub debug_io: bool,
    /// Loop iterations between safepoints.
    pub budget: u32,
    /// Compile the C with UBSan in trap mode (`game-ubsan.wasm`).
    pub ubsan: bool,
    /// SDK libraries (`libpad`, …) built from their original code instead
    /// of adapters, with I/O-window accesses routed to the runtime
    /// (`game-orig-<libs>.wasm`, for adapter conformance).
    pub original: Vec<String>,
    /// More functions, by name, whose entries count in the run report
    /// (`probe.<addr>`), besides the manifest's main loop.
    pub probes: Vec<String>,
    /// Mods to link in (plans/M11), as psxw-modkit planned them.
    pub mods: Option<ModPlan>,
    /// A moddable base (plans/M11 phase 2): every function a mod can hook
    /// checks a hook slot that mods loaded at run time fill
    /// (`game-moddable.wasm`).
    pub moddable: bool,
    /// A debug build (D53, `game-debug.wasm`): the C with DWARF, the window
    /// at psxw-abi `DEBUG_WINDOW_BASE` so a debugger's addresses are the
    /// game's, merged without binaryen.
    pub debug: bool,
    /// Chips forced onto their register-level devices (D59; `all` for
    /// every chip): the fallback, and level 4 of conformance
    /// (`game-device-<chips>.wasm`).
    pub device: Vec<String>,
    /// More functions, by name, built at their translated tier besides the
    /// manifest's `[tier]` pins (`game-lift-<names>.wasm`): a moddable base
    /// whose slot for one is o32 instead of C-typed (plans/M12).
    pub lift: Vec<String>,
}

/// What the modkit links into a build (plans/M11).
#[derive(Debug, Clone, Default)]
pub struct ModPlan {
    /// Where the build's outputs go, instead of `out/<game>/`.
    pub out: PathBuf,
    /// Mod objects; `spec` indexes them from 0.
    pub inputs: Vec<Input>,
    pub spec: ModSpec,
}

impl Options {
    pub fn new(game: &str) -> Self {
        Self {
            game: game.into(),
            debug_io: false,
            budget: 1000,
            ubsan: false,
            original: vec![],
            probes: vec![],
            mods: None,
            moddable: false,
            debug: false,
            lift: vec![],
            device: vec![],
        }
    }

    /// The output name's suffix: `-ubsan`, `-orig-libpad+libetc`.
    pub fn suffix(&self) -> String {
        let mut s = String::new();
        if !self.original.is_empty() {
            s += &format!("-orig-{}", self.original.join("+"));
        }
        if !self.device.is_empty() {
            s += &format!("-device-{}", self.device.join("+"));
        }
        if self.ubsan {
            s += "-ubsan";
        }
        if !self.probes.is_empty() {
            s += "-probed";
        }
        if self.moddable {
            s += "-moddable";
        }
        if !self.lift.is_empty() {
            s += &format!("-lift-{}", self.lift.join("+"));
        }
        if self.debug {
            s += "-debug";
        }
        s
    }
}

/// UBSan in trap mode: each check is an `unreachable`, located by the
/// trap's backtrace. (Signed overflow is defined under `-fwrapv`.)
pub const UBSAN_FLAGS: &[&str] = &["-fsanitize=undefined", "-fsanitize-trap=undefined", "-fno-sanitize=function"];

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub schema_version: u32,
    pub game: String,
    pub commit: String,
    /// Objects with adapters whose identity isn't validated (their
    /// functions were translated instead).
    pub unvalidated_objects: Vec<String>,
    /// SDK functions in adapter-policy libraries that touch hardware
    /// themselves but have no adapter; none is reachable from guest code
    /// (that fails the build).
    pub hardware_unbound: Vec<String>,
    /// Functions whose C is `void` but whose result C callers use: they
    /// run translated (`void_results`).
    pub void_results: Vec<String>,
    /// C calls whose declaration differs from the callee's definition in
    /// C-level kinds but not in wasm types (a struct by value against a
    /// scalar, say): routed through o32, which converts as the PS1 does.
    pub abi_mismatches: Vec<String>,
    /// Each chip the game drives (D59): native through its adapters, or
    /// emulated on its device, and why.
    pub chips: BTreeMap<String, ChipMode>,
    /// One line: the emulated chips (`emulated: cd, mdec; 2 of 6 chips`).
    pub emulated: String,
    /// Functions per tier.
    pub tiers: BTreeMap<String, usize>,
    /// Per container and tier.
    pub by_container: BTreeMap<String, BTreeMap<String, usize>>,
    pub adapters: Vec<String>,
    pub overlay_addresses: usize,
    /// Explicit bindings (plans/dispatch-binding A): placements, rules,
    /// slots, entries per reference category, and the legacy consumers.
    pub binding: crate::binding::Report,
    pub aux_symbols: usize,
    pub matched_rodata: usize,
    pub debug_io: bool,
    pub guest_bytes: usize,
    pub game_bytes: usize,
    pub wasm: String,
    /// The unmerged guest module (the browser's dev mode).
    pub guest: String,
}

/// How a chip runs in a build (D59).
#[derive(Debug, Clone, Serialize)]
pub struct ChipMode {
    pub native: bool,
    /// Why it is emulated; empty when native.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub why: String,
}

impl ChipMode {
    /// The one-line summary of a build's chips.
    pub fn summary(chips: &BTreeMap<String, ChipMode>) -> String {
        let emulated: Vec<&str> = chips.iter().filter(|(_, m)| !m.native).map(|(c, _)| c.as_str()).collect();
        if emulated.is_empty() {
            format!("emulated: none; 0 of {} chips", chips.len())
        } else {
            format!("emulated: {}; {} of {} chips", emulated.join(", "), emulated.len(), chips.len())
        }
    }
}

/// The `-all` minus features clang and rustc don't emit and hosts may lack.
const FEATURES: &[&str] = &[
    "--enable-bulk-memory",
    "--enable-bulk-memory-opt",
    "--enable-sign-ext",
    "--enable-mutable-globals",
    "--enable-nontrapping-float-to-int",
    "--enable-multivalue",
    "--enable-reference-types",
    "--enable-call-indirect-overlong",
    "--enable-exception-handling",
];

fn run(cmd: &mut Command) -> Result<()> {
    let out = cmd.output().with_context(|| format!("running {cmd:?}"))?;
    if !out.status.success() {
        bail!("{:?} failed:\n{}", cmd.get_program(), String::from_utf8_lossy(&out.stderr));
    }
    Ok(())
}

pub fn validate(wasm: &[u8]) -> Result<()> {
    let features = wasmparser::WasmFeatures::default();
    wasmparser::Validator::new_with_features(features).validate_all(wasm)?;
    Ok(())
}

pub fn out_dir(ws: &Workspace, game: &str) -> PathBuf {
    ws.out_dir().join(game)
}

pub fn build(ws: &Workspace, opts: &Options) -> Result<(Report, PathBuf)> {
    let prep = prepare(ws, opts)?;
    finish(ws, opts, prep)
}

/// Everything about a build up to the link: the inputs, each function's
/// tier, the translations.
pub struct Prepared {
    pub inputs: psxw_lift::run::Inputs,
    pub commit: String,
    runtime_path: PathBuf,
    adapters: Vec<String>,
    pub link_inputs: Vec<Input>,
    pub tiers: BTreeMap<(String, u32), Tier>,
    pub translations: Vec<psxw_lift::Translation>,
    /// Functions the translator expands into their translated callers.
    pub expanded: BTreeSet<(String, u32)>,
    /// Each C definition's census object: (container, object stem).
    pub c_objects: BTreeMap<(String, u32), (String, String)>,
    /// Adapter names, by adapter id.
    pub adapter_names: Vec<String>,
    /// What GCC did that C inputs are linked to reproduce.
    pub gcc: Gcc,
    chips: BTreeMap<String, ChipMode>,
    unvalidated: BTreeSet<String>,
    hardware: Vec<Unbound>,
    void_used: BTreeSet<(String, u32)>,
    overlays: BTreeMap<u32, Vec<(String, Vec<(u32, u32)>)>>,
    binding: crate::binding::Report,
    spec: GameSpec,
    /// Functions that switch threads (wasm names), seeding Asyncify.
    switches: BTreeSet<String>,
}

impl Prepared {
    /// The explicit-binding plan for this build, if any.
    pub fn binding(&self) -> Option<&psxw_link::binding::Binding> {
        self.spec.binding.as_ref()
    }
}

/// A build's inputs and tiers.
pub fn prepare(ws: &Workspace, opts: &Options) -> Result<Prepared> {
    // A debug build can be a moddable base (script mods, D56); mods linked
    // in would need building for its window.
    ensure!(!opts.debug || (!opts.ubsan && opts.mods.is_none()), "a debug build doesn't combine with --ubsan or linked-in mods yet");
    // Compile and check all C inputs before the lift tier consumes them.
    // Run the full census: an existing obj directory may be only a partial run.
    let census = psxw_census::Options {
        game: opts.game.clone(), only: None, probe: !ws.game(&opts.game)?.ci.census_no_probe, only_header: None,
    };
    let (report, json) = psxw_census::run(ws, &census)?;
    ensure!(report.verdict.pass, "census failed: {}; see {}", report.verdict.failures.join("; "), json.display());
    eprintln!("build: census passed ({})", json.display());

    // Incremental: cheap when the runtime hasn't changed.
    let runtime_path = crate::runtime::build(ws)?;
    let runtime = std::fs::read(&runtime_path)?;
    let adapters = crate::runtime::adapters(&runtime)?;
    // One adapter per SDK function, the same code in every game (D59): a
    // name twice in the runtime's table is a per-game variant.
    let mut names = BTreeSet::new();
    if let Some(dup) = adapters.iter().find(|n| !names.insert(n.as_str())) {
        bail!("the runtime has two adapters named {dup}: adapters are one per SDK function, the same in every game (D59)");
    }

    let mut inputs = psxw_lift::run::load(ws, &opts.game)?;
    let commit = inputs.commit.clone();
    eprintln!("build: {} @ {}", opts.game, &commit[..7]);

    // The SDK boundary (M8): policy per library and object; adapters bind
    // only to objects they are validated for.
    let boundary = match &inputs.manifest.game.boundary {
        Some(p) => Boundary::load(&ws.root.join(p))?,
        None => Boundary::default(),
    };
    // Every library the game places needs a policy (M13): an unknown one
    // must not silently default to adapters.
    let unknown = boundary.unknown(inputs.map.containers.iter().flat_map(|c| &c.sdk).filter(|p| p.is_text()).map(|p| p.member.as_str()));
    if !unknown.is_empty() {
        let list: Vec<String> = unknown.iter().map(|(l, n)| format!("{l} ({n} objects)")).collect();
        bail!(
            "SDK libraries placed in the game have no policy in {}:\n  {}\n(add a [library.<name>] entry)",
            inputs.manifest.game.boundary.as_deref().map_or("the boundary".into(), |p| p.display().to_string()),
            list.join("\n  ")
        );
    }
    let runtime_devices = crate::runtime::devices(&runtime)?;
    let db = SigDb::pinned(ws)?;
    let identity = psxw_inputs::identity::identify(&opts.game, &inputs.map, &inputs.originals, &db);
    let keys: BTreeMap<&str, &str> =
        identity.identities.iter().filter_map(|i| Some((i.member.as_str(), i.key.as_deref()?))).collect();
    let validated: BTreeSet<(&str, &str)> = sdk_psyq::validated::VALIDATED.iter().copied().collect();
    let (translations, _, _, _, inline) = psxw_lift::run::translate(&mut inputs);
    // Chips (D59): each runs native through its members' adapters, or
    // emulated on its device, decided for the whole chip.
    let adapter_names: BTreeSet<&str> = adapters.iter().map(String::as_str).collect();
    let bound = |m: &str, name: &str| adapter_names.contains(name) && keys.get(m).is_some_and(|k| validated.contains(&(m, *k)));
    let forced = |c: &str| opts.device.iter().any(|d| d == c || d == "all");
    if let Some(d) = opts.device.iter().find(|d| *d != "all" && !boundary.chips().contains_key(d.as_str())) {
        bail!("--device {d}: the boundary has no chip of that name ({})", boundary.chips().keys().cloned().collect::<Vec<_>>().join(", "));
    }
    // What SDK functions touch, including through register pointers in
    // data (`psxw sdk scan`), besides the translator's own facts.
    let reach = match &inputs.manifest.game.sdk {
        Some(s) => psxw_inputs::boundary::Reach::load(&ws.root, s)?,
        None => Default::default(),
    };
    let touches = |t: &psxw_lift::Translation| {
        !t.facts.io.is_empty()
            || !t.facts.kernel.is_empty()
            || inputs.map.sdk_at(&t.func.container, t.func.addr).is_some_and(|p| !reach.at(&p.member, t.func.addr - p.vram.start).is_empty())
    };
    let mut chips: BTreeMap<String, ChipMode> = BTreeMap::new();
    for chip in boundary.chips().keys() {
        let in_chip = |m: &str| boundary.chip_of(m) == Some(chip.as_str()) && boundary.policy(m) == Some(Policy::AdapterOrDevice);
        if !translations.iter().any(|t| inputs.map.sdk_at(&t.func.container, t.func.addr).is_some_and(|p| in_chip(&p.member))) {
            continue;
        }
        let why = if forced(chip) {
            Some("forced by --device".to_string())
        } else {
            chip_decision(&inputs.map, &translations, &in_chip, &bound, &adapter_names, &touches)
        };
        if let Some(w) = &why {
            eprintln!("build: {chip} is emulated: {w}");
        }
        chips.insert(chip.clone(), ChipMode { native: why.is_none(), why: why.unwrap_or_default() });
    }
    eprintln!("build: {}", ChipMode::summary(&chips));
    let fell_back: Vec<String> = inputs
        .manifest
        .chips
        .native
        .iter()
        .filter(|c| !forced(c))
        .filter_map(|c| match chips.get(c) {
            Some(m) if !m.native => Some(format!("{c}: {}", m.why)),
            Some(_) => None,
            None => Some(format!("{c}: the game places none of its members")),
        })
        .collect();
    ensure!(fell_back.is_empty(), "chips game.toml [chips] expects native are emulated:\n  {}", fell_back.join("\n  "));
    // Libraries built from their original code on request.
    let original_libs: BTreeSet<&str> = opts.original.iter().map(String::as_str).collect();
    let lib_of = |m: &str| m.split('/').next().unwrap_or(m).to_string();
    let native_chips: BTreeSet<String> = chips.iter().filter(|(_, m)| m.native).map(|(c, _)| c.clone()).collect();
    let policy_of = |member: &str| -> Policy {
        match boundary.policy(member) {
            Some(Policy::AdapterOrDevice) => {
                let native = boundary.chip_of(member).is_some_and(|c| native_chips.contains(c));
                if native && !original_libs.contains(lib_of(member).as_str()) { Policy::Adapter } else { Policy::Device }
            }
            p => p.unwrap_or(Policy::Adapter),
        }
    };
    // Members whose original code runs over the devices.
    let is_device = |member: &str| policy_of(member) == Policy::Device || original_libs.contains(lib_of(member).as_str());
    let device_libs: BTreeSet<String> =
        inputs.map.containers.iter().flat_map(|c| &c.sdk).filter(|p| p.is_text() && is_device(&p.member)).map(|p| lib_of(&p.member)).collect();
    if let Some(l) = device_libs.iter().find(|l| !runtime_devices.contains(*l)) {
        bail!("{l} runs as original code over the devices here, but the runtime has no device support for it");
    }
    let expanded: BTreeSet<(String, u32)> = inline
        .keys()
        .filter_map(|k| {
            let (c, a) = k.split_once(' ')?;
            Some((c.to_string(), psxw_inputs::parse_u32(a)?))
        })
        .collect();
    let lift_dir = psxw_lift::run::out_dir(ws, &inputs);

    // C inputs: every census object with its prototype facts.
    let mut clang = psxw_cc::Clang::new(ws.clang()?, lift_dir.clone(), vec![], vec![], &lift_dir)?;
    clang.reference(&inputs.manifest.reference.cc1flags);
    let gcc = Gcc {
        division: psxw_difftest::division_convention(&translations),
        builtin_memcpy: !inputs.manifest.reference.cc1flags.iter().any(|f| f == "-fno-builtin"),
        main_calls_main: true,
    };
    let mut objs: Vec<(String, PathBuf)> = Vec::new();
    for c in &inputs.map.containers {
        let Ok(rd) = std::fs::read_dir(inputs.census_obj.join(&c.id)) else { continue };
        let mut v: Vec<PathBuf> =
            rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|e| e == "o")).collect();
        v.sort();
        objs.extend(v.into_iter().map(|p| (c.id.clone(), p)));
    }
    let ubsan_dir = out_dir(ws, &opts.game).join("ubsan");
    // The manifest's documented reports, as a clang ignore list; objects
    // older than it are rebuilt.
    let ignorelist = ubsan_dir.join("ignorelist.txt");
    let mut ubsan_flags: Vec<String> = UBSAN_FLAGS.iter().map(|s| s.to_string()).collect();
    if opts.ubsan {
        std::fs::create_dir_all(&ubsan_dir)?;
        let text: String = inputs.manifest.ubsan.ignore.keys().map(|f| format!("fun:{f}\n")).collect();
        if std::fs::read_to_string(&ignorelist).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&ignorelist, &text)?;
        }
        ubsan_flags.push(format!("-fsanitize-ignorelist={}", ignorelist.display()));
    }
    let ubsan_flags: Vec<&str> = ubsan_flags.iter().map(String::as_str).collect();
    // Every object carries DWARF, the decomp's relative paths under
    // DEBUG_SOURCES' `source/game`: release and debug builds link the same
    // objects (D53), and only a debug build keeps the DWARF.
    let dwarf_flags = ["-g".to_string(), format!("-fdebug-compilation-dir={}", DEBUG_SOURCES[0])];
    let dwarf_flags: Vec<&str> = dwarf_flags.iter().map(String::as_str).collect();
    // GCC 2.95's call structure (D50): every non-inline function weak and
    // noinline, as GCC at -O2 left every call to one. Each call the
    // original makes is then a call here (a mod's hook sees it), and
    // clang's inlining doesn't decide where loops spend the safepoint
    // budget, so hooking a function doesn't change the game's timing.
    let calls_dir = out_dir(ws, &opts.game).join("calls");
    // Objects compiled with other flags are rebuilt.
    if opts.ubsan {
        psxw_cc::objects_compiled_with(&ubsan_dir, &ubsan_flags)?;
    } else {
        psxw_cc::objects_compiled_with(&calls_dir, &dwarf_flags)?;
    }
    // Declared binding operations and changing slots keep their call
    // boundary through clang.
    let boundaries = psxw_link::binding::Boundaries::new(inputs.manifest.dispatch.as_ref(), &inputs.map);
    let mut link_inputs: Vec<Input> = objs
        .par_iter()
        .map(|(c, o)| -> Result<Input> {
            let (dir, flags): (PathBuf, &[&str]) =
                if opts.ubsan { (ubsan_dir.join(c), &ubsan_flags) } else { (calls_dir.join(c), &dwarf_flags) };
            let keep = |n: &str| boundaries.keeps(&inputs.map, c, n);
            c_input(&clang, c, o, &dir, flags, opts.ubsan.then_some(ignorelist.as_path()), gcc, &keep)
        })
        .collect::<Result<_>>()?;

    // C definitions by (container, address).
    let mut c_defs: BTreeMap<(String, u32), (usize, u32)> = BTreeMap::new();
    let mut c_objects: BTreeMap<(String, u32), (String, String)> = BTreeMap::new();
    for (i, inp) in link_inputs.iter().enumerate() {
        for s in inp.obj.symbols.iter().filter(|s| s.kind == SymbolKind::Function && s.defined) {
            let NameClass::Guest(n) = classify_name(&s.name) else { continue };
            let Some(r) = inputs.map.resolve(&inp.container, n) else { continue };
            let Some(idx) = s.index else { continue };
            c_defs.entry((inp.container.clone(), r.addr)).or_insert((i, idx - inp.obj.num_imported_funcs()));
            let stem = objs[i].1.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            c_objects.entry((inp.container.clone(), r.addr)).or_insert((inp.container.clone(), stem));
        }
    }

    let void_used = void_results(&inputs.map, &inputs.originals, &link_inputs, &c_defs, &translations);
    if !void_used.is_empty() {
        eprintln!("build: {} void C functions whose result callers use run translated", void_used.len());
    }

    // Tiers.
    let pinned: BTreeSet<&str> = inputs
        .manifest
        .tier
        .iter()
        .filter(|(_, p)| p.tier == "lift")
        .map(|(n, _)| n.as_str())
        .chain(opts.lift.iter().map(String::as_str))
        .collect();
    // Supplied C an explicit build would otherwise replace needs a pin.
    let name_of = |k: &(String, u32)| translations.iter().find(|t| (&t.func.container, t.func.addr) == (&k.0, k.1)).map(|t| t.func.name.clone());
    let auto_lift = c_replaced(&void_used, &name_of, &pinned, inputs.manifest.dispatch.is_some())?;
    let adapter_id: BTreeMap<&str, u32> = adapters.iter().enumerate().map(|(i, n)| (n.as_str(), i as u32)).collect();
    let mut tiers: BTreeMap<(String, u32), Tier> = BTreeMap::new();
    let mut lifted = Vec::new();
    let mut unvalidated: BTreeSet<String> = BTreeSet::new();
    // Supplied C is the implementation even where its original doesn't
    // translate.
    let untranslated_c = untranslated(&inputs.program, c_defs.keys(), &translations);
    for (f, t) in translations.iter().map(|t| (&t.func, Some(t))).chain(untranslated_c.iter().map(|f| (f, None))) {
        let key = (f.container.clone(), f.addr);
        let member = inputs.map.sdk_at(&f.container, f.addr).map(|p| p.member.as_str());
        let original = member.is_some_and(is_device);
        let policy = member.map(policy_of);
        let name = adapter_name(&inputs.map, f, &adapter_names);
        let adapter = adapter_id.get(name.as_str()).filter(|_| policy == Some(Policy::Adapter) && !original);
        let object_ok = member.is_some_and(|m| keys.get(m).is_some_and(|k| validated.contains(&(m, *k))));
        if let (Some(_), Some(m), false) = (adapter, member, object_ok) {
            unvalidated.insert(format!("{m} ({})", keys.get(m).unwrap_or(&"no identity key")));
        }
        let tier = if let (Some(&id), true) = (adapter, object_ok) {
            Tier::Adapter(id)
        } else if let (Some(&(input, func)), false) =
            (c_defs.get(&key), pinned.contains(f.name.as_str()) || auto_lift.contains(&key))
        {
            debug_assert!(f.sources.contains(&Source::Defined));
            Tier::C { input, func }
        } else {
            lifted.extend(t);
            continue;
        };
        tiers.insert(key, tier);
    }
    let hardware = hardware_unbound(&inputs.map, &policy_of, &translations, &tiers);
    if let Some(bad) = Some(hardware.iter().filter(|h| h.reachable).map(|h| h.to_string()).collect::<Vec<_>>()).filter(|v| !v.is_empty()) {
        bail!(
            "functions that touch hardware themselves are reachable from guest code with no validated adapter \
             (their objects need adapters, or a device policy):\n  {}",
            bad.join("\n  ")
        );
    }
    bios_calls(&out_dir(ws, &opts.game), &lifted)?;
    let switches = thread_switches(&lifted);
    link_lifted(ws, &lift_dir, &lifted, &mut link_inputs, &mut tiers)
        .with_context(|| format!("run `psxw lift {}`", opts.game))?;
    let mod_residency = false;
    let (binding_plan, overlays, binding) = crate::binding::dispatch(
        inputs.manifest.dispatch.as_ref(),
        &inputs.map,
        &inputs.program,
        &inputs.originals,
        &translations,
        &tiers,
        &link_inputs,
        mod_residency,
    )?;

    let spec = GameSpec {
        tiers: tiers.clone(),
        overlays: overlays.clone(),
        budget: opts.budget,
        debug_io: opts.debug_io || !opts.original.is_empty(),
        device_funcs: tiers
            .keys()
            .filter(|(c, a)| {
                inputs.map.sdk_at(c, *a).is_some_and(|p| is_device(&p.member))
            })
            .cloned()
            .collect(),
        main: inputs.map.main.clone(),
        min_pages: if opts.debug { psxw_abi::window_pages(psxw_abi::DEBUG_WINDOW_BASE) } else { 1024 },
        window_base: if opts.debug { psxw_abi::DEBUG_WINDOW_BASE } else { psxw_abi::WINDOW_BASE },
        debug_info: opts.debug,
        mods: None,
        // Every function a mod can hook, by (container, address): not the
        // ones the translator expands into its callers.
        slots: opts.moddable.then(|| tiers.keys().filter(|k| !expanded.contains(*k)).cloned().collect()),
        threads: !switches.is_empty(),
        binding: binding_plan,
        lifted_params: crate::binding::lifted_params(&translations, &tiers),
        probes: inputs
            .manifest
            .run
            .main_loop_symbol
            .iter()
            // libetc's VSync: the boot check counts the game's frame waits
            // (the SDK's own code runs it, D45, so no adapter counts them).
            .chain(std::iter::once(&"VSync".to_string()))
            .chain(&opts.probes)
            .filter_map(|n| {
                let r = inputs.map.resolve(&inputs.map.main, n)?;
                let c = r.container.clone().unwrap_or_else(|| inputs.map.main.clone());
                Some((c, r.addr))
            })
            .collect(),
    };
    Ok(Prepared {
        inputs,
        commit,
        runtime_path,
        adapter_names: adapters.clone(),
        adapters,
        gcc,
        link_inputs,
        tiers,
        translations,
        expanded,
        c_objects,
        chips,
        unvalidated,
        hardware,
        void_used,
        overlays,
        binding,
        spec,
        switches,
    })
}

/// Where a debug build's DWARF puts the C (D53): the decomp's sources
/// under the first, the generated C under the second. The paths are
/// relative, so a debugger resolves them against game.wasm's URL, and the
/// web bundle serves the files there ([`debug_source_roots`]).
pub const DEBUG_SOURCES: [&str; 2] = ["source/game", psxw_lift::run::DEBUG_SOURCE];

/// The directories [`DEBUG_SOURCES`] stand for: the decomp's snapshot and
/// the generated C.
pub fn debug_source_roots(ws: &Workspace, game: &str) -> Result<[(&'static str, PathBuf); 2]> {
    let inputs = psxw_lift::run::load(ws, game)?;
    let snap = psxw_inputs::snapshot::ensure(ws, &inputs.manifest.game.input, ws.game_pin(&inputs.manifest)?)?;
    Ok([(DEBUG_SOURCES[0], snap), (DEBUG_SOURCES[1], psxw_lift::run::out_dir(ws, &inputs))])
}

/// The link, the merge with the runtime, and the reports.
pub fn finish(ws: &Workspace, opts: &Options, prep: Prepared) -> Result<(Report, PathBuf)> {
    let Prepared {
        inputs,
        commit,
        runtime_path,
        adapters,
        mut link_inputs,
        tiers,
        translations,
        chips,
        unvalidated,
        hardware,
        void_used,
        overlays,
        mut binding,
        mut spec,
        switches,
        ..
    } = prep;
    // Mods: their objects after the game's.
    if let Some(plan) = &opts.mods {
        let base = link_inputs.len();
        link_inputs.extend(plan.inputs.iter().cloned());
        spec.mods = Some(plan.spec.clone().offset(base));
    }
    let rodata = psxw_link::layout::Rodata::new(&inputs.map, &inputs.originals);
    eprintln!("build: linking {} inputs", link_inputs.len());
    let linked = psxw_link::game::link(&inputs.map, Some(&rodata), &spec, &link_inputs)?;
    if !linked.abi_mismatches.is_empty() {
        eprintln!(
            "build: {} C calls declare their callee differently from its definition; they go through o32 (build.json abi_mismatches)",
            linked.abi_mismatches.len()
        );
    }
    validate(&linked.wasm).context("guest module fails validation")?;
    binding.references = linked.references.clone();
    binding.native = linked.native.clone();
    binding.native.devirtualized = crate::binding::devirtualized(&translations, &tiers);
    binding.native.lifted_carriers = crate::binding::lifted_carriers(&translations, &tiers);

    let dir = opts.mods.as_ref().map_or_else(|| out_dir(ws, &opts.game), |m| m.out.clone());
    std::fs::create_dir_all(&dir)?;
    let suffix = opts.suffix();
    let guest = dir.join(format!("guest{suffix}.wasm"));
    // The adapter table the guest's ids index, so a runtime swapped in
    // unmerged (the browser's dev mode) can be checked against it.
    let mut guest_bytes = if spec.threads { asyncify(ws, &dir, &linked.wasm, &switches, opts.debug)? } else { linked.wasm.clone() };
    {
        use wasm_encoder::Section;
        let data = adapters.join("\n").into_bytes();
        wasm_encoder::CustomSection { name: crate::runtime::ADAPTERS_SECTION.into(), data: data.into() }.append_to(&mut guest_bytes);
    }
    std::fs::write(&guest, &guest_bytes)?;
    let merged = dir.join("merged.wasm");
    let game = dir.join(format!("game{suffix}.wasm"));
    if opts.debug {
        // Binaryen can't carry DWARF through a merge: our own, then the
        // guest's DWARF to where the merge put its code.
        eprintln!("build: merging with {} (debug)", runtime_path.display());
        let m = psxw_link::merge::merge(&guest_bytes, &std::fs::read(&runtime_path)?)?;
        let mut dwarf = psxw_link::dwarf::Dwarf::new();
        dwarf.add_module(&psxw_link::dwarf::sections(&guest_bytes)?, &m.code)?;
        let mut bytes = m.wasm;
        for (name, data) in dwarf.finish()? {
            use wasm_encoder::Section;
            wasm_encoder::CustomSection { name: name.into(), data: data.into() }.append_to(&mut bytes);
        }
        std::fs::write(&game, &bytes)?;
    } else {
        eprintln!("build: merging with {}", runtime_path.display());
        run(Command::new(ws.tool("binaryen", "bin/wasm-merge")?)
            .args(FEATURES)
            .arg(&guest)
            .arg(psxw_abi::guest::MODULE)
            .arg(&runtime_path)
            .arg(psxw_abi::psx::MODULE)
            .arg("-g")
            .arg("-o")
            .arg(&merged))?;
        eprintln!("build: optimizing");
        optimize(ws, &merged, &game)?;
    }
    let mut bytes = std::fs::read(&game)?;
    validate(&bytes).context("game.wasm fails validation")?;
    check_abi(&bytes)?;
    // A moddable base names its slots and the game it is, for the loader.
    if let Some(slots) = &spec.slots {
        use wasm_encoder::Section;
        let mut lines = String::new();
        for (c, a) in slots {
            let flavour = match tiers.get(&(c.clone(), *a)) {
                Some(Tier::C { input, func }) => {
                    let o = &link_inputs[*input].obj;
                    let t = &o.types[o.funcs[*func as usize].ty as usize];
                    format!("c {}", psxw_link::mods::sig_text(t))
                }
                _ => "o32".to_string(),
            };
            lines += &format!("{c} 0x{a:08X} {flavour}\n");
        }
        wasm_encoder::CustomSection { name: psxw_link::game::exports::SLOTS_SECTION.into(), data: lines.into_bytes().into() }.append_to(&mut bytes);
        // Script mods (plans/M12) refuse to replace an adapter, and patch
        // an overlay's data once its first code words are resident.
        let tiers_text: String = slots
            .iter()
            .map(|k| match tiers.get(k) {
                Some(Tier::C { .. }) => "c\n",
                Some(Tier::Lift { .. }) => "lift\n",
                Some(Tier::Adapter(_)) => "adapter\n",
                None => "?\n",
            })
            .collect();
        wasm_encoder::CustomSection { name: psxw_link::game::exports::TIERS_SECTION.into(), data: tiers_text.into_bytes().into() }.append_to(&mut bytes);
        let identity = identity_json(ws, &inputs)?;
        let mut placements = serde_json::Map::new();
        if let Some(b) = &spec.binding {
            for (idx, pl) in b.placements.iter().enumerate() {
                let ranges: Vec<[String; 2]> = pl
                    .segments
                    .iter()
                    .map(|(file, vram)| {
                        let len = file.end.saturating_sub(file.start);
                        [format!("0x{:08X}", vram), format!("0x{:08X}", vram.wrapping_add(len))]
                    })
                    .collect();
                placements.insert(
                    pl.container.clone(),
                    serde_json::json!({ "id": pl.id, "index": idx, "ranges": ranges }),
                );
            }
        }
        let bindings_json = serde_json::json!({
            "schema_version": 1,
            "base": identity,
            "placements": placements,
        })
        .to_string();
        wasm_encoder::CustomSection {
            name: psxw_link::game::exports::BINDINGS_SECTION.into(),
            data: bindings_json.into_bytes().into(),
        }
        .append_to(&mut bytes);
        wasm_encoder::CustomSection { name: psxw_link::mods::GAME_SECTION.into(), data: identity.into_bytes().into() }.append_to(&mut bytes);
        std::fs::write(&game, &bytes)?;
        validate(&bytes).context("game.wasm fails validation")?;
    }

    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_container: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    let mut bound: BTreeSet<String> = BTreeSet::new();
    for ((c, a), t) in &tiers {
        let k = match t {
            Tier::C { .. } => "c",
            Tier::Lift { .. } => "lift",
            Tier::Adapter(id) => {
                bound.insert(adapters[*id as usize].clone());
                let _ = a;
                "adapter"
            }
        };
        *counts.entry(k.into()).or_default() += 1;
        *by_container.entry(c.clone()).or_default().entry(k.into()).or_default() += 1;
    }
    let report = Report {
        schema_version: SCHEMA_VERSION,
        game: opts.game.clone(),
        commit,
        unvalidated_objects: unvalidated.into_iter().collect(),
        emulated: ChipMode::summary(&chips),
        chips,
        hardware_unbound: hardware.iter().map(|h| h.to_string()).collect(),
        void_results: void_used.iter().map(|(c, a)| format!("{c} {a:#010x}")).collect(),
        abi_mismatches: linked.abi_mismatches.clone(),
        tiers: counts,
        by_container,
        adapters: bound.into_iter().collect(),
        overlay_addresses: overlays.len(),
        binding,
        aux_symbols: linked.aux.len(),
        matched_rodata: linked.matched,
        debug_io: opts.debug_io || !opts.original.is_empty(),
        guest_bytes: linked.wasm.len(),
        game_bytes: bytes.len(),
        wasm: game.display().to_string(),
        guest: guest.display().to_string(),
    };
    let tier_list: Vec<serde_json::Value> = tiers
        .iter()
        .map(|((c, a), t)| {
            let name = translations
                .iter()
                .find(|x| x.func.container == *c && x.func.addr == *a)
                .map_or_else(String::new, |x| x.func.name.clone());
            serde_json::json!({
                "container": c,
                "addr": format!("0x{a:08X}"),
                "name": name,
                "tier": match t { Tier::C { .. } => "c", Tier::Lift { .. } => "lift", Tier::Adapter(_) => "adapter" },
                "sdk": inputs.map.sdk_at(c, *a).map(|p| p.member.clone()),
            })
        })
        .collect();
    std::fs::write(dir.join(format!("tiers{suffix}.json")), serde_json::to_string_pretty(&tier_list)?)?;
    let json = dir.join(format!("build{suffix}.json"));
    std::fs::write(&json, serde_json::to_string_pretty(&report)?)?;
    let _ = std::fs::remove_file(&merged);
    Ok((report, json))
}

/// The game's identity, as mods record it: its id and its files' hashes.
pub fn identity_json(ws: &Workspace, inputs: &psxw_lift::run::Inputs) -> Result<String> {
    let pin = ws.game_pin(&inputs.manifest)?;
    let containers: BTreeMap<&str, Option<&str>> = inputs.map.containers.iter().map(|c| (c.id.as_str(), c.sha1.as_deref())).collect();
    Ok(serde_json::to_string(&serde_json::json!({
        "game": inputs.manifest.game.id,
        "exe_sha256": pin.disc.as_ref().map(|d| d.exe_sha256.clone()),
        "containers": containers,
    }))?)
}

/// `game.wasm` must export the entry points the host calls and import only
/// the host interface.
fn check_abi(wasm: &[u8]) -> Result<()> {
    let mut exports = BTreeSet::new();
    for p in wasmparser::Parser::new(0).parse_all(wasm) {
        match p? {
            wasmparser::Payload::ImportSection(r) => {
                for i in r.into_imports() {
                    let i = i?;
                    if i.module != psxw_abi::host::MODULE {
                        bail!("game.wasm still imports {}.{}: unresolved by the merge", i.module, i.name);
                    }
                }
            }
            wasmparser::Payload::ExportSection(r) => {
                for e in r {
                    exports.insert(e?.name.to_string());
                }
            }
            _ => {}
        }
    }
    use psxw_abi::exports as x;
    for need in [x::MEMORY, x::ABI_VERSION, x::BOOT, x::ALLOC, x::RAM_HASH, x::EXECUTE] {
        if !exports.contains(need) {
            bail!("game.wasm doesn't export {need}");
        }
    }
    Ok(())
}

/// The name an adapter binds `f` by: its own, or, for a function the SDK's
/// object doesn't name (a static one), its place in the object's text
/// (`libetc/intr_dma:0x4c`).
fn adapter_name(map: &psxw_inputs::AddressMap, f: &psxw_lift::program::Function, adapter_names: &BTreeSet<&str>) -> String {
    if adapter_names.contains(f.name.as_str()) {
        return f.name.clone();
    }
    match map.sdk_at(&f.container, f.addr).filter(|p| p.is_text()) {
        Some(p) => format!("{}:{:#x}", p.member, f.addr - p.vram.start),
        None => f.name.clone(),
    }
}

/// The functions among `keys` with no translation (their originals
/// didn't translate), as the program found them.
pub(crate) fn untranslated<'a>(
    program: &psxw_lift::program::Program,
    keys: impl IntoIterator<Item = &'a (String, u32)>,
    translations: &[psxw_lift::Translation],
) -> Vec<psxw_lift::program::Function> {
    let translated: BTreeSet<(&str, u32)> = translations.iter().map(|t| (t.func.container.as_str(), t.func.addr)).collect();
    let missing: BTreeSet<(String, u32)> = keys.into_iter().filter(|(c, a)| !translated.contains(&(c.as_str(), *a))).cloned().collect();
    let containers: BTreeSet<&str> = missing.iter().map(|(c, _)| c.as_str()).collect();
    containers.into_iter().flat_map(|c| program.functions(c)).filter(|f| missing.contains(&(f.container.clone(), f.addr))).collect()
}

/// An SDK function that accesses I/O or kernel RAM itself but runs as
/// guest code in an adapter-policy library.
struct Unbound {
    name: String,
    member: String,
    addr: u32,
    what: &'static str,
    /// Reachable from game code by direct calls that never pass through an
    /// adapter.
    reachable: bool,
}

impl std::fmt::Display for Unbound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let how = if self.reachable { "reachable" } else { "unreachable" };
        write!(f, "{} 0x{:08X} in {} ({}; {how})", self.name, self.addr, self.member, self.what)
    }
}

/// The supplied C functions to run translated without a pin: void C whose
/// result callers read ([`void_results`]). In an explicit binding build
/// supplied C is authoritative (plans/dispatch-binding Contract 1), so none
/// is replaced automatically: each needs a `[tier]` lift pin, the explicit
/// selection, or the build fails naming them.
fn c_replaced(
    void_used: &BTreeSet<(String, u32)>,
    name_of: &dyn Fn(&(String, u32)) -> Option<String>,
    pinned: &BTreeSet<&str>,
    explicit: bool,
) -> Result<BTreeSet<(String, u32)>> {
    if !explicit {
        return Ok(void_used.clone());
    }
    let unpinned: Vec<String> = void_used
        .iter()
        .filter(|k| name_of(k).is_none_or(|n| !pinned.contains(n.as_str())))
        .map(|k| format!("{} {} ({:#010x})", k.0, name_of(k).unwrap_or_default(), k.1))
        .collect();
    ensure!(
        unpinned.is_empty(),
        "binding.c_replaced: these C functions are void but callers read their result, and supplied C is authoritative in a \
         [dispatch] build: pin each to the lift tier in [tier] (with the evidence) or make its C return the value:\n  {}",
        unpinned.join("\n  ")
    );
    Ok(BTreeSet::new())
}

/// C functions defined `void` whose result a caller may read: C declaring
/// it with a result, translated code reading v0 after calling it, or, for
/// one whose address is taken (callers through function tables can't be
/// seen), returning its last callee's v0. The original still returns that
/// v0, and matching C keeps it, but clang's wasm can't. Such a function runs
/// as its translation, which returns the original's v0.
fn void_results(
    map: &psxw_inputs::AddressMap,
    originals: &psxw_inputs::originals::Originals,
    link_inputs: &[Input],
    c_defs: &BTreeMap<(String, u32), (usize, u32)>,
    translations: &[psxw_lift::Translation],
) -> BTreeSet<(String, u32)> {
    let defined_void = |key: &(String, u32)| {
        c_defs.get(key).is_some_and(|&(i, f)| {
            let o = &link_inputs[i].obj;
            o.types[o.funcs[f as usize].ty as usize].results.is_empty()
        })
    };
    // Callers' uses as (caller's container, callee address).
    let mut uses: Vec<(&str, u32)> = Vec::new();
    for inp in link_inputs {
        for s in inp.obj.symbols.iter().filter(|s| s.kind == SymbolKind::Function && !s.defined) {
            let (Some(idx), NameClass::Guest(n)) = (s.index, classify_name(&s.name)) else { continue };
            if inp.obj.func_type(idx).results.is_empty() {
                continue;
            }
            if let Some(r) = map.resolve(&inp.container, n) {
                uses.push((&inp.container, r.addr));
            }
        }
    }
    for t in translations.iter().filter(|t| !c_defs.contains_key(&(t.func.container.clone(), t.func.addr))) {
        uses.extend(t.facts.result_uses.iter().map(|&a| (t.func.container.as_str(), a)));
    }
    // Function pointers reach C functions too, and nothing says whether
    // their callers read v0. Addresses are taken in the original's data
    // (function tables), as constants in translated code, or by C.
    let mut taken: BTreeSet<u32> = BTreeSet::new();
    for c in &map.containers {
        if let Some(b) = originals.file(&c.id) {
            taken.extend(b.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])));
        }
    }
    for t in translations {
        taken.extend(&t.facts.code_consts);
    }
    for inp in link_inputs {
        let o = &inp.obj;
        let syms = o.data_relocs.iter().filter(|r| r.kind == psxw_link::object::RelocKind::TableIndexI32).map(|r| r.symbol).chain(
            o.code_relocs
                .iter()
                .filter(|r| matches!(r.ty, wasmparser::RelocationType::TableIndexSleb | wasmparser::RelocationType::TableIndexI32))
                .map(|r| r.symbol),
        );
        for i in syms {
            if let Some(NameClass::Guest(n)) = o.symbols.get(i as usize).map(|s| classify_name(&s.name)) {
                taken.extend(map.resolve(&inp.container, n).map(|r| r.addr));
            }
        }
    }
    // A void C function whose address is taken and whose every exit leaves
    // its last callee's v0 (a dropped `return g();`, which GCC compiles
    // identically) runs translated whoever calls it.
    let mut out: BTreeSet<(String, u32)> = translations
        .iter()
        .filter(|t| t.facts.returns_callee_v0 && taken.contains(&t.func.addr))
        .map(|t| (t.func.container.clone(), t.func.addr))
        .filter(|k| defined_void(k))
        .collect();
    for (from, addr) in uses {
        // The callee's home, as the linker finds it: the caller's own
        // container, the main one, or any overlay holding the address.
        let has = |c: &str| map.container(c).is_some_and(|k| k.text.iter().any(|t| t.contains(&addr)));
        let homes: Vec<String> = if has(from) {
            vec![from.to_string()]
        } else if has(&map.main) {
            vec![map.main.clone()]
        } else {
            map.containers.iter().filter(|c| has(&c.id)).map(|c| c.id.clone()).collect()
        };
        out.extend(homes.into_iter().map(|c| (c, addr)).filter(|k| defined_void(k)));
    }
    out
}

/// Why a chip must be emulated (D59), or `None` when it runs native. It
/// runs native when every placed object of its group (`in_chip`) that
/// defines an adapter's function is validated (`bound`), it has adapters
/// here, and the code outside the group, through direct calls that stop
/// at those adapters, reaches nothing in the group that touches hardware
/// or kernel RAM itself. Group code it reaches that doesn't (libds over
/// libcd, a packet helper) runs as guest code over the adapters.
fn chip_decision(
    map: &psxw_inputs::AddressMap,
    translations: &[psxw_lift::Translation],
    in_chip: &dyn Fn(&str) -> bool,
    bound: &dyn Fn(&str, &str) -> bool,
    adapter_names: &BTreeSet<&str>,
    touches: &dyn Fn(&psxw_lift::Translation) -> bool,
) -> Option<String> {
    let member = |t: &psxw_lift::Translation| map.sdk_at(&t.func.container, t.func.addr).map(|p| p.member.as_str());
    let inside = |t: &psxw_lift::Translation| member(t).is_some_and(in_chip);
    let unvalidated: BTreeSet<&str> = translations
        .iter()
        .filter(|t| adapter_names.contains(adapter_name(map, &t.func, adapter_names).as_str()) && inside(t))
        .filter_map(|t| member(t).filter(|m| !bound(m, &adapter_name(map, &t.func, adapter_names))))
        .collect();
    if !unvalidated.is_empty() {
        return Some(format!("unvalidated objects with adapters: {}", unvalidated.into_iter().collect::<Vec<_>>().join(", ")));
    }
    let adapted = |t: &psxw_lift::Translation| inside(t) && member(t).is_some_and(|m| bound(m, &adapter_name(map, &t.func, adapter_names)));
    if !translations.iter().any(adapted) {
        return Some("no adapters for it".into());
    }
    let by_key: BTreeMap<(&str, u32), &psxw_lift::Translation> =
        translations.iter().map(|t| ((t.func.container.as_str(), t.func.addr), t)).collect();
    let callees = |t: &'_ psxw_lift::Translation| -> Vec<(String, u32)> {
        t.facts
            .call_sites
            .iter()
            .filter_map(|&(_, target, _)| {
                [t.func.container.as_str(), map.main.as_str()].into_iter().find(|c| by_key.contains_key(&(*c, target))).map(|c| (c.to_string(), target))
            })
            .collect()
    };
    let mut work: Vec<(String, u32)> = translations.iter().filter(|t| !inside(t)).flat_map(callees).collect();
    let mut seen: BTreeSet<(String, u32)> = BTreeSet::new();
    let mut drives: BTreeSet<String> = BTreeSet::new();
    while let Some(k) = work.pop() {
        if !seen.insert(k.clone()) {
            continue;
        }
        let Some(t) = by_key.get(&(k.0.as_str(), k.1)) else { continue };
        if !inside(t) || adapted(t) {
            continue;
        }
        if touches(t) {
            drives.insert(format!("{} ({})", t.func.name, member(t).unwrap_or_default()));
            continue;
        }
        work.extend(callees(t));
    }
    (!drives.is_empty()).then(|| format!("reached past its adapters at {}", drives.into_iter().collect::<Vec<_>>().join(", ")))
}

fn hardware_unbound(
    map: &psxw_inputs::AddressMap,
    policy_of: &dyn Fn(&str) -> Policy,
    translations: &[psxw_lift::Translation],
    tiers: &BTreeMap<(String, u32), Tier>,
) -> Vec<Unbound> {
    // Direct calls, from game code, stopping at adapters.
    let by_key: BTreeMap<(&str, u32), &psxw_lift::Translation> =
        translations.iter().map(|t| ((t.func.container.as_str(), t.func.addr), t)).collect();
    let is_adapter = |c: &str, a: u32| matches!(tiers.get(&(c.to_string(), a)), Some(Tier::Adapter(_)));
    let mut seen: BTreeSet<(&str, u32)> = BTreeSet::new();
    let mut work: Vec<(&str, u32)> = translations
        .iter()
        .filter(|t| map.sdk_at(&t.func.container, t.func.addr).is_none())
        .map(|t| (t.func.container.as_str(), t.func.addr))
        .collect();
    while let Some(k) = work.pop() {
        if !seen.insert(k) || is_adapter(k.0, k.1) {
            continue;
        }
        let Some(t) = by_key.get(&k) else { continue };
        for &(_, target, _) in &t.facts.call_sites {
            for c in [k.0, map.main.as_str()] {
                if by_key.contains_key(&(c, target)) {
                    work.push((c, target));
                    break;
                }
            }
        }
    }
    let mut out = Vec::new();
    for t in translations {
        let Some(p) = map.sdk_at(&t.func.container, t.func.addr) else { continue };
        if policy_of(&p.member) != Policy::Adapter || is_adapter(&t.func.container, t.func.addr) {
            continue;
        }
        let what = match (!t.facts.io.is_empty(), !t.facts.kernel.is_empty()) {
            (true, true) => "I/O and kernel RAM",
            (true, false) => "I/O",
            (false, true) => "kernel RAM",
            (false, false) => continue,
        };
        out.push(Unbound {
            name: t.func.name.clone(),
            member: p.member.clone(),
            addr: t.func.addr,
            what,
            reachable: seen.contains(&(t.func.container.as_str(), t.func.addr)),
        });
    }
    out
}

/// The BIOS calls translated code makes (M2 task 8), by table and number,
/// with their call sites and coverage; `bios-calls.json`. The build still
/// requires a constant function number the dispatcher names, but reports
/// partial, unsupported, fatal and no-op calls rather than calling them all
/// implemented.
fn bios_calls(dir: &Path, lifted: &[&psxw_lift::Translation]) -> Result<()> {
    #[derive(Serialize, Default)]
    struct Call {
        name: &'static str,
        implemented: bool,
        support: &'static str,
        sites: Vec<String>,
    }
    let mut calls: BTreeMap<String, Call> = BTreeMap::new();
    for t in lifted {
        for c in psxw_lift::bios_calls(t) {
            let site = format!("{} 0x{:08X}", t.func.name, c.pc);
            let support = call_support(c.table as u32, c.func);
            let (key, name, ok) = match c.func {
                Some(f) => (format!("{:02X}h:{f:02X}h", c.table), psx_bios::bios::name(c.table as u32, f), psx_bios::bios::implemented(c.table as u32, f)),
                None => (format!("{:02X}h:?", c.table), "(function number not constant)", false),
            };
            let e = calls.entry(key).or_insert_with(|| Call { name, implemented: ok, support: support.label(), sites: vec![] });
            e.sites.push(site);
        }
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("bios-calls.json"), serde_json::to_string_pretty(&calls)?)?;
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for c in calls.values() {
        *counts.entry(c.support).or_default() += 1;
    }
    let summary: Vec<String> = ["working", "partial", "unsupported", "fatal", "noop", "unknown"]
        .into_iter()
        .filter_map(|s| counts.get(s).map(|n| format!("{n} {s}")))
        .collect();
    if summary.is_empty() {
        eprintln!("build: 0 BIOS calls");
    } else {
        eprintln!("build: {} BIOS calls ({})", calls.len(), summary.join(", "));
    }
    let gaps: Vec<String> = calls.iter().filter(|(_, c)| matches!(c.support, "unsupported" | "unknown")).map(|(k, _)| k.clone()).collect();
    if !gaps.is_empty() {
        eprintln!("build: BIOS calls without working support: {}", gaps.join(", "));
    }
    let missing: Vec<String> =
        calls.iter().filter(|(_, c)| !c.implemented).map(|(k, c)| format!("{k} {} at {}", c.name, c.sites.join(", "))).collect();
    ensure!(missing.is_empty(), "translated code makes BIOS calls the runtime doesn't implement:\n  {}", missing.join("\n  "));
    Ok(())
}

/// The coverage a translated call reports: a non-constant function number is
/// unknown, never working.
fn call_support(table: u32, func: Option<u32>) -> psx_bios::bios::Support {
    func.map_or(psx_bios::bios::Support::Unknown, |f| psx_bios::bios::support(table, f))
}

/// Instrument the guest with Asyncify over the functions that can be on
/// the stack at a thread switch (D57; `psxw_link::asyncify`). Only
/// `psx.bios` and `psx.syscall` unwind. Prints the scope's size.
pub(crate) fn asyncify(ws: &Workspace, dir: &Path, wasm: &[u8], switches: &BTreeSet<String>, debug: bool) -> Result<Vec<u8>> {
    let tool = if debug { psxw_inputs::toolchain::dwarf_binaryen(ws)? } else { ws.tool("binaryen", "bin/wasm-opt")? };
    let scope = psxw_link::asyncify::scope(wasm, switches)?;
    let linked = dir.join("guest-linked.wasm");
    std::fs::write(&linked, wasm)?;
    // Binaryen's own function names (it renames duplicates), by index.
    let map = Command::new(&tool).args(FEATURES).arg(&linked).arg("--print-function-map").output()?;
    ensure!(map.status.success(), "wasm-opt --print-function-map failed: {}", String::from_utf8_lossy(&map.stderr));
    let names: BTreeMap<u32, String> = String::from_utf8_lossy(&map.stdout)
        .lines()
        .filter_map(|l| {
            let (i, n) = l.split_once(':')?;
            Some((i.parse().ok()?, n.to_string()))
        })
        .collect();
    let list: Vec<&str> = scope
        .instrument
        .iter()
        .map(|i| names.get(i).map(String::as_str).with_context(|| format!("wasm-opt names no function {i}")))
        .collect::<Result<_>>()?;
    let list_path = dir.join("asyncify-only.txt");
    std::fs::write(&list_path, list.join("\n") + "\n")?;
    eprintln!(
        "build: Asyncify instruments {} of {} functions for thread switches ({} exception handlers left out)",
        list.len(),
        scope.defined,
        scope.excluded.len()
    );
    let out = dir.join("guest-asyncify.wasm");
    run(Command::new(&tool)
        .args(FEATURES)
        .arg(&linked)
        .arg("--asyncify")
        .arg(format!("--pass-arg=asyncify-imports@{}", psxw_link::asyncify::IMPORTS))
        .arg(format!("--pass-arg=asyncify-onlylist@@{}", list_path.display()))
        .arg("-g")
        .arg("-o")
        .arg(&out))?;
    Ok(std::fs::read(&out)?)
}

pub fn game_path(ws: &Workspace, game: &str) -> PathBuf {
    out_dir(ws, game).join("game.wasm")
}

/// A census C object as the link takes it (D50): every non-inline
/// function weak and noinline, compiled with `flags` into `dir`, with its
/// prototype facts. The object is rebuilt when its variant changed, or
/// when it is older than `newer_than`. `keep`: functions kept out of line
/// even when written `inline` (binding operations and changing slots).
pub(crate) fn c_input(
    clang: &psxw_cc::Clang,
    container: &str,
    census_obj: &Path,
    dir: &Path,
    flags: &[&str],
    newer_than: Option<&Path>,
    gcc: Gcc,
    keep: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Input> {
    let stem = census_obj.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let names: BTreeSet<String> = WasmObject::read(census_obj)?
        .symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Function && s.defined)
        .map(|s| s.name.clone())
        .collect();
    let text = std::fs::read_to_string(census_obj.with_extension("i"))?;
    // Every call to a boundary must happen: clang may merge or delete one
    // to a const or pure function, whatever its body.
    let elidable: Vec<String> =
        psxw_cc::ast::elidable_calls(&text, keep).into_iter().map(|(n, a)| format!("{n} ({a})")).collect();
    ensure!(
        elidable.is_empty(),
        "binding.elidable_call: {container}/{stem} declares {}: each is a declared operation or at a changing slot, \
         so every call to it must happen; remove the attribute",
        elidable.join(", ")
    );
    let variant = psxw_cc::ast::hook_variant(&text, &names, keep);
    std::fs::create_dir_all(dir)?;
    let vi = dir.join(format!("{stem}.i"));
    let vo = dir.join(format!("{stem}.o"));
    let older = |a: &Path, b: &Path| -> bool {
        match (std::fs::metadata(a).and_then(|m| m.modified()), std::fs::metadata(b).and_then(|m| m.modified())) {
            (Ok(x), Ok(y)) => x < y,
            _ => true,
        }
    };
    let stale = std::fs::read_to_string(&vi).ok().as_deref() != Some(variant.as_str())
        || !vo.is_file()
        || newer_than.is_some_and(|n| older(&vo, n));
    if stale {
        std::fs::write(&vi, &variant)?;
        clang.compile_variant(&vi, &vo, flags)?;
    }
    let protos: BTreeMap<String, Proto> = psxw_cc::protos::cached(clang, &vi)?.into_iter().fold(BTreeMap::new(), |mut m, p| {
        if p.defined || !m.contains_key(&p.name) {
            m.insert(p.name.clone(), p);
        }
        m
    });
    Ok(Input {
        label: format!("{container}/{stem}"),
        container: container.to_string(),
        obj: WasmObject::read(&vo)?,
        protos,
        generated: false,
        gcc: Some(gcc),
    })
}

/// Write and compile the translations, and add each as a link input at
/// the lift tier.
pub(crate) fn link_lifted(
    ws: &Workspace,
    lift_dir: &Path,
    lifted: &[&psxw_lift::Translation],
    link_inputs: &mut Vec<Input>,
    tiers: &mut BTreeMap<(String, u32), Tier>,
) -> Result<()> {
    let failures = psxw_lift::run::write_and_compile(ws, lift_dir, lifted)?;
    if !failures.is_empty() {
        bail!("{} translations don't compile", failures.len());
    }
    for t in lifted {
        let path = lift_dir.join(&t.func.container).join(format!("{:08X}.o", t.func.addr));
        let obj = WasmObject::read(&path)?;
        let local = obj
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Function && s.defined && s.name == t.cname)
            .and_then(|s| s.index)
            .with_context(|| format!("{} defines no {}", path.display(), t.cname))?
            - obj.num_imported_funcs();
        link_inputs.push(Input {
            label: format!("lift {} {:08X}", t.func.container, t.func.addr),
            container: t.func.container.clone(),
            obj,
            protos: BTreeMap::new(),
            generated: true,
            gcc: None,
        });
        tiers.insert((t.func.container.clone(), t.func.addr), Tier::Lift { input: link_inputs.len() - 1, func: local });
    }
    Ok(())
}

/// Shared entry addresses need only enough immutable code words to tell
/// the build-known overlays apart, not a hash of each function on every call.
pub(crate) fn overlay_plan(
    program: &psxw_lift::program::Program,
    originals: &psxw_inputs::originals::Originals,
    tiers: &BTreeMap<(String, u32), Tier>,
) -> Result<BTreeMap<u32, Vec<(String, Vec<(u32, u32)>)>>> {
    let mut by_addr: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for (c, a) in tiers.keys() {
        by_addr.entry(*a).or_default().push(c.clone());
    }
    // Only text: mutable data must not decide which overlay is resident.
    let code: BTreeMap<_, BTreeMap<_, _>> = program.containers.iter().map(|(c, p)| {
        let words = p.text.iter().flat_map(|r| r.clone().step_by(4))
            .filter_map(|a| originals.word(c, a).map(|w| (a, w))).collect();
        (c.clone(), words)
    }).collect();
    let mut overlays = BTreeMap::new();
    for (a, cs) in by_addr.into_iter().filter(|(_, cs)| cs.len() > 1) {
        let words: Vec<_> = cs.iter().map(|c| {
            let words = code.get(c).context("overlay code")?;
            ensure!(words.contains_key(&a), "{c} {a:08X}: missing overlay code");
            Ok(words)
        }).collect::<Result<_>>()?;
        let checks = overlay_checks(a, &words);
        overlays.insert(a, cs.into_iter().zip(checks).collect());
    }
    Ok(overlays)
}

/// Thread switches (ChangeThread, B0h:10h, or SYS(03h)) seed Asyncify by
/// their wasm names. Conservatively include every syscall site: its
/// function number may be computed at runtime.
pub(crate) fn thread_switches(lifted: &[&psxw_lift::Translation]) -> BTreeSet<String> {
    lifted
        .iter()
        .filter(|t| {
            psxw_lift::bios_calls(t).iter().any(|c| c.table == 0xB0 && c.func == Some(0x10))
                || t.graph.nodes.values().any(|d| d.insn.op == psxw_lift::decode::Op::Syscall)
        })
        .map(|t| format!("{}:{}", t.func.container, t.cname))
        .collect()
}

/// The production optimization of a linked module: `wasm-opt -O2`,
/// keeping names so trap backtraces name guest functions.
pub(crate) fn optimize(ws: &Workspace, input: &Path, output: &Path) -> Result<()> {
    run(Command::new(ws.tool("binaryen", "bin/wasm-opt")?).args(FEATURES).arg("-O2").arg("-g").arg(input).arg("-o").arg(output))
}

/// Entry words plus distinguishing words from intersecting text. Words
/// outside the intersection may be stale after loading a shorter overlay.
fn overlay_checks(addr: u32, code: &[&BTreeMap<u32, u32>]) -> Vec<Vec<(u32, u32)>> {
    code.iter().map(|own| {
        let mut checks: Vec<_> = [addr, addr + 4].into_iter()
            .filter_map(|a| own.get(&a).map(|&w| (a, w))).collect();
        for other in code {
            if checks.iter().any(|(a, w)| other.get(a).is_some_and(|v| v != w)) {
                continue;
            }
            // Prefer words near this entry before looking elsewhere in text.
            if let Some((&a, &w)) = own.range(addr..).chain(own.range(..addr))
                .find(|(a, w)| other.get(a).is_some_and(|v| v != *w))
            {
                checks.push((a, w));
            }
        }
        checks
    }).collect()
}

/// The guest address of the manifest's `[oracle] frame_counter`: the clock
/// version 2 replays index by.
pub fn frame_counter(ws: &Workspace, game: &str, inputs: &psxw_lift::run::Inputs) -> Result<u32> {
    let manifest = ws.game(game)?;
    let expr = manifest.oracle.frame_counter.as_deref().with_context(|| format!("games/{game}/game.toml [oracle] frame_counter is unset"))?;
    let r = inputs.map.resolve(&inputs.map.main, expr).with_context(|| format!("[oracle] frame_counter {expr} does not resolve"))?;
    Ok(r.addr)
}

#[cfg(test)]
mod tests {
    use super::*;
    use psx_bios::bios::Support;

    #[test]
    fn overlay_prologues_do_not_identify_the_resident_code() {
        let addr = 0x801F_0804;
        // BoF4's ovl_4573 and ovl_7033 both start with addiu sp,-24;
        // lui v0,0x8011, but their scene initializers are different.
        let a = BTreeMap::from([(addr, 0x27BD_FFE8), (addr + 4, 0x3C02_8011), (addr + 8, 0x2403_0003)]);
        let mut b = a.clone();
        b.insert(addr + 8, 0x9043_4870);
        // An identical entry can still belong to a different overlay whose
        // other code differs. Do not use its mutable data to distinguish it.
        let mut c = b.clone();
        c.insert(addr - 4, 1);
        b.insert(addr - 4, 2);
        let checks = overlay_checks(addr, &[&a, &b, &c, &b]);
        for (i, resident) in [&a, &b, &c].into_iter().enumerate() {
            let selected = checks.iter().position(|p| p.iter().all(|(a, w)| resident.get(a) == Some(w)));
            assert_eq!(selected, Some(i));
        }
        assert_eq!(checks[1], checks[3], "identical code may share an entry");
        assert_eq!(checks[0].len(), 3, "only add discriminating words");
    }

    #[test]
    fn explicit_builds_never_replace_supplied_c_unpinned() {
        let void_used: BTreeSet<(String, u32)> = [("main".to_string(), 0x8001_0000)].into();
        let name_of = |_: &(String, u32)| Some("g".to_string());
        let none = BTreeSet::new();
        // The migration path keeps its policy.
        assert_eq!(c_replaced(&void_used, &name_of, &none, false).unwrap(), void_used);
        let e = c_replaced(&void_used, &name_of, &none, true).unwrap_err().to_string();
        assert!(e.starts_with("binding.c_replaced") && e.contains("main g (0x80010000)"), "{e}");
        // A pin is the explicit selection: its own tier rule lifts it.
        assert!(c_replaced(&void_used, &name_of, &["g"].into(), true).unwrap().is_empty());
    }

    #[test]
    fn bios_report_distinguishes_support_and_dynamic_calls() {
        assert_eq!(call_support(0xA0, Some(0x1B)), Support::Working);
        assert_eq!(call_support(0xA0, Some(0x9C)), Support::Partial);
        assert_eq!(call_support(0xA0, Some(0x14)), Support::Unsupported);
        assert_eq!(call_support(0xA0, Some(0x0B)), Support::Fatal);
        assert_eq!(call_support(0xA0, Some(0x44)), Support::Noop);
        assert_eq!(call_support(0xA0, None), Support::Unknown);
        assert_eq!(call_support(0xA0, Some(0x00)), call_support(0xB0, Some(0x32)));
    }
}
