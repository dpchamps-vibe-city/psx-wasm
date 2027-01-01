//! The binding plan (plans/dispatch-binding A): a game's `[dispatch]` facts
//! resolved against its address map and implementations, and what remains
//! on the legacy sampled-word dispatch. Shared by `psxw build` and the
//! dispatch conformance fixtures.
//!
//! Every function whose entry lies in a placement's text is a changing
//! slot, bound only by boot (the main image) or by a declared operation's
//! publication. Missing facts and unimplemented rules are build errors,
//! never a fallback to code probes.

use anyhow::{Context as _, Result, bail, ensure};
use psxw_inputs::AddressMap;
use psxw_inputs::dispatch::{self as facts, CONTINUE_PREFIX, DispatchSection, Effect, Event, HEADER, SITE_PREFIX, Site};
use psxw_link::binding::{self as link, slot, span, window};
use psxw_link::game::Tier;
use psxw_link::marshal;
use psxw_link::object::{NameClass, classify_name};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// What the build reports about its dispatch (`build.json` `binding`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    /// The build has `[dispatch]` facts.
    pub explicit: bool,
    pub placements: Vec<String>,
    /// By index: the index `psx.binding_fault` reports.
    pub rules: Vec<String>,
    /// Writer summaries: their bounds' provenance and covering rules.
    pub writers: Vec<String>,
    /// Each covered address: its implementations, the window ranges each
    /// depends on, and which one boot binds.
    pub slots: Vec<String>,
    /// Entries per reference category: `fixed` (no other implementation
    /// can occupy the address), `slot` (explicit binding), `legacy-sampled`
    /// (resident code words choose), `legacy-unique` (an uncovered
    /// overlay's entry, callable whatever is resident).
    pub classification: BTreeMap<&'static str, usize>,
    /// Code references by how the linker bound them: `fixed`, `slot`,
    /// `lookup` (a guest address through the dispatch table), `native` and
    /// `native-call` (a native handle and a call through the native table,
    /// plans/dispatch-binding B) and the legacy classes.
    pub references: BTreeMap<&'static str, usize>,
    /// Native references (B): the native table, and each reference flow's
    /// sites, targets, consumers, crossings and representation, with the
    /// reason a guest flow keeps its addresses. A guest flow whose reason
    /// names an explicit binding is complete; one naming resident code
    /// words is the legacy identity migration milestone C finishes.
    pub native: psxw_link::native::Report,
    /// What still bypasses explicit bindings.
    pub legacy: Vec<String>,
    /// Required work this build doesn't do yet (milestone C).
    pub unfinished: Vec<&'static str>,
}

/// Milestone C obligations, reported with every explicit build.
const UNFINISHED: &[&str] = &[
    "after-write at lifted instruction addresses, begin/end, keyed requests, native-boundary sites",
];

/// The explicit binding plan and its classification report.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch(
    section: Option<&DispatchSection>,
    map: &AddressMap,
    program: &psxw_lift::program::Program,
    originals: &psxw_inputs::originals::Originals,
    translations: &[psxw_lift::Translation],
    tiers: &BTreeMap<(String, u32), Tier>,
    inputs: &[psxw_link::Input],
    mod_residency: bool,
    disc_cue: Option<&std::path::Path>,
) -> Result<(Option<link::Binding>, Report)> {
    let (binding, mut report) = match section {
        Some(s) => {
            let untranslated = crate::game::untranslated(program, tiers.keys(), translations);
            let (b, r) = plan(s, map, originals, translations, &untranslated, tiers, inputs, disc_cue)?;
            (Some(b), r)
        }
        None => (None, Report::default()),
    };
    classify(&mut report, map, tiers, binding.as_ref(), mod_residency);
    if section.is_some_and(|s| s.require_explicit) {
        ensure!(
            report.legacy.is_empty(),
            "binding.strict_violation: require_explicit = true forbids legacy dispatch ({} legacy items, e.g. {})",
            report.legacy.len(),
            report.legacy.first().map(String::as_str).unwrap_or("legacy overlays")
        );
    }
    Ok((binding, report))
}

/// Build an automatic explicit binding plan for containers loaded via native
/// disc reads (`psxw_native_write`), with no manual `[dispatch]` rules needed.
/// Every non-main container is a placement; if any main function overlaps a
/// placement, main is included as a boot placement so boot binds it and loads
/// over it cleanly replace it.
pub(crate) fn auto_explicit(
    map: &AddressMap,
    program: &psxw_lift::program::Program,
    translations: &[psxw_lift::Translation],
    tiers: &BTreeMap<(String, u32), Tier>,
    extents: &[(String, u32, u32, u32)],
) -> Result<(link::Binding, Report)> {
    let untranslated = crate::game::untranslated(program, tiers.keys(), translations);
    let mut placements = Vec::new();
    let mut covered: Vec<Range<u32>> = Vec::new();
    for c in &map.containers {
        if c.is_main || c.text.is_empty() {
            continue;
        }
        placements.push(link::Placement {
            id: c.id.clone(),
            container: c.id.clone(),
            segments: c.segments.clone(),
            boot: false,
        });
        covered.extend(c.text.iter().flat_map(window));
    }
    let in_covered = |a: u32| covered.iter().any(|r| r.contains(&slot(a)));
    let by_key: BTreeMap<(&str, u32), &psxw_lift::Translation> =
        translations.iter().map(|t| ((t.func.container.as_str(), t.func.addr), t)).collect();
    let funcs: BTreeMap<(&str, u32), &psxw_lift::program::Function> =
        translations.iter().map(|t| &t.func).chain(&untranslated).map(|f| ((f.container.as_str(), f.addr), f)).collect();
    let mut slots: BTreeMap<u32, Vec<link::Candidate>> = BTreeMap::new();
    for ((c, a), tier) in tiers {
        if !in_covered(*a) {
            continue;
        }
        let Some(f) = funcs.get(&(c.as_str(), *a)) else { continue };
        let regions: Vec<(u32, u32, String)> = match (tier, by_key.get(&(c.as_str(), *a))) {
            (Tier::Lift { .. }, Some(t)) => t.graph.regions.clone(),
            _ => vec![(f.addr, f.end, c.clone())],
        };
        let mut footprint = Vec::new();
        for (s, e, rc) in regions.into_iter().filter(|(s, e, _)| s < e) {
            if rc == *c {
                footprint.extend(window(&(s..e)));
            }
        }
        if footprint.is_empty() {
            continue;
        }
        slots.entry(slot(*a)).or_default().push(link::Candidate {
            container: c.clone(),
            addr: *a,
            footprint,
            boot: *c == map.main,
        });
    }
    let has_boot_cand = slots.values().flatten().any(|c| c.boot);
    if has_boot_cand {
        if let Some(mc) = map.container(&map.main) {
            placements.push(link::Placement {
                id: format!("__boot_{}", map.main),
                container: map.main.clone(),
                segments: mc.segments.clone(),
                boot: true,
            });
        }
    }
    let placement_of: BTreeMap<&str, usize> = placements.iter().enumerate().map(|(i, p)| (p.container.as_str(), i)).collect();
    let mut disc_extents = Vec::new();
    for &(ref cid, lba_start, byte_len, vram_base) in extents {
        if let Some(&p) = placement_of.get(cid.as_str()) {
            let sectors = byte_len.div_ceil(2048).max(1);
            disc_extents.push(link::DiscExtent {
                lba_start,
                lba_end: lba_start + sectors,
                placement: p,
                byte_len,
                vram_offset: slot(vram_base),
            });
        }
    }
    let covered_bounds = if covered.is_empty() {
        None
    } else {
        let min = covered.iter().map(|r| r.start).min().unwrap();
        let max = covered.iter().map(|r| r.end).max().unwrap();
        (min < max).then_some((min, max - min))
    };
    let cont_funcs = collect_cont_funcs(map, &placements, &covered, translations, tiers);
    let binding = link::Binding {
        slots,
        boundaries: link::Boundaries::default(),
        placements,
        disc_extents,
        rules: Vec::new(),
        operations: BTreeMap::new(),
        markers: BTreeMap::new(),
        covered_bounds,
        cont_funcs,
        c_continuations: Vec::new(),
    };
    let mut report = Report {
        explicit: true,
        placements: binding.placements.iter().map(|p| format!("{} = {}", p.id, p.container)).collect(),
        ..Default::default()
    };
    classify(&mut report, map, tiers, Some(&binding), false);
    Ok((binding, report))
}

fn collect_cont_funcs(
    map: &AddressMap,
    placements: &[link::Placement],
    covered: &[Range<u32>],
    translations: &[psxw_lift::Translation],
    tiers: &BTreeMap<(String, u32), Tier>,
) -> Vec<link::ContFunc> {
    if map.containers.len() <= 1 {
        return Vec::new();
    }
    let pl_containers: BTreeSet<&str> = placements.iter().map(|p| p.container.as_str()).collect();
    let mut out = Vec::new();
    for t in translations {
        let key = (t.func.container.clone(), t.func.addr);
        if !matches!(tiers.get(&key), Some(Tier::Lift { .. })) || !pl_containers.contains(t.func.container.as_str()) {
            continue;
        }
        let replaceable = t.func.container != map.main
            || map.containers.iter().any(|c| {
                c.id != t.func.container && c.text.iter().any(|r| r.start < t.func.end && t.func.addr < r.end)
            });
        if !replaceable {
            continue;
        }
        for w in window(&(t.func.addr..t.func.end)) {
            if t.func.container != map.main || covered.iter().any(|r| overlaps(r, &w)) {
                out.push(link::ContFunc {
                    container: t.func.container.clone(),
                    addr: t.func.addr,
                    start_off: w.start,
                    end_off: w.end,
                });
            }
        }
    }
    out
}

fn overlaps(a: &Range<u32>, b: &Range<u32>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Whether the union of `ranges` contains all of `want`.
fn covers(ranges: &[Range<u32>], want: &Range<u32>) -> bool {
    let mut at = want.start;
    while at < want.end {
        match ranges.iter().filter(|r| r.contains(&at)).map(|r| r.end).max() {
            Some(end) => at = end,
            None => return false,
        }
    }
    true
}

fn hex(r: &Range<u32>) -> String {
    format!("0x{:08X}..0x{:08X}", r.start, r.end)
}

/// Locate Track 1's `.bin` image from a `.cue` sheet and derive verified
/// sector-aligned `DiscExtent`s for every non-main placement whose original
/// bytes appear verbatim on the disc. Streams the disc image in small chunks
/// so peak memory stays ~1 MiB even for full 700 MiB CD-ROMs. 100% game-agnostic.
fn derive_disc_extents(
    cue: &std::path::Path,
    originals: &psxw_inputs::originals::Originals,
    placements: &[link::Placement],
) -> Result<Vec<link::DiscExtent>> {
    use std::collections::HashMap;
    use std::io::{Read, Seek, SeekFrom};
    let cue_text = std::fs::read_to_string(cue).with_context(|| format!("reading {}", cue.display()))?;
    let bin_name = cue_text
        .lines()
        .find_map(|l| {
            let t = l.trim();
            let rest = t.strip_prefix("FILE ")?;
            if let Some(q) = rest.strip_prefix('"') {
                q.split('"').next()
            } else {
                rest.split_whitespace().next()
            }
        })
        .with_context(|| format!("{}: no FILE entry in cue sheet", cue.display()))?;
    let bin_path = cue.parent().unwrap_or_else(|| std::path::Path::new(".")).join(bin_name);
    const RAW: usize = 2352;
    const USER: usize = 2048;

    // Index only the non-main placements' first 32 bytes (~640 entries vs 300k disc sectors).
    let mut wanted: HashMap<[u8; 32], Vec<(usize, u32, &[u8])>> = HashMap::new();
    for (p_idx, pl) in placements.iter().enumerate() {
        if pl.boot {
            continue;
        }
        let Some(bytes) = originals.file(&pl.container) else { continue };
        let Some((_, vram)) = pl.segments.first() else { continue };
        if bytes.len() < 32 {
            continue;
        }
        let key: [u8; 32] = bytes[..32].try_into().unwrap();
        wanted.entry(key).or_default().push((p_idx, slot(*vram), bytes));
    }
    if wanted.is_empty() {
        return Ok(Vec::new());
    }

    let mut file = std::fs::File::open(&bin_path).with_context(|| format!("opening disc track {}", bin_path.display()))?;
    let file_len = file.metadata()?.len() as usize;
    let nsec = file_len / RAW;

    // Stream Track 1 in 512-sector (~1.2 MiB) chunks to collect candidate LBAs.
    const CHUNK_SECS: usize = 512;
    let mut buf = vec![0u8; CHUNK_SECS * RAW];
    let mut hits: Vec<(usize, u32, u32, &[u8])> = Vec::new(); // (p_idx, vram_off, lba, bytes)
    let mut sec = 0usize;
    while sec < nsec {
        let take = CHUNK_SECS.min(nsec - sec);
        let need = take * RAW;
        file.read_exact(&mut buf[..need])?;
        for i in 0..take {
            let base = i * RAW;
            let off = if buf[base + 15] == 1 { 0x10 } else { 0x18 };
            let key: [u8; 32] = buf[base + off..base + off + 32].try_into().unwrap();
            if let Some(cands) = wanted.get(&key) {
                for &(p_idx, vram_off, bytes) in cands {
                    hits.push((p_idx, vram_off, (sec + i) as u32, bytes));
                }
            }
        }
        sec += take;
    }

    // Verify full multi-sector payload for each candidate hit.
    let mut extents = Vec::new();
    let mut verify_buf = Vec::new();
    for (p_idx, vram_off, lba, bytes) in hits {
        let start = lba as usize;
        let need_secs = bytes.len().div_ceil(USER);
        if start + need_secs > nsec {
            continue;
        }
        verify_buf.resize(need_secs * RAW, 0);
        file.seek(SeekFrom::Start((start * RAW) as u64))?;
        file.read_exact(&mut verify_buf)?;
        let ok = (0..need_secs).all(|k| {
            let base = k * RAW;
            let off = if verify_buf[base + 15] == 1 { 0x10 } else { 0x18 };
            let lo = k * USER;
            let hi = (lo + USER).min(bytes.len());
            &verify_buf[base + off..base + off + (hi - lo)] == &bytes[lo..hi]
        });
        if ok {
            extents.push(link::DiscExtent {
                lba_start: lba,
                lba_end: lba + need_secs as u32,
                placement: p_idx,
                byte_len: bytes.len() as u32,
                vram_offset: vram_off,
            });
        }
    }
    extents.sort_by_key(|e| (e.placement, e.lba_start));
    Ok(extents)
}

/// Resolve the facts. The deterministic order of everything here is the
/// order of the facts and of the tiers.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan(
    section: &DispatchSection,
    map: &AddressMap,
    originals: &psxw_inputs::originals::Originals,
    translations: &[psxw_lift::Translation],
    untranslated: &[psxw_lift::program::Function],
    tiers: &BTreeMap<(String, u32), Tier>,
    inputs: &[psxw_link::Input],
    disc_cue: Option<&std::path::Path>,
) -> Result<(link::Binding, Report)> {
    let f = section.check()?;
    let container = |id: &str, what: &str| map.container(id).with_context(|| format!("binding.invalid_fact: {what} names no container `{id}`"));

    // Placements: declared placements, plus every non-main container with text
    // when `disc_placements = true`.
    let mut placements = Vec::new();
    let mut covered: Vec<Range<u32>> = Vec::new();
    let mut placed_containers: BTreeSet<String> = BTreeSet::new();
    let mut placement_of: BTreeMap<String, usize> = BTreeMap::new();
    for p in &f.placements {
        let c = container(&p.container, &format!("placement `{}`", p.id))?;
        ensure!(!c.text.is_empty(), "binding.invalid_fact: placement `{}`: {} has no text", p.id, p.container);
        placement_of.insert(p.id.clone(), placements.len());
        placed_containers.insert(p.container.clone());
        placements.push(link::Placement {
            id: p.id.clone(),
            container: p.container.clone(),
            segments: c.segments.clone(),
            boot: p.container == map.main,
        });
        covered.extend(c.text.iter().flat_map(window));
    }
    if f.disc_placements {
        for c in &map.containers {
            if c.is_main || c.text.is_empty() || placed_containers.contains(&c.id) {
                continue;
            }
            placement_of.insert(c.id.clone(), placements.len());
            placed_containers.insert(c.id.clone());
            placements.push(link::Placement {
                id: c.id.clone(),
                container: c.id.clone(),
                segments: c.segments.clone(),
                boot: false,
            });
            covered.extend(c.text.iter().flat_map(window));
        }
    }
    let in_covered = |a: u32| covered.iter().any(|r| r.contains(&slot(a)));
    // Another image that can occupy covered bytes needs a placement, or its
    // arrival would leave a stale binding.
    for c in &map.containers {
        if c.is_main || placed_containers.contains(&c.id) {
            continue;
        }
        if let Some(r) = c.text.iter().flat_map(window).find(|r| covered.iter().any(|k| overlaps(k, r))) {
            bail!("binding.missing_placement: {}'s text {} overlaps a placement's; declare a placement for it", c.id, hex(&r));
        }
    }

    // Implementations and what each depends on. Supplied C is located by
    // its function's extent, whether or not its original translated.
    let by_key: BTreeMap<(&str, u32), &psxw_lift::Translation> =
        translations.iter().map(|t| ((t.func.container.as_str(), t.func.addr), t)).collect();
    let funcs: BTreeMap<(&str, u32), &psxw_lift::program::Function> =
        translations.iter().map(|t| &t.func).chain(untranslated).map(|f| ((f.container.as_str(), f.addr), f)).collect();
    let mut slots: BTreeMap<u32, Vec<link::Candidate>> = BTreeMap::new();
    for ((c, a), tier) in tiers {
        let f = funcs.get(&(c.as_str(), *a)).with_context(|| format!("{c} {a:#010x}: no function to locate"))?;
        let regions: Vec<(u32, u32, String)> = match (tier, by_key.get(&(c.as_str(), *a))) {
            (Tier::Lift { .. }, Some(t)) => t.graph.regions.clone(),
            (Tier::Lift { .. }, None) => bail!("{c} {a:#010x}: lifted with no translation"),
            _ => vec![(f.addr, f.end, c.clone())],
        };
        let mut footprint = Vec::new();
        for (s, e, rc) in regions.into_iter().filter(|(s, e, _)| s < e) {
            let r = window(&(s..e));
            let changing = r.iter().any(|r| covered.iter().any(|k| overlaps(k, r)));
            if rc != *c && changing {
                bail!(
                    "binding.replaceable_dependency: {c} {a:#010x}'s translation embeds {rc}'s code at {}, which a placement can replace",
                    hex(&(s..e))
                );
            }
            if rc == *c {
                footprint.extend(r);
            }
        }
        if in_covered(*a) {
            ensure!(!footprint.is_empty(), "{c} {a:#010x}: an implementation with no extent");
            slots.entry(slot(*a)).or_default().push(link::Candidate { container: c.clone(), addr: *a, footprint, boot: *c == map.main });
        } else if let Some(r) = footprint.iter().find(|r| covered.iter().any(|k| overlaps(k, r))) {
            bail!(
                "binding.replaceable_dependency: {c} {a:#010x} is entered outside the placements but its code at window {:#x}..{:#x} can be replaced",
                r.start,
                r.end
            );
        }
    }

    // Each compiled function's o32 shape, to validate what rules read
    // before code generation: the argument words whose o32 position is
    // proven, of how many, and whether it returns a v0 (the linker's own
    // [`marshal::c_shape`]).
    let shape = |key: &(String, u32)| -> (u32, u32, bool) {
        match tiers.get(key) {
            Some(&Tier::C { input, func }) => {
                let o = &inputs[input].obj;
                let sig = &o.types[o.funcs[func as usize].ty as usize];
                let name = o.func_symbol(func + o.num_imported_funcs()).map(|s| s.name.clone()).unwrap_or_default();
                let guest = match classify_name(&name) {
                    NameClass::Guest(n) => n.to_string(),
                    _ => name,
                };
                let s = marshal::c_shape(sig, inputs[input].protos.get(&guest));
                (s.proven, s.words.len() as u32, s.v0 != marshal::V0::None)
            }
            _ => (facts::MAX_ARG, facts::MAX_ARG, true),
        }
    };
    // The function whose extent holds an instruction.
    let function_at = |c: &str, pc: u32| {
        funcs.values().copied().filter(|f| f.container == c && f.interior_of.is_none() && (f.addr..f.end).contains(&pc)).max_by_key(|f| f.addr)
    };
    let site_key = |site: &Site, what: &str| -> Result<(String, u32)> {
        let Site::Function { container: c, function } = site else { unreachable!("function sites only") };
        container(c, what)?;
        let r = map.resolve(c, function).with_context(|| format!("binding.unknown_site: {what}: {c} has no function `{function}`"))?;
        let key = (c.clone(), r.addr);
        ensure!(tiers.contains_key(&key), "binding.unknown_site: {what}: {c}:{function} ({:#010x}) is not a compiled function of {c}", r.addr);
        Ok(key)
    };
    let value = |v: &facts::Value, what: &str| -> Result<link::Value> {
        Ok(match v {
            facts::Value::Const(c) => link::Value::Const(*c),
            facts::Value::Arg(a) => link::Value::Arg(*a),
            facts::Value::Return => link::Value::Return,
            facts::Value::Field { arg, offset } => link::Value::Field { arg: *arg, offset: *offset },
            facts::Value::Global { container: c, symbol } => {
                container(c, what)?;
                link::Value::Load(map.resolve(c, symbol).with_context(|| format!("binding.invalid_fact: {what}: {c} has no symbol `{symbol}`"))?.addr)
            }
            facts::Value::WriteAddress | facts::Value::WriteSize => {
                bail!("binding.unimplemented_rule: {what} reads a lifted write (instruction-address after-write is milestone C)")
            }
        })
    };
    // The build generates each c_marker and c_continuation function: a
    // definition in C would run in its place, and the rule/dispatch never would.
    for inp in inputs {
        if let Some(s) = inp.obj.symbols.iter().find(|s| s.defined && s.name.starts_with(SITE_PREFIX)) {
            bail!("binding.defined_marker: {} defines {}; {HEADER} declares it and the build generates it, so remove the definition", inp.label, s.name);
        }
        if let Some(s) = inp.obj.symbols.iter().find(|s| s.defined && s.name.starts_with(CONTINUE_PREFIX)) {
            bail!(
                "binding.defined_continuation: {} defines {}; {HEADER} declares it and the build generates it, so remove the definition",
                inp.label,
                s.name
            );
        }
    }
    let mut rules = Vec::new();
    let mut operations: BTreeMap<(String, u32), Vec<usize>> = BTreeMap::new();
    let mut markers: BTreeMap<String, usize> = BTreeMap::new();
    let mut rule_lines = Vec::new();
    for r in &f.rules {
        let what = format!("rule `{}`", r.id);
        let unimplemented = |why: &str| anyhow::anyhow!("binding.unimplemented_rule: {what} {why}; milestone C implements it");
        if matches!(r.request, Some(facts::Request::Keyed { .. })) {
            return Err(unimplemented("uses a keyed request"));
        }
        // Where the rule applies: an operation's wrapper, or a c_marker
        // call in authored C after the write it describes.
        let (key, marker) = match &r.site {
            Site::Boundary(_) => return Err(unimplemented("names a native software boundary")),
            Site::Function { .. } => {
                ensure!(r.event != Event::AfterWrite, "binding.invalid_fact: {what}: after-write names its write's instruction address (`pc`)");
                (site_key(&r.site, &what)?, None)
            }
            Site::Pc { container: c, pc } => {
                container(c, &what)?;
                ensure!(r.event == Event::AfterWrite, "binding.invalid_fact: {what}: an instruction-address site takes event `after-write`");
                let t = function_at(c, *pc).with_context(|| format!("binding.unknown_site: {what}: no compiled function of {c} holds 0x{pc:08X}"))?;
                let key = (c.clone(), t.addr);
                let (input, func) = match tiers.get(&key) {
                    Some(&Tier::C { input, func }) => (input, func),
                    Some(Tier::Lift { .. }) => return Err(unimplemented("instruments a lifted write at an instruction address")),
                    _ => return Err(unimplemented("names a write inside an adapter")),
                };
                let m = r.c_marker.as_deref().with_context(|| {
                    format!(
                        "binding.missing_c_write_site: {what}: 0x{pc:08X} is in {}, supplied C with no verified mapping of its writes; \
                         declare c_marker = \"<name>\" and call {SITE_PREFIX}<name>(destination, length, source_offset, selector, \
                         request_key) from {HEADER} right after the write",
                        t.name
                    )
                })?;
                // The call must be in the function holding the write, not
                // merely somewhere in its object.
                let symbol = format!("{SITE_PREFIX}{m}");
                let o = &inputs[input].obj;
                let body = &o.funcs[func as usize].body;
                let body = (body.start - o.code_start) as u32..(body.end - o.code_start) as u32;
                let calls = o.code_relocs.iter().any(|rel| {
                    rel.ty == wasmparser::RelocationType::FunctionIndexLeb
                        && body.contains(&rel.offset)
                        && o.symbols.get(rel.symbol as usize).is_some_and(|s| s.name == symbol)
                });
                ensure!(
                    calls,
                    "binding.missing_c_write_site: {what}: {} ({}) never calls {symbol}; call it there, right after the write",
                    t.name,
                    inputs[input].label
                );
                ensure!(!markers.contains_key(m), "binding.invalid_fact: two rules declare c_marker `{m}`");
                (key, Some(m.to_string()))
            }
        };
        // At a c_marker the authored C passes the normalized values:
        // destination, length, source offset, selector.
        let val = |v: &facts::Value, word: u32| -> Result<link::Value> {
            if marker.is_some() { Ok(link::Value::Arg(word)) } else { value(v, &what) }
        };
        let event = match r.event {
            Event::Enter => link::Event::Enter,
            Event::Return => link::Event::Return,
            Event::AfterWrite => link::Event::AfterWrite,
        };
        let effect = match (r.effect, &r.target) {
            (Effect::Invalidate, _) => link::Effect::Invalidate,
            // Request initiation is never completion.
            (Effect::Publish, _) if event == link::Event::Enter => return Err(unimplemented("publishes at entry, before the operation completes")),
            (Effect::Publish, Some(t)) => {
                let target = match t {
                    facts::Target::Literal(p) => link::Target::Placement(placement_of[p.as_str()]),
                    facts::Target::Selector { value: v, cases } => link::Target::Selector {
                        value: val(v, 3)?,
                        cases: cases.iter().map(|(k, p)| (*k, placement_of[p.as_str()])).collect(),
                    },
                    facts::Target::Request => return Err(unimplemented("publishes a request's placement")),
                };
                let source_offset = match r.source_offset.as_ref().context("validated: source_offset")? {
                    // A marker's offset must agree with the placement's mapping.
                    facts::Offset::Placement if marker.is_some() => link::Offset::DeriveChecked(link::Value::Arg(2)),
                    facts::Offset::Placement => link::Offset::Derive,
                    facts::Offset::Value(v) => link::Offset::Value(val(v, 2)?),
                };
                link::Effect::Publish { target, source_offset }
            }
            (Effect::Begin | Effect::End, _) => return Err(unimplemented("begins or ends a request")),
            (Effect::Publish, None) => bail!("validated: a publication has a placement"),
        };
        // At a c_marker, what the rule states literally (a constant, or a
        // global read at the call) constrains the C's value for that word.
        let mut checks = Vec::new();
        if marker.is_some() {
            let mut declared = vec![(0, r.destination.as_ref()), (1, r.length.as_ref())];
            if let Some(facts::Offset::Value(v)) = &r.source_offset {
                declared.push((2, Some(v)));
            }
            if let Some(facts::Target::Selector { value: v, .. }) = &r.target {
                declared.push((3, Some(v)));
            }
            for (word, v) in declared {
                if let Some(v @ (facts::Value::Const(_) | facts::Value::Global { .. })) = v {
                    checks.push((word, value(v, &what)?));
                }
            }
        }
        let rule = link::Rule {
            id: r.id.clone(),
            event,
            effect,
            destination: val(r.destination.as_ref().context("validated: destination")?, 0)?,
            length: val(r.length.as_ref().context("validated: length")?, 1)?,
            success: match r.success {
                facts::Success::Always => link::Success::Always,
                facts::Success::Zero => link::Success::Zero,
                facts::Success::Nonzero => link::Success::Nonzero,
            },
            checks,
        };
        if let Some(m) = marker {
            rule_lines.push(format!("#{} {} at {}: {:?} {:?} through {SITE_PREFIX}{m} in authored C", rules.len(), r.id, r.site, r.event, r.effect));
            markers.insert(m, rules.len());
            rules.push(rule);
            continue;
        }
        // What the rule reads must exist in the operation's signature.
        let (words, all, returns) = shape(&key);
        for v in reads(&rule) {
            match v {
                link::Value::Arg(a) | link::Value::Field { arg: a, .. } if *a >= words && *a < all => bail!(
                    "binding.invalid_fact: {what}: arg:{a} of {} {:#010x} is a variadic argument word whose o32 position no call in its TU \
                     shows (a 64-bit argument could move it); call it there from C with the arguments it takes",
                    key.0,
                    key.1
                ),
                link::Value::Arg(a) | link::Value::Field { arg: a, .. } => ensure!(
                    *a < words,
                    "binding.invalid_fact: {what}: {} {:#010x} has {words} argument words; the rule reads arg:{a}",
                    key.0,
                    key.1
                ),
                link::Value::Return => ensure!(returns, "binding.invalid_fact: {what}: {} {:#010x} returns nothing; the rule reads `return`", key.0, key.1),
                _ => {}
            }
        }
        ensure!(
            rule.success == link::Success::Always || returns,
            "binding.invalid_fact: {what}: success = {:?} tests a result {} {:#010x} doesn't return",
            r.success,
            key.0,
            key.1
        );
        // The translator expands some callees into their callers: the
        // operation's boundary would disappear there.
        let expanded: Vec<String> = translations
            .iter()
            .filter(|t| matches!(tiers.get(&(t.func.container.clone(), t.func.addr)), Some(Tier::Lift { .. })))
            .filter(|t| t.graph.regions.iter().skip(1).any(|(s, e, c)| *c == key.0 && (*s..*e).contains(&key.1)))
            .map(|t| t.func.name.clone())
            .collect();
        ensure!(
            expanded.is_empty(),
            "binding.expanded_operation: {what}: {} {:#010x} is expanded into {}; instrument its callers or keep its boundary (milestone C)",
            key.0,
            key.1,
            expanded.join(", ")
        );
        rule_lines.push(format!("#{} {} at {} ({:#010x}): {:?} {:?}", rules.len(), r.id, r.site, key.1, r.event, r.effect));
        operations.entry(key).or_default().push(rules.len());
        rules.push(rule);
    }

    // Writer summaries: bounds inferred first, declared where analysis
    // can't establish them, and every known write inside the declaration.
    // A writer that can change a placement's code needs a rule.
    let mut writers = Vec::new();
    for w in &f.writers {
        let what = format!("writer `{}`", w.id);
        let (analysed, extent) = match &w.site {
            Site::Function { .. } => {
                let key = site_key(&w.site, &what)?;
                let f = funcs[&(key.0.as_str(), key.1)];
                (writes(&key, &by_key, tiers, &map.main, &in_covered), Some((key.0.clone(), f.addr..f.end)))
            }
            Site::Pc { container: c, pc } => {
                container(c, &what)?;
                let f = function_at(c, *pc).with_context(|| format!("binding.unknown_site: {what}: no compiled function of {c} holds 0x{pc:08X}"))?;
                // The original's instruction there, where it translated.
                let t = by_key.get(&(c.as_str(), f.addr));
                let node = t.map(|t| t.graph.nodes.iter().find(|(n, d)| n.pc() == *pc && d.insn.op.is_store()).map(|(n, _)| *n));
                ensure!(node != Some(None), "binding.invalid_fact: {what}: 0x{pc:08X} is not a store");
                let mut one = Writes::default();
                match (tiers.get(&(c.clone(), f.addr)), t, node.flatten()) {
                    (Some(Tier::Lift { .. }), Some(t), Some(node)) => store(&mut one, t, node, frame_sp(t)),
                    (Some(Tier::Lift { .. }), ..) => bail!("{c} {:#010x}: lifted with no translation", f.addr),
                    (Some(Tier::Adapter(_)), ..) => one.unbounded = Some(format!("{} is an adapter", f.name)),
                    _ => one.unbounded = Some(format!("{} is supplied C", f.name)),
                }
                (one, None)
            }
            Site::Boundary(b) => (Writes { unbounded: Some(format!("{b} is a native boundary")), ..Writes::default() }, None),
        };
        let declared: Vec<Range<u32>> = w.destinations.iter().map(|d| d.start..d.end).collect();
        if !declared.is_empty() {
            // As backing bytes: any alias of a byte names it (D5).
            let backing: Vec<Range<u32>> = declared.iter().flat_map(window).collect();
            for (pc, r) in &analysed.known {
                ensure!(
                    window(r).iter().all(|r| covers(&backing, r)),
                    "binding.invalid_fact: {what} declares {} but writes {} at 0x{pc:08X}",
                    declared.iter().map(hex).collect::<Vec<_>>().join(", "),
                    hex(r)
                );
            }
        }
        let (bounds, how) = match &analysed.unbounded {
            None => (analysed.known.iter().map(|(_, r)| r.clone()).collect::<Vec<_>>(), "inferred".to_string()),
            Some(why) if !declared.is_empty() => (declared.clone(), format!("declared (analysis can't bound it: {why})")),
            Some(why) => bail!("binding.invalid_fact: {what}: analysis can't bound its writes ({why}); declare `destinations`"),
        };
        let code: Vec<String> =
            bounds.iter().filter(|d| window(d).iter().any(|d| covered.iter().any(|k| overlaps(k, d)))).map(hex).collect();
        // A rule at its site (by address: any name for the function), or
        // at a write inside its function.
        let at = |site: &Site| match site {
            Site::Function { container: c, function } => map.resolve(c, function).map(|r| (c.clone(), r.addr)),
            _ => None,
        };
        let by_rules: Vec<&facts::RuleFacts> = f
            .rules
            .iter()
            .filter(|r| {
                r.site == w.site
                    || at(&r.site).is_some_and(|k| at(&w.site) == Some(k))
                    || matches!((&r.site, &extent), (Site::Pc { container: c, pc }, Some((wc, e))) if c == wc && e.contains(pc))
            })
            .collect();
        let by: Vec<&str> = by_rules.iter().map(|r| r.id.as_str()).collect();
        ensure!(
            code.is_empty() || !by.is_empty(),
            "binding.uncovered_writer: {what} at {} can write placement code at {}; add a rule for its code-changing effect",
            w.site,
            code.join(", ")
        );
        // Rules whose ranges are constants must cover the code it can write;
        // a range known only at run time can't be refuted here.
        let fixed: Option<Vec<Vec<Range<u32>>>> = by_rules
            .iter()
            .map(|r| match (&r.destination, &r.length) {
                (Some(facts::Value::Const(d)), Some(facts::Value::Const(n))) => Some(span(*d, *n)),
                _ => None,
            })
            .collect();
        if let Some(fixed) = fixed.map(|f| f.concat()).filter(|_| !code.is_empty()) {
            for b in bounds.iter().flat_map(window) {
                for k in &covered {
                    let piece = b.start.max(k.start)..b.end.min(k.end);
                    ensure!(
                        piece.is_empty() || covers(&fixed, &piece),
                        "binding.uncovered_writer: {what} at {} can write placement code at window {:#x}..{:#x}, which its rules' ranges ({}) don't cover",
                        w.site,
                        piece.start,
                        piece.end,
                        fixed.iter().map(|r| format!("{:#x}..{:#x}", r.start, r.end)).collect::<Vec<_>>().join(", ")
                    );
                }
            }
        }
        let mut known: BTreeSet<String> = analysed.known.iter().map(|(_, r)| hex(r)).collect();
        if analysed.stack {
            known.insert("its stack frames".into());
        }
        writers.push(format!(
            "{} at {}: {how} bounds {}; known writes {}; {}",
            w.id,
            w.site,
            if bounds.is_empty() { "none".to_string() } else { bounds.iter().map(hex).collect::<Vec<_>>().join(", ") },
            if known.is_empty() { "none".to_string() } else { known.into_iter().collect::<Vec<_>>().join(", ") },
            if code.is_empty() { "disjoint from placement code".to_string() } else { format!("changes code, covered by {}", by.join(", ")) }
        ));
    }

    let has_boot_cand = slots.values().flatten().any(|c| c.boot);
    if has_boot_cand && !placements.iter().any(|p| p.container == map.main) {
        if let Some(mc) = map.container(&map.main) {
            placements.push(link::Placement {
                id: format!("__boot_{}", map.main),
                container: map.main.clone(),
                segments: mc.segments.clone(),
                boot: true,
            });
        }
    }
    let covered_bounds = if covered.is_empty() {
        None
    } else {
        let min = covered.iter().map(|r| r.start).min().unwrap();
        let max = covered.iter().map(|r| r.end).max().unwrap();
        (min < max).then_some((min, max - min))
    };
    // Validate declared source-owned C continuations (`[[dispatch.c_continuations]]`).
    let mut c_cont_by_slot: BTreeMap<String, Vec<&facts::CContinuation>> = BTreeMap::new();
    for cc in &f.c_continuations {
        c_cont_by_slot.entry(cc.slot.clone()).or_default().push(cc);
    }
    let mut c_continuations = Vec::new();
    for (slot_name, list) in c_cont_by_slot {
        let first = list[0];
        let mut handlers = Vec::new();
        for cc in &list {
            ensure!(
                cc.anchor == first.anchor,
                "binding.c_state_mismatch: c_continuation `{slot_name}`: placement `{}` anchor 0x{:08X} != 0x{:08X}",
                cc.placement,
                cc.anchor,
                first.anchor
            );
            ensure!(
                cc.state_type == first.state_type && cc.state_header == first.state_header,
                "binding.c_state_mismatch: c_continuation `{slot_name}`: placement `{}` state `{}` ({}) != `{}` ({})",
                cc.placement,
                cc.state_type,
                cc.state_header,
                first.state_type,
                first.state_header
            );
            let p_idx = placement_of[cc.placement.as_str()];
            let pl_container = &placements[p_idx].container;
            let found = inputs.iter().filter(|inp| !inp.generated && inp.container == *pl_container).find_map(|inp| {
                let s = inp.obj.symbols.iter().find(|s| {
                    s.kind == psxw_link::object::SymbolKind::Function && s.defined && s.name == cc.function
                })?;
                let fi = s.index? - inp.obj.num_imported_funcs();
                let ty = &inp.obj.types[inp.obj.funcs[fi as usize].ty as usize];
                Some((inp.label.as_str(), ty.clone()))
            });
            let Some((label, ty)) = found else {
                bail!(
                    "binding.missing_c_continuation: c_continuation `{slot_name}` placement `{}`: container `{pl_container}` defines no C function `{}`",
                    cc.placement,
                    cc.function
                );
            };
            ensure!(
                ty.params == [wasmparser::ValType::I32] && ty.results.is_empty(),
                "binding.c_state_mismatch: c_continuation `{slot_name}` handler `{}` ({label}) has signature {:?}, expected `void ({} *)`",
                cc.function,
                ty,
                cc.state_type
            );
            handlers.push((p_idx, pl_container.clone(), cc.function.clone()));
        }
        c_continuations.push(link::CContinuationSlot {
            slot: slot_name,
            anchor: first.anchor,
            handlers,
        });
    }

    let disc_extents = if f.disc_placements {
        let cue = disc_cue.context("binding.missing_disc: disc_placements = true requires a configured disc image")?;
        let extents = derive_disc_extents(cue, originals, &placements)?;
        if f.require_explicit {
            let mut has_pub: BTreeSet<usize> = extents.iter().map(|e| e.placement).collect();
            for r in &rules {
                if let link::Effect::Publish { target, .. } = &r.effect {
                    match target {
                        link::Target::Placement(p) => {
                            has_pub.insert(*p);
                        }
                        link::Target::Selector { cases, .. } => {
                            has_pub.extend(cases.iter().map(|(_, p)| *p));
                        }
                    }
                }
            }
            for (p_idx, pl) in placements.iter().enumerate() {
                if !pl.boot {
                    ensure!(
                        has_pub.contains(&p_idx),
                        "binding.strict_violation: placement `{}` ({}) has neither a verified disc extent nor a publish rule",
                        pl.id,
                        pl.container
                    );
                }
            }
        }
        extents
    } else {
        Vec::new()
    };

    let boundaries = link::Boundaries::new(Some(section), map);
    let cont_funcs = collect_cont_funcs(map, &placements, &covered, translations, tiers);
    let binding = link::Binding {
        slots,
        boundaries,
        placements,
        disc_extents,
        rules,
        operations,
        markers,
        covered_bounds,
        cont_funcs,
        c_continuations,
    };
    let report = Report {
        explicit: true,
        placements: binding
            .placements
            .iter()
            .map(|p| {
                let text: Vec<String> = map.container(&p.container).map(|c| c.text.iter().map(hex).collect()).unwrap_or_default();
                format!("{} = {} (text {})", p.id, p.container, text.join(", "))
            })
            .collect(),
        rules: rule_lines,
        writers,
        slots: binding
            .slots
            .iter()
            .map(|(a, cs)| {
                let each: Vec<String> = cs
                    .iter()
                    .map(|c| {
                        let fp: Vec<String> = c.footprint.iter().map(|r| format!("{:#x}..{:#x}", r.start, r.end)).collect();
                        format!("{} 0x{:08X}{} [{}]", c.container, c.addr, if c.boot { " (boot)" } else { "" }, fp.join(" "))
                    })
                    .collect();
                format!("0x{a:08X}: {}", each.join("; "))
            })
            .collect(),
        unfinished: UNFINISHED.to_vec(),
        ..Report::default()
    };
    Ok((binding, report))
}

/// What analysis establishes about an operation's writes, its callees'
/// included: stores at constant addresses (pc, bytes), whether it writes
/// its stack frames (`$sp`-relative), and the first write it can't bound.
#[derive(Debug, Default)]
struct Writes {
    known: Vec<(u32, Range<u32>)>,
    stack: bool,
    unbounded: Option<String>,
}

/// One store of a lifted function, by the register constants on entry to
/// its node. A known address is a known write, whatever the register; an
/// unknown one through `$sp` is to a stack frame only where `frame`: `$sp`
/// is a stack pointer there.
fn store(out: &mut Writes, t: &psxw_lift::Translation, node: psxw_lift::graph::Node, frame: bool) {
    use psxw_lift::decode::Op;
    let insn = &t.graph.nodes[&node].insn;
    match t.facts.consts.get(&node).and_then(|c| c[insn.rs as usize]) {
        Some(base) => {
            let at = base.wrapping_add(insn.simm as u32);
            let (at, n) = match insn.op {
                Op::Sb => (at, 1),
                Op::Sh => (at, 2),
                Op::Swl | Op::Swr => (at & !3, 4),
                _ => (at, 4),
            };
            match at.checked_add(n) {
                Some(end) => out.known.push((node.pc(), at..end)),
                None => {
                    out.unbounded.get_or_insert_with(|| format!("{} stores at the top of the address space at 0x{:08X}", t.func.name, node.pc()));
                }
            }
        }
        None if insn.rs == 29 && frame => out.stack = true,
        None => {
            out.unbounded.get_or_insert_with(|| format!("{} stores through a register at 0x{:08X}", t.func.name, node.pc()));
        }
    }
}

/// Whether the function only moves `$sp` by constants (`addiu sp, sp, k`),
/// so it always holds the stack pointer it was entered with plus some
/// offset.
fn frame_sp(t: &psxw_lift::Translation) -> bool {
    use psxw_lift::decode::Op;
    t.graph.nodes.values().all(|d| d.insn.writes() != Some(29) || (matches!(d.insn.op, Op::Addiu | Op::Addi) && d.insn.rs == 29))
}

/// The writes of the function at `key` and everything it calls, each call
/// followed where the linker binds it: the container its symbol names,
/// except that a call to a changing slot (any alias of it), a run-time
/// resolved one, or one to a shared legacy entry from outside main can
/// reach every implementation there.
///
/// `key` is entered with a stack pointer (the ABI's). A function keeps it
/// one, and passes it on to what it calls, only where [`frame_sp`] holds;
/// anything entered otherwise has no stack, and its `$sp` stores are
/// unbounded.
fn writes(
    key: &(String, u32),
    by_key: &BTreeMap<(&str, u32), &psxw_lift::Translation>,
    tiers: &BTreeMap<(String, u32), Tier>,
    main: &str,
    changing: &dyn Fn(u32) -> bool,
) -> Writes {
    use psxw_lift::graph::{Callee, Dest, Transfer};
    let mut out = Writes::default();
    let mut seen: BTreeSet<(String, u32, bool)> = BTreeSet::new();
    let mut work = vec![(key.0.clone(), key.1, true)];
    while let Some((c, a, entered)) = work.pop() {
        if !seen.insert((c.clone(), a, entered)) {
            continue;
        }
        let name = || by_key.get(&(c.as_str(), a)).map_or_else(|| format!("{c} 0x{a:08X}"), |t| t.func.name.clone());
        let t = match (tiers.get(&(c.clone(), a)), by_key.get(&(c.as_str(), a))) {
            (Some(Tier::Lift { .. }), Some(t)) => t,
            (Some(Tier::C { .. }), _) => {
                out.unbounded.get_or_insert_with(|| format!("{} is supplied C", name()));
                continue;
            }
            (Some(Tier::Adapter(_)), _) => {
                out.unbounded.get_or_insert_with(|| format!("{} is an adapter", name()));
                continue;
            }
            _ => {
                out.unbounded.get_or_insert_with(|| format!("a call to 0x{a:08X}, which nothing implements"));
                continue;
            }
        };
        let frame = entered && frame_sp(t);
        for (node, d) in &t.graph.nodes {
            if d.insn.op.is_store() {
                store(&mut out, t, *node, frame);
            }
            let tail = |d: &Dest| match d {
                Dest::Tail(c) => vec![c.clone()],
                Dest::Local(_) => vec![],
            };
            let callees: Vec<Callee> = match &d.transfer {
                Transfer::Call { callee, next } | Transfer::CondCall { callee, next } => [vec![callee.clone()], tail(next)].concat(),
                Transfer::FallOff(c) => vec![c.clone()],
                Transfer::Jump(dest) => tail(dest),
                Transfer::Cond { taken, fall } => [tail(taken), tail(fall)].concat(),
                _ => vec![],
            };
            for callee in callees {
                match callee {
                    Callee::Direct { addr, symbol } => {
                        let every: Vec<(String, u32)> = tiers.keys().filter(|(_, x)| slot(*x) == slot(addr)).cloned().collect();
                        let shared = tiers.keys().filter(|(_, x)| *x == addr).count() > 1;
                        match psxw_link::game::parse_generated(&symbol, main) {
                            Some((Some(k), _)) if !changing(addr) && (k == main || !shared) && tiers.contains_key(&(k.clone(), addr)) => {
                                work.push((k, addr, frame))
                            }
                            _ => work.extend(every.iter().map(|(k, x)| (k.clone(), *x, frame))),
                        }
                        if every.is_empty() {
                            out.unbounded.get_or_insert_with(|| format!("a call to 0x{addr:08X}, which nothing implements"));
                        }
                    }
                    Callee::Indirect { .. } => {
                        out.unbounded.get_or_insert_with(|| format!("{} calls through a pointer at 0x{:08X}", t.func.name, node.pc()));
                    }
                    Callee::Bios { .. } | Callee::Kernel { .. } => {
                        out.unbounded.get_or_insert_with(|| format!("{} calls the BIOS or kernel at 0x{:08X}", t.func.name, node.pc()));
                    }
                }
            }
        }
    }
    out
}

/// Lifted functions' argument registers, as the lift proved them, for the
/// link's native references (plans/dispatch-binding B).
pub(crate) fn lifted_params(
    translations: &[psxw_lift::Translation],
    tiers: &BTreeMap<(String, u32), Tier>,
) -> BTreeMap<(String, u32), BTreeMap<u8, psxw_link::native::LiftedParam>> {
    use psxw_lift::analysis::Refusal;
    use psxw_link::native::{LiftedParam, Reason};
    translations
        .iter()
        .filter(|t| matches!(tiers.get(&(t.func.container.clone(), t.func.addr)), Some(Tier::Lift { .. })))
        .map(|t| {
            let params = t
                .transport
                .iter()
                .map(|(k, r)| {
                    let p = match r {
                        Ok(c) => LiftedParam::Native { jalrs: c.jalrs.clone(), returned: c.returned },
                        Err(Refusal::Observed(w)) => LiftedParam::Refused(Reason::NumericObservation, w.clone()),
                        Err(Refusal::Escapes(w)) => LiftedParam::Refused(Reason::OpaqueEscape, w.clone()),
                        Err(Refusal::Unproven(w)) => LiftedParam::Refused(Reason::MissingUses, format!("not proven: {w}")),
                    };
                    (*k, p)
                })
                .collect();
            ((t.func.container.clone(), t.func.addr), params)
        })
        .collect()
}

/// The lifted argument registers that can carry a native handle, for the
/// report: `<container> <function> a<k>: jalr 0x..`.
pub(crate) fn lifted_carriers(translations: &[psxw_lift::Translation], tiers: &BTreeMap<(String, u32), Tier>) -> Vec<String> {
    translations
        .iter()
        .filter(|t| matches!(tiers.get(&(t.func.container.clone(), t.func.addr)), Some(Tier::Lift { .. })))
        .flat_map(|t| {
            t.transport.iter().filter_map(move |(k, r)| {
                let c = r.as_ref().ok()?;
                let jalrs: Vec<String> = c.jalrs.iter().map(|p| format!("0x{p:08X}")).collect();
                let ret = if c.returned { "; returned in v0" } else { "" };
                Some(format!("{} {} a{k}: jalr [{}]{ret}", t.func.container, t.func.name, jalrs.join(", ")))
            })
        })
        .collect()
}

/// Lifted pointer calls devirtualized on a target only dataflow proves, for
/// the native report.
pub(crate) fn devirtualized(translations: &[psxw_lift::Translation], tiers: &BTreeMap<(String, u32), Tier>) -> Vec<String> {
    translations
        .iter()
        .filter(|t| matches!(tiers.get(&(t.func.container.clone(), t.func.addr)), Some(Tier::Lift { .. })))
        .flat_map(|t| {
            t.graph.proven_targets.iter().map(|(pc, to)| format!("{} {} 0x{pc:08X}: jalr → 0x{to:08X}", t.func.container, t.func.name))
        })
        .collect()
}

/// The values a rule reads.
fn reads(rule: &link::Rule) -> Vec<&link::Value> {
    let mut v = vec![&rule.destination, &rule.length];
    if let link::Effect::Publish { target, source_offset } = &rule.effect {
        if let link::Target::Selector { value, .. } = target {
            v.push(value);
        }
        if let link::Offset::Value(s) | link::Offset::DeriveChecked(s) = source_offset {
            v.push(s);
        }
    }
    v
}

/// Count each entry's reference category and list what still bypasses
/// explicit bindings.
fn classify(
    report: &mut Report,
    map: &AddressMap,
    tiers: &BTreeMap<(String, u32), Tier>,
    binding: Option<&link::Binding>,
    mod_residency: bool,
) {
    let covered = |a: u32| binding.is_some_and(|b| b.covers(a));
    let placed = |c: &str| binding.is_some_and(|b| b.placements.iter().any(|p| p.container == c));
    let mut unique: BTreeMap<&str, usize> = BTreeMap::new();
    for (c, a) in tiers.keys() {
        let class = if covered(*a) {
            "slot"
        } else if *c != map.main && !placed(c) {
            *unique.entry(c.as_str()).or_default() += 1;
            "legacy-unique"
        } else {
            "fixed"
        };
        *report.classification.entry(class).or_default() += 1;
    }
    // An overlay without a placement is legacy whether or not it shares
    // an address: its unique entries are callable whatever is resident.
    for (c, n) in unique {
        report.legacy.push(format!("{c}: {n} entries callable without any residency check"));
    }
    if mod_residency {
        report.legacy.push("mod data patches: an overlay's first two code words decide it is resident".into());
    }
}
