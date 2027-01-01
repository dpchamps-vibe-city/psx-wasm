//! Generated C for one function, in the o32 form
//! `uint64_t f(uint32_t a0, uint32_t a1, uint32_t a2, uint32_t a3)`.
//!
//! Registers are locals; control flow is labels and `goto`. A branch's
//! condition (or a jump's target) is read before its delay slot runs. A
//! load whose next instruction reads the loaded register is emitted with
//! that instruction inlined after it, reading the old value: the R3000 load
//! delay. Loop heads carry a compiler memory barrier, so every iteration
//! performs its loads as the original does.

use crate::analysis::Facts;
use crate::decode::{Insn, Op, disasm};
use crate::graph::{Callee, Dest, Graph, LiftError, Node, Transfer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// A register read redirected to another expression (the pre-load value).
type Ov = Option<(u8, String)>;

/// Calls lowered for non-local control flow (libetc's interrupt exit:
/// `HookEntryInt` and `ReturnFromException`).
///
/// - A `setjmp` call (branch pc in `setjmp`) stores the caller's own
///   registers into the buffer, which the BIOS can't see in translated
///   code: ra (the return address), sp, fp, s0-s7, gp, as PsyQ's layout
///   has them, and returns 0.
/// - A `ReturnFromException` (B0h:17h), or a handler's own `jr k0; rfe`
///   (branch pc in `rfe`), calls `psxw_return_from_exception`, which
///   unwinds to the runtime's interrupt entry (psxw-link
///   `guest_invoke_irq`).
/// - A `continuation` function is entered at a `setjmp` return address
///   by a longjmp: `a0` is the buffer, `a1` the value `setjmp` returns.
#[derive(Debug, Clone, Default)]
pub struct Exceptions {
    pub setjmp: BTreeSet<u32>,
    pub rfe: BTreeSet<u32>,
    pub continuation: bool,
}

static NO_CHAIN: BTreeSet<String> = BTreeSet::new();

/// `setjmp`'s buffer: register and byte offset.
const JMP_BUF: [(u8, u32); 12] =
    [(31, 0), (29, 4), (30, 8), (16, 12), (17, 16), (18, 20), (19, 24), (20, 28), (21, 32), (22, 36), (23, 40), (28, 44)];

pub struct Emitter<'a> {
    g: &'a Graph,
    facts: &'a Facts,
    x: Exceptions,
    /// Call symbols of the translations that take GCC's static chain in v0
    /// (lib.rs `translate_all`): calls to them pass v0 with
    /// `psxw_chain_set`.
    chain: &'a BTreeSet<String>,
    /// This function is one of them: its entry v0 is `psxw_chain_get()`.
    reads_chain: bool,
    /// `jalr` sites (branch pc) that call through argument `k`'s entry value
    /// ([`crate::analysis::transport`]): a native call when the caller's
    /// representation word says argument `k` is a native handle.
    native: BTreeMap<u32, u8>,
    /// Takes the representation word on entry.
    takes_rep: bool,
    /// In a replaceable placement: emit post-call epoch handoff checks and
    /// support flat continuation emission.
    replaceable: bool,
    /// Replaceable function has at least one non-exception call site.
    has_calls: bool,
    preds: BTreeMap<Node, Vec<Node>>,
    skip: BTreeSet<Node>,
    temps: BTreeSet<String>,
    pub externs: BTreeSet<String>,
    body: String,
}

impl<'a> Emitter<'a> {
    pub fn new(g: &'a Graph, facts: &'a Facts) -> Result<Self, LiftError> {
        let preds = g.preds();
        for (&n, _) in &facts.hazards {
            let succs = g.next(n);
            let ok = matches!(n, Node::Normal(_)) && succs.len() == 1 && matches!(succs[0], Node::Normal(_));
            if !ok {
                return Err(LiftError {
                    pc: n.pc(),
                    message: "load-delay hazard after a load in a delay slot".into(),
                });
            }
        }
        Ok(Self {
            g,
            facts,
            x: Exceptions::default(),
            chain: &NO_CHAIN,
            reads_chain: false,
            native: BTreeMap::new(),
            takes_rep: false,
            replaceable: false,
            has_calls: false,
            preds,
            skip: BTreeSet::new(),
            temps: BTreeSet::new(),
            externs: BTreeSet::new(),
            body: String::new(),
        })
    }

    pub fn exceptions(mut self, x: Exceptions) -> Self {
        self.x = x;
        self
    }

    pub fn native(mut self, native: BTreeMap<u32, u8>, takes: bool) -> Self {
        self.takes_rep = takes || !native.is_empty();
        self.native = native;
        self
    }

    pub fn chain(mut self, chain: &'a BTreeSet<String>, reads: bool) -> Self {
        self.chain = chain;
        self.reads_chain = reads;
        self
    }

    pub fn replaceable(mut self, replaceable: bool) -> Self {
        self.replaceable = replaceable;
        self.has_calls = replaceable
            && self.g.nodes.iter().any(|(n, d)| match (n, &d.transfer) {
                (Node::Normal(_), _) if d.insn.op == Op::Syscall => true,
                (Node::Slot(b), Transfer::Call { next: Dest::Local(_), .. } | Transfer::CondCall { next: Dest::Local(_), .. })
                    if !self.x.setjmp.contains(b) && !self.x.rfe.contains(b) =>
                {
                    true
                }
                _ => false,
            });
        self
    }

    /// Flat, 100%-reducible, call-free cold continuation function for
    /// replaceable lifted code: resumes at any canonicalized instruction
    /// offset and yields back to `cont_trampoline` on range boundary, return,
    /// or any guest/BIOS/kernel/syscall/RFE transfer so `psxw_c_*` never
    /// enters Asyncify and only loads/saves the registers it actually uses.
    pub fn continuation(&mut self, cname: &str) -> String {
        let mut read_regs = 0u32;
        let mut written_regs = 0u32;
        let mut uses_hilo = false;
        for (n, d) in &self.g.nodes {
            read_regs |= d.insn.reads();
            if let Some(w) = d.insn.writes() {
                written_regs |= 1u32 << w;
            }
            if matches!(
                d.insn.op,
                Op::Mfhi | Op::Mflo | Op::Mthi | Op::Mtlo | Op::Mult | Op::Multu | Op::Div | Op::Divu
            ) {
                uses_hilo = true;
            }
            match n {
                Node::Slot(b) => {
                    if self.x.setjmp.contains(b) {
                        read_regs |= 1u32 << 4;
                        for &(r, _) in &JMP_BUF {
                            read_regs |= 1u32 << r;
                        }
                        written_regs |= (1u32 << 2) | (1u32 << 3);
                    }
                    if self.g.inlined(*b)
                        && matches!(
                            d.transfer,
                            Transfer::Jump(Dest::Tail(_))
                                | Transfer::Cond { taken: Dest::Tail(_), .. }
                                | Transfer::Cond { fall: Dest::Tail(_), .. }
                                | Transfer::CondCall { next: Dest::Tail(_), .. }
                        )
                    {
                        read_regs |= 1u32 << 31;
                    }
                }
                Node::Normal(pc) => {
                    if self.g.inlined(*pc) && matches!(d.transfer, Transfer::FallOff(_)) {
                        read_regs |= 1u32 << 31;
                    }
                }
            }
        }
        read_regs &= !1;
        written_regs &= !1;
        let used_regs = read_regs | written_regs;

        let mut out = String::new();
        let _ = writeln!(out, "__attribute__((cold, noinline, minsize)) uint32_t {cname}(uint32_t pc_, uint32_t lim_s_, uint32_t lim_e_) {{");
        let decls: Vec<String> = (1..32u32).filter(|&r| used_regs & (1u32 << r) != 0).map(|r| format!("r{r} = 0")).collect();
        if !decls.is_empty() {
            let _ = writeln!(out, "  uint32_t {};", decls.join(", "));
        }
        if uses_hilo {
            let _ = writeln!(out, "  uint32_t hi = 0, lo = 0;");
        }
        let _ = writeln!(out, "  uint32_t c_ = 0, t_ = 0, st_ = 0;");
        for r in 1..32u32 {
            if used_regs & (1u32 << r) != 0 {
                let _ = writeln!(out, "  r{r} = psxw_cont_get({r}u);");
            }
        }
        if uses_hilo {
            let _ = writeln!(out, "  hi = psxw_cont_get(32u); lo = psxw_cont_get(33u);");
        }
        if used_regs & (1u32 << 29) != 0 {
            let _ = writeln!(out, "  psxw_sp_set(r29);");
        }
        if used_regs & (1u32 << 28) != 0 {
            let _ = writeln!(out, "  psxw_gp_set(r28);");
        }
        let _ = writeln!(out, "  (void)c_; (void)t_;");
        let _ = writeln!(out, "  for (;;) {{");
        let _ = writeln!(out, "    uint32_t off_ = pc_ & 0x001FFFFFu;");
        let _ = writeln!(out, "    if (off_ < lim_s_ || off_ >= lim_e_) {{ st_ = 0u; goto L_yield_; }}");
        let _ = writeln!(out, "    switch (off_) {{");
        let order: Vec<Node> = self.g.nodes.keys().copied().filter(|n| matches!(n, Node::Normal(_))).collect();
        for n in order {
            let pc = n.pc();
            let off = pc & 0x001F_FFFF;
            let _ = writeln!(out, "    case 0x{off:06X}u: {{");
            self.cont_node(&mut out, n, &None);
            let _ = writeln!(out, "    }}");
        }
        let _ = writeln!(out, "    default: st_ = 0u; goto L_yield_;");
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "  }}");
        let _ = writeln!(out, "L_yield_:;");
        let _ = writeln!(out, "  psxw_cont_put(0u, pc_);");
        for r in 1..32u32 {
            if written_regs & (1u32 << r) != 0 {
                let _ = writeln!(out, "  psxw_cont_put({r}u, r{r});");
            }
        }
        if uses_hilo {
            let _ = writeln!(out, "  psxw_cont_put(32u, hi); psxw_cont_put(33u, lo);");
        }
        let _ = writeln!(out, "  return st_;");
        let _ = writeln!(out, "}}");
        out
    }

    fn cont_call_yield(&self, c: &Callee, tail: bool, post_tail: Option<&Callee>) -> String {
        let (st, target, mut aux) = match c {
            Callee::Direct { addr, symbol } => {
                (if tail { 6u32 } else { 2u32 }, format!("0x{addr:08X}u"), u32::from(self.chain.contains(symbol)))
            }
            Callee::Indirect { .. } => (if tail { 6u32 } else { 2u32 }, "t_".into(), 0u32),
            Callee::Bios { table } => (if tail { 7u32 } else { 3u32 }, format!("0x{table:02X}u"), 0u32),
            Callee::Kernel { addr } => (if tail { 8u32 } else { 4u32 }, format!("0x{addr:08X}u"), 0u32),
        };
        let post_pc = match post_tail {
            None => String::new(),
            Some(Callee::Direct { addr, symbol }) => {
                aux |= 2 | if self.chain.contains(symbol) { 4 } else { 0 };
                format!("pc_ = 0x{addr:08X}u; ")
            }
            Some(Callee::Bios { table }) => {
                aux |= 2 | 8;
                format!("pc_ = 0x{table:02X}u; ")
            }
            Some(Callee::Kernel { addr }) => {
                aux |= 2 | 16;
                format!("pc_ = 0x{addr:08X}u; ")
            }
            Some(Callee::Indirect { .. }) => {
                aux |= 2;
                "pc_ = t_; ".into()
            }
        };
        format!("{post_pc}psxw_cont_put(34u, {target}); psxw_cont_put(35u, {aux}u); st_ = {st}u; goto L_yield_;")
    }

    fn cont_node(&mut self, out: &mut String, n: Node, ov: &Ov) {
        let pc = n.pc();
        let insn = self.g.nodes[&n].insn;
        if insn.op.has_delay_slot() {
            self.cont_group(out, pc, ov);
            return;
        }
        if let Some(&r) = self.facts.hazards.get(&n) {
            let read = reg(r, ov);
            let _ = writeln!(out, "      uint32_t o_ = {read};");
            let s = stmt(&insn, pc, ov, self.facts.dead_loads.contains(&n));
            let _ = writeln!(out, "      {s}");
            if let Transfer::Seq(next) = self.g.nodes[&n].transfer.clone() {
                self.cont_node(out, next, &Some((r, "o_".into())));
                return;
            }
        }
        if insn.op == Op::Syscall && ov.is_none() {
            match self.g.nodes[&n].transfer.clone() {
                Transfer::Seq(next) => {
                    let npc = next.pc();
                    let _ = writeln!(out, "      pc_ = 0x{npc:08X}u; psxw_cont_put(35u, 0u); st_ = 5u; goto L_yield_;");
                    return;
                }
                Transfer::FallOff(tc) => {
                    let (aux, pexpr) = match &tc {
                        Callee::Direct { addr, symbol } => {
                            (2u32 | if self.chain.contains(symbol) { 4 } else { 0 }, format!("0x{addr:08X}u"))
                        }
                        Callee::Bios { table } => (2u32 | 8, format!("0x{table:02X}u")),
                        Callee::Kernel { addr } => (2u32 | 16, format!("0x{addr:08X}u")),
                        Callee::Indirect { .. } => (2u32, "t_".into()),
                    };
                    let _ = writeln!(out, "      pc_ = {pexpr}; psxw_cont_put(35u, {aux}u); st_ = 5u; goto L_yield_;");
                    return;
                }
                other => unreachable!("non-branch with transfer {other:?}"),
            }
        }
        let s = stmt(&insn, pc, ov, self.facts.dead_loads.contains(&n));
        let _ = writeln!(out, "      {s}");
        match self.g.nodes[&n].transfer.clone() {
            Transfer::Seq(next) => {
                let npc = next.pc();
                let _ = writeln!(out, "      pc_ = 0x{npc:08X}u; break;");
            }
            Transfer::FallOff(c) => {
                let s = self.cont_tail(pc, &c);
                let _ = writeln!(out, "      {s}");
            }
            other => unreachable!("non-branch with transfer {other:?}"),
        }
    }

    fn cont_group(&mut self, out: &mut String, b: u32, ov: &Ov) {
        let head = self.g.nodes[&Node::Normal(b)].insn;
        let slot = self.g.nodes[&Node::Slot(b)].clone();
        let rs = reg(head.rs, ov);
        let rt = reg(head.rt, ov);
        let cond = match head.op {
            Op::Beq => Some(format!("{rs} == {rt}")),
            Op::Bne => Some(format!("{rs} != {rt}")),
            Op::Blez => Some(format!("(int32_t){rs} <= 0")),
            Op::Bgtz => Some(format!("(int32_t){rs} > 0")),
            Op::Bltz | Op::Bltzal => Some(format!("(int32_t){rs} < 0")),
            Op::Bgez | Op::Bgezal => Some(format!("(int32_t){rs} >= 0")),
            _ => None,
        };
        let mut c_expr = cond.clone();
        if let Some(c) = &cond {
            let link = head.writes().map_or(0, |r| 1u32 << r);
            let slot_writes = slot.insn.writes().map_or(0, |r| 1u32 << r);
            if head.reads() & (link | slot_writes) != 0 || ov.is_some() {
                let _ = writeln!(out, "      c_ = {c};");
                c_expr = Some("c_".into());
            }
        }
        if matches!(head.op, Op::Jr | Op::Jalr) {
            let _ = writeln!(out, "      t_ = {rs};");
        }
        if let Some(r) = head.writes() {
            let _ = writeln!(out, "      r{r} = 0x{:08X}u;", b + 8);
        }
        let s = stmt(&slot.insn, b + 4, &None, self.facts.dead_loads.contains(&Node::Slot(b)));
        let _ = writeln!(out, "      {s}");
        let c = c_expr.unwrap_or_default();
        match slot.transfer {
            Transfer::Jump(_) | Transfer::Call { .. } if self.x.rfe.contains(&b) => {
                let _ = writeln!(out, "      st_ = 9u; goto L_yield_;");
            }
            Transfer::Call { next, .. } if self.x.setjmp.contains(&b) => {
                let saves: Vec<String> = JMP_BUF.iter().map(|(r, o)| format!("PSXW_SW(r4 + {o}u, r{r});")).collect();
                let _ = writeln!(out, "      {} r2 = 0; r3 = 0; {}", saves.join(" "), self.cont_dest(b, &next));
            }
            Transfer::Jump(d) => {
                let _ = writeln!(out, "      {}", self.cont_dest(b, &d));
            }
            Transfer::Cond { taken, fall } => {
                let t = self.cont_dest(b, &taken);
                let f = self.cont_dest(b, &fall);
                let _ = writeln!(out, "      if ({c}) {{ {t} }} else {{ {f} }}");
            }
            Transfer::Call { callee, next } => match next {
                Dest::Local(a) => {
                    let y = self.cont_call_yield(&callee, false, None);
                    let _ = writeln!(out, "      pc_ = 0x{a:08X}u; {y}");
                }
                Dest::Tail(tc) => {
                    let y = self.cont_call_yield(&callee, false, Some(&tc));
                    let _ = writeln!(out, "      {y}");
                }
            },
            Transfer::CondCall { callee, next } => match next {
                Dest::Local(a) => {
                    let y = self.cont_call_yield(&callee, false, None);
                    let _ = writeln!(out, "      if ({c}) {{ pc_ = 0x{a:08X}u; {y} }}");
                    let _ = writeln!(out, "      pc_ = 0x{a:08X}u; break;");
                }
                Dest::Tail(tc) => {
                    let y = self.cont_call_yield(&callee, false, Some(&tc));
                    let t = self.cont_tail(b, &tc);
                    let _ = writeln!(out, "      if ({c}) {{ {y} }} {t}");
                }
            },
            Transfer::Return => {
                let _ = writeln!(out, "      st_ = 1u; goto L_yield_;");
            }
            Transfer::Table { targets, .. } => {
                let set: BTreeSet<u32> = targets.into_iter().collect();
                let _ = writeln!(out, "      switch (t_) {{");
                for t in set {
                    let _ = writeln!(out, "      case 0x{t:08X}u: pc_ = 0x{t:08X}u; break;");
                }
                let _ = writeln!(out, "      default: psxw_bad_jump(0x{b:08X}u, t_);");
                let _ = writeln!(out, "      }} break;");
            }
            Transfer::InlineReturn { .. } => {
                let _ = writeln!(out, "      if (t_ == 0u) {{ st_ = 1u; goto L_yield_; }} pc_ = t_; break;");
            }
            Transfer::Seq(_) | Transfer::FallOff(_) => unreachable!("branch without a transfer"),
        }
    }

    fn cont_dest(&mut self, b: u32, d: &Dest) -> String {
        match d {
            Dest::Local(a) => format!("pc_ = 0x{a:08X}u; break;"),
            Dest::Tail(c) => self.cont_tail(b, c),
        }
    }

    fn cont_tail(&mut self, at: u32, c: &Callee) -> String {
        let zero = match c {
            Callee::Indirect { .. } => "if (t_ == 0u) { st_ = 1u; goto L_yield_; } ",
            _ => "",
        };
        if !self.g.inlined(at) {
            return format!("{zero}{{ {} }}", self.cont_call_yield(c, true, None));
        }
        format!(
            "{{ {zero}if (r31 == 0u) {{ {} }} else {{ pc_ = r31; {} }} }}",
            self.cont_call_yield(c, true, None),
            self.cont_call_yield(c, false, None)
        )
    }

    /// The function's C definition.
    pub fn function(mut self, cname: &str, comment: &str) -> (String, BTreeSet<String>) {
        let order: Vec<Node> = self.g.nodes.keys().copied().filter(|n| matches!(n, Node::Normal(_))).collect();
        let entry = Node::Normal(self.g.entry);
        if order.first() != Some(&entry) {
            let _ = writeln!(self.body, "  goto L_{:08X};", self.g.entry);
        }
        let mut pending: Option<Node> = None;
        for &n in &order {
            if self.skip.contains(&n) {
                continue;
            }
            if let Some(p) = pending.take() {
                if p != n {
                    let _ = writeln!(self.body, "  goto L_{:08X};", p.pc());
                }
            }
            pending = self.normal(n, None, true);
        }
        if let Some(p) = pending {
            let _ = writeln!(self.body, "  goto L_{:08X};", p.pc());
        }

        let mut out = String::new();
        let _ = writeln!(out, "/* {comment} */");
        let _ = writeln!(out, "uint64_t {cname}(uint32_t a0, uint32_t a1, uint32_t a2, uint32_t a3) {{");
        if self.takes_rep {
            // Bit k: argument k is a native handle. Only a native caller,
            // calling this translation directly, sets it; 0 otherwise.
            let _ = writeln!(out, "  uint32_t rep_ = psxw_rep_take(); (void)rep_;");
        }
        let mut decls = Vec::new();
        let saved = |r: u32| JMP_BUF.iter().find(|(x, _)| *x as u32 == r).map(|(_, o)| format!("PSXW_LW(a0 + {o}u)"));
        for r in 1..32u32 {
            let init = match r {
                _ if self.x.continuation => match r {
                    2 => "a1".to_string(),
                    _ => saved(r).unwrap_or_else(|| "0".to_string()),
                },
                2 if self.reads_chain => "psxw_chain_get()".to_string(),
                4..=7 => format!("a{}", r - 4),
                28 => "psxw_gp_get()".to_string(),
                29 => "psxw_sp_get()".to_string(),
                _ => "0".to_string(),
            };
            decls.push(format!("r{r} = {init}"));
        }
        let _ = writeln!(out, "  uint32_t {};", decls.join(", "));
        if self.x.continuation {
            let _ = writeln!(out, "  psxw_sp_set(r29); psxw_gp_set(r28); /* resumed by a longjmp */");
        }
        let mut temps = vec!["hi = 0".to_string(), "lo = 0".into(), "c_ = 0".into(), "t_ = 0".into()];
        if self.has_calls {
            temps.push("ep_ = psxw_binding_epoch()".into());
        }
        temps.extend(self.temps.iter().map(|t| format!("{t} = 0")));
        let _ = writeln!(out, "  uint32_t {};", temps.join(", "));
        let _ = writeln!(out, "  (void)a0; (void)a1; (void)a2; (void)a3; (void)c_; (void)t_;");
        if self.has_calls {
            let _ = writeln!(out, "  (void)ep_;");
        }
        out.push_str(&self.body);
        if self.has_calls {
            out.push_str("L_handoff_:;\n  PSXW_CONT_SAVE(t_);\n  return psxw_cont_trampoline(t_);\n");
        }
        out.push_str("}\n");
        (out, self.externs)
    }

    fn line(&mut self, s: &str) {
        self.body.push_str("  ");
        self.body.push_str(s);
        self.body.push('\n');
    }

    /// Emit a `Normal` node (with its delay slot, if a branch). Returns the
    /// node control falls through to, if any.
    fn normal(&mut self, n: Node, ov: Ov, label: bool) -> Option<Node> {
        let pc = n.pc();
        let insn = self.g.nodes[&n].insn;
        if label {
            // A loop head: the original re-reads memory every iteration,
            // and interrupt handlers and callbacks (run at safepoints the
            // linker adds later) can change it, so clang must not keep
            // loads in registers across iterations.
            let head = self.preds.get(&n).is_some_and(|ps| ps.iter().any(|p| p.pc() >= pc));
            let barrier = if head { " __asm__ __volatile__(\"\" ::: \"memory\");" } else { "" };
            let _ = writeln!(self.body, "L_{pc:08X}:;{barrier}");
        }
        if insn.op.has_delay_slot() {
            return self.group(pc, &ov);
        }
        let mut ov_next: Ov = None;
        if let Some(&r) = self.facts.hazards.get(&n) {
            let tmp = format!("o_{pc:08X}");
            self.temps.insert(tmp.clone());
            let read = reg(r, &ov);
            self.line(&format!("{tmp} = {read};"));
            ov_next = Some((r, tmp));
        }
        let s = stmt(&insn, pc, &ov, self.facts.dead_loads.contains(&n));
        self.line(&format!("{s} /* {pc:08X}: {} */", disasm(&insn, pc)));
        match self.g.nodes[&n].transfer.clone() {
            Transfer::Seq(next) => {
                if insn.op == Op::Syscall && self.has_calls {
                    let npc = next.pc();
                    self.line(&format!(
                        "if (__builtin_expect(psxw_binding_epoch() != ep_, 0)) {{ \
                         if (!psxw_binding_owns(0x{npc:08X}u)) {{ t_ = 0x{npc:08X}u; goto L_handoff_; }} \
                         ep_ = psxw_binding_epoch(); }}"
                    ));
                }
                if ov_next.is_some() {
                    if self.preds.get(&next).is_some_and(|p| p.len() == 1) {
                        self.skip.insert(next);
                    }
                    return self.normal(next, ov_next, false);
                }
                Some(next)
            }
            Transfer::FallOff(c) => {
                let s = self.tail(pc, &c);
                self.line(&format!("{s} /* falls into the next function */"));
                None
            }
            other => unreachable!("non-branch with transfer {other:?}"),
        }
    }

    fn group(&mut self, b: u32, ov: &Ov) -> Option<Node> {
        let head = self.g.nodes[&Node::Normal(b)].insn;
        let slot = self.g.nodes[&Node::Slot(b)].clone();
        let rs = reg(head.rs, ov);
        let rt = reg(head.rt, ov);
        let cond = match head.op {
            Op::Beq => Some(format!("{rs} == {rt}")),
            Op::Bne => Some(format!("{rs} != {rt}")),
            Op::Blez => Some(format!("(int32_t){rs} <= 0")),
            Op::Bgtz => Some(format!("(int32_t){rs} > 0")),
            Op::Bltz | Op::Bltzal => Some(format!("(int32_t){rs} < 0")),
            Op::Bgez | Op::Bgezal => Some(format!("(int32_t){rs} >= 0")),
            _ => None,
        };
        let dis = disasm(&head, b);
        let mut c_expr = cond.clone();
        if let Some(c) = &cond {
            // The condition reads rs before the link (`bltzal`/`bgezal`
            // write ra) and the delay slot change it.
            let link = head.writes().map_or(0, |r| 1u32 << r);
            let slot_writes = slot.insn.writes().map_or(0, |r| 1u32 << r);
            if head.reads() & (link | slot_writes) != 0 || ov.is_some() {
                self.line(&format!("c_ = {c}; /* {b:08X}: {dis} */"));
                c_expr = Some("c_".into());
            }
        }
        if matches!(head.op, Op::Jr | Op::Jalr) {
            self.line(&format!("t_ = {rs}; /* {b:08X}: {dis} */"));
        }
        // The link (`jal`, `jalr`, `bltzal`, `bgezal`): `Insn::writes`.
        if let Some(r) = head.writes() {
            self.line(&format!("r{r} = 0x{:08X}u;", b + 8));
        }
        let s = stmt(&slot.insn, b + 4, &None, self.facts.dead_loads.contains(&Node::Slot(b)));
        self.line(&format!("{s} /* {:08X}: {} (delay slot) */", b + 4, disasm(&slot.insn, b + 4)));
        let c = c_expr.unwrap_or_default();
        match slot.transfer {
            Transfer::Jump(_) if self.x.rfe.contains(&b) => {
                self.line(&format!("psxw_return_from_exception(); return 0; /* {b:08X}: {dis} */"));
                None
            }
            Transfer::Call { next, .. } if self.x.rfe.contains(&b) => {
                self.line(&format!("psxw_return_from_exception(); /* {b:08X}: {dis} */"));
                self.fall(b, &next)
            }
            Transfer::Call { next, .. } if self.x.setjmp.contains(&b) => {
                let saves: Vec<String> = JMP_BUF.iter().map(|(r, o)| format!("PSXW_SW(r4 + {o}u, r{r});")).collect();
                self.line(&format!("{} r2 = 0; r3 = 0; /* {b:08X}: {dis} (setjmp) */", saves.join(" ")));
                self.fall(b, &next)
            }
            Transfer::Jump(d) => {
                let d = self.dest(b, &d);
                self.line(&format!("{d} /* {b:08X}: {dis} */"));
                None
            }
            Transfer::Cond { taken, fall } => {
                let t = self.dest(b, &taken);
                self.line(&format!("if ({c}) {t} /* {b:08X}: {dis} */"));
                self.fall(b, &fall)
            }
            Transfer::Call { callee, next } => {
                let call = match (&callee, self.native.get(&b)) {
                    (Callee::Indirect { .. }, Some(k)) => format!(
                        "(((rep_ >> {k}) & 1u) ? psxw_call_native(t_, r4, r5, r6, r7) : psxw_call_indirect(t_, r4, r5, r6, r7))"
                    ),
                    _ => self.call(&callee),
                };
                self.line(&format!(
                    "{{ uint64_t v_ = {call}; r2 = (uint32_t)v_; r3 = (uint32_t)(v_ >> 32); }} /* {b:08X}: {dis} */"
                ));
                if let Dest::Local(ret_pc) = next {
                    if self.has_calls {
                        self.line(&format!(
                            "if (__builtin_expect(psxw_binding_epoch() != ep_, 0)) {{ \
                             if (!psxw_binding_owns(0x{ret_pc:08X}u)) {{ t_ = 0x{ret_pc:08X}u; goto L_handoff_; }} \
                             ep_ = psxw_binding_epoch(); }}"
                        ));
                    }
                }
                self.fall(b, &next)
            }
            Transfer::CondCall { callee, next } => {
                let call = self.call(&callee);
                let check = match next {
                    Dest::Local(ret_pc) if self.has_calls => format!(
                        " if (__builtin_expect(psxw_binding_epoch() != ep_, 0)) {{ \
                         if (!psxw_binding_owns(0x{ret_pc:08X}u)) {{ t_ = 0x{ret_pc:08X}u; goto L_handoff_; }} \
                         ep_ = psxw_binding_epoch(); }}"
                    ),
                    _ => String::new(),
                };
                self.line(&format!(
                    "if ({c}) {{ uint64_t v_ = {call}; r2 = (uint32_t)v_; r3 = (uint32_t)(v_ >> 32);{check} }} /* {b:08X}: {dis} */"
                ));
                self.fall(b, &next)
            }
            Transfer::Return => {
                self.line("return ((uint64_t)r3 << 32) | r2;");
                None
            }
            Transfer::Table { base: _, ref targets, .. } => {
                let targets = targets.clone();
                self.line("switch (t_) {");
                let set: BTreeSet<u32> = targets.into_iter().collect();
                for t in set {
                    self.line(&format!("case 0x{t:08X}u: goto L_{t:08X};"));
                }
                self.line(&format!("default: psxw_bad_jump(0x{b:08X}u, t_);"));
                self.line("}");
                None
            }
            Transfer::InlineReturn { .. } => {
                let back = self.back(b);
                self.line(&back);
                None
            }
            Transfer::Seq(_) | Transfer::FallOff(_) => unreachable!("branch without a transfer"),
        }
    }

    fn fall(&mut self, b: u32, d: &Dest) -> Option<Node> {
        match d {
            Dest::Local(a) => Some(Node::Normal(*a)),
            Dest::Tail(c) => {
                let s = self.tail(b, c);
                self.line(&s);
                None
            }
        }
    }

    fn dest(&mut self, b: u32, d: &Dest) -> String {
        match d {
            Dest::Local(a) => format!("goto L_{a:08X};"),
            Dest::Tail(c) => self.tail(b, c),
        }
    }

    /// A tail transfer at `at` (the branch, or the last instruction).
    fn tail(&mut self, at: u32, c: &Callee) -> String {
        let call = self.call(c);
        // r31 starts at 0, standing for the caller's return address, so a
        // jump to 0 through another register (hand-written code that kept
        // `ra` elsewhere) returns.
        let zero = match c {
            Callee::Indirect { .. } => "if (t_ == 0u) return ((uint64_t)r3 << 32) | r2; ",
            _ => "",
        };
        if !self.g.inlined(at) {
            return format!("{zero}return {call};");
        }
        // Out of an inlined callee: the callee returns through ra, to the
        // inlined call's return site.
        let back = self.back(at);
        format!("{{ {zero}{{ uint64_t v_ = {call}; r2 = (uint32_t)v_; r3 = (uint32_t)(v_ >> 32); }} t_ = r31; {back} }}")
    }

    /// `jr ra` in inlined code (`t_` holds ra): to an inlined call's return
    /// site. r31 starts at 0, standing for the caller's return address: a
    /// `jr ra` in code reached by a branch (a tail shared with another
    /// function) after `ra` was restored returns to the caller.
    fn back(&self, at: u32) -> String {
        let cases: String = self.g.inline_returns.iter().map(|t| format!("case 0x{t:08X}u: goto L_{t:08X}; ")).collect();
        format!(
            "switch (t_) {{ {cases}case 0x00000000u: return ((uint64_t)r3 << 32) | r2; default: psxw_bad_jump(0x{at:08X}u, t_); }}"
        )
    }

    fn call(&mut self, c: &Callee) -> String {
        match c {
            Callee::Direct { symbol, .. } => {
                self.externs.insert(symbol.clone());
                if self.chain.contains(symbol) {
                    format!("(psxw_chain_set(r2), {symbol}(r4, r5, r6, r7))")
                } else {
                    format!("{symbol}(r4, r5, r6, r7)")
                }
            }
            Callee::Indirect { .. } => "psxw_call_indirect(t_, r4, r5, r6, r7)".into(),
            Callee::Bios { table } => format!("psxw_bios(0x{table:02X}u, r9, r4, r5, r6, r7)"),
            Callee::Kernel { addr } => format!("psxw_kernel_call(0x{addr:08X}u, r4, r5, r6, r7)"),
        }
    }
}

fn reg(r: u8, ov: &Ov) -> String {
    match ov {
        _ if r == 0 => "0u".into(),
        Some((o, name)) if *o == r => name.clone(),
        _ => format!("r{r}"),
    }
}

fn write(r: u8, expr: String, pure: bool) -> String {
    match r {
        0 if pure => ";".into(),
        0 => format!("(void)({expr});"),
        28 => format!("r28 = {expr}; psxw_gp_set(r28);"),
        29 => format!("r29 = {expr}; psxw_sp_set(r29);"),
        _ => format!("r{r} = {expr};"),
    }
}

/// The C statement for a non-control instruction. `keep`: a load whose
/// result is dead, emitted as a volatile read so it still happens.
pub fn stmt(i: &Insn, pc: u32, ov: &Ov, keep: bool) -> String {
    let s = reg(i.rs, ov);
    let t = reg(i.rt, ov);
    let imm = format!("0x{:X}u", i.simm as u32);
    let uimm = format!("0x{:X}u", i.uimm);
    let addr = if i.simm == 0 { s.clone() } else { format!("{s} + {imm}") };
    let w = |r: u8, e: String| write(r, e, true);
    match i.op {
        Op::Sll if i.word == 0 => ";".into(),
        Op::Sll => w(i.rd, format!("{t} << {}", i.sa)),
        Op::Srl => w(i.rd, format!("{t} >> {}", i.sa)),
        Op::Sra => w(i.rd, format!("(uint32_t)((int32_t){t} >> {})", i.sa)),
        Op::Sllv => w(i.rd, format!("{t} << ({s} & 31)")),
        Op::Srlv => w(i.rd, format!("{t} >> ({s} & 31)")),
        Op::Srav => w(i.rd, format!("(uint32_t)((int32_t){t} >> ({s} & 31))")),
        Op::Mfhi => w(i.rd, "hi".into()),
        Op::Mflo => w(i.rd, "lo".into()),
        Op::Mthi => format!("hi = {s};"),
        Op::Mtlo => format!("lo = {s};"),
        Op::Mult => format!("{{ uint64_t p_ = psxw_mult({s}, {t}); lo = (uint32_t)p_; hi = (uint32_t)(p_ >> 32); }}"),
        Op::Multu => format!("{{ uint64_t p_ = (uint64_t){s} * {t}; lo = (uint32_t)p_; hi = (uint32_t)(p_ >> 32); }}"),
        Op::Div => format!("{{ uint64_t q_ = psxw_div({s}, {t}); lo = (uint32_t)q_; hi = (uint32_t)(q_ >> 32); }}"),
        Op::Divu => format!("{{ uint64_t q_ = psxw_divu({s}, {t}); lo = (uint32_t)q_; hi = (uint32_t)(q_ >> 32); }}"),
        Op::Add => format!("{{ uint32_t s_ = psxw_add_trap({s}, {t}, 0x{pc:08X}u); {} }}", w(i.rd, "s_".into())),
        Op::Addu => w(i.rd, format!("{s} + {t}")),
        Op::Sub => format!("{{ uint32_t s_ = psxw_sub_trap({s}, {t}, 0x{pc:08X}u); {} }}", w(i.rd, "s_".into())),
        Op::Subu => w(i.rd, format!("{s} - {t}")),
        Op::And => w(i.rd, format!("{s} & {t}")),
        Op::Or => w(i.rd, format!("{s} | {t}")),
        Op::Xor => w(i.rd, format!("{s} ^ {t}")),
        Op::Nor => w(i.rd, format!("~({s} | {t})")),
        Op::Slt => w(i.rd, format!("(uint32_t)((int32_t){s} < (int32_t){t})")),
        Op::Sltu => w(i.rd, format!("(uint32_t)({s} < {t})")),
        Op::Addi => format!("{{ uint32_t s_ = psxw_add_trap({s}, {imm}, 0x{pc:08X}u); {} }}", w(i.rt, "s_".into())),
        Op::Addiu => w(i.rt, format!("{s} + {imm}")),
        Op::Slti => w(i.rt, format!("(uint32_t)((int32_t){s} < {})", i.simm)),
        Op::Sltiu => w(i.rt, format!("(uint32_t)({s} < {imm})")),
        Op::Andi => w(i.rt, format!("{s} & {uimm}")),
        Op::Ori => w(i.rt, format!("{s} | {uimm}")),
        Op::Xori => w(i.rt, format!("{s} ^ {uimm}")),
        Op::Lui => w(i.rt, format!("0x{:X}u", i.uimm << 16)),
        Op::Mfc0 => write(i.rt, format!("psxw_cop0_read({})", i.rd), false),
        Op::Mtc0 => format!("psxw_cop0_write({}, {t});", i.rd),
        Op::Rfe => "psxw_rfe();".into(),
        Op::Mfc2 => write(i.rt, format!("psx_gte_mfc2({})", i.rd), false),
        Op::Cfc2 => write(i.rt, format!("psx_gte_cfc2({})", i.rd), false),
        Op::Mtc2 => format!("psx_gte_mtc2({}, {t});", i.rd),
        Op::Ctc2 => format!("psx_gte_ctc2({}, {t});", i.rd),
        Op::Cop2 => format!("psx_gte_exec(0x{:07X}u);", i.word & 0x01FF_FFFF),
        Op::Lb | Op::Lbu | Op::Lh | Op::Lhu | Op::Lw if keep => {
            let v = match i.op {
                Op::Lb => format!("(uint32_t)(int32_t)(int8_t)PSXW_LBV({addr})"),
                Op::Lbu => format!("(uint32_t)PSXW_LBV({addr})"),
                Op::Lh => format!("(uint32_t)(int32_t)(int16_t)PSXW_LHV({addr})"),
                Op::Lhu => format!("(uint32_t)PSXW_LHV({addr})"),
                _ => format!("(uint32_t)PSXW_LWV({addr})"),
            };
            write(i.rt, v, false)
        }
        Op::Lb => w(i.rt, format!("(uint32_t)(int32_t)(int8_t)PSXW_LB({addr})")),
        Op::Lbu => w(i.rt, format!("(uint32_t)PSXW_LB({addr})")),
        Op::Lh => w(i.rt, format!("(uint32_t)(int32_t)(int16_t)PSXW_LH({addr})")),
        Op::Lhu => w(i.rt, format!("(uint32_t)PSXW_LH({addr})")),
        Op::Lw => w(i.rt, format!("PSXW_LW({addr})")),
        Op::Lwl => w(i.rt, format!("psxw_lwl({addr}, {t})")),
        Op::Lwr => w(i.rt, format!("psxw_lwr({addr}, {t})")),
        Op::Sb => {
            if i.rs == 29 {
                format!("PSXW_SB({addr}, {t});")
            } else {
                format!("PSXW_SB({addr}, {t}); psxw_store_check({addr}, 1u);")
            }
        }
        Op::Sh => {
            if i.rs == 29 {
                format!("PSXW_SH({addr}, {t});")
            } else {
                format!("PSXW_SH({addr}, {t}); psxw_store_check({addr}, 2u);")
            }
        }
        Op::Sw => {
            if i.rs == 29 {
                format!("PSXW_SW({addr}, {t});")
            } else {
                format!("PSXW_SW({addr}, {t}); psxw_store_check({addr}, 4u);")
            }
        }
        Op::Swl => {
            if i.rs == 29 {
                format!("psxw_swl({addr}, {t});")
            } else {
                format!("psxw_swl({addr}, {t}); psxw_store_check(({addr}) & ~3u, 4u);")
            }
        }
        Op::Swr => {
            if i.rs == 29 {
                format!("psxw_swr({addr}, {t});")
            } else {
                format!("psxw_swr({addr}, {t}); psxw_store_check(({addr}) & ~3u, 4u);")
            }
        }
        Op::Lwc2 => format!("psx_gte_mtc2({}, PSXW_LW({addr}));", i.rt),
        Op::Swc2 => {
            if i.rs == 29 {
                format!("PSXW_SW({addr}, psx_gte_mfc2({}));", i.rt)
            } else {
                format!("PSXW_SW({addr}, psx_gte_mfc2({})); psxw_store_check({addr}, 4u);", i.rt)
            }
        }
        Op::Syscall => write(2, format!("psxw_syscall({}, {}, {}, {})", reg(4, ov), reg(5, ov), reg(6, ov), reg(7, ov)), false),
        Op::Break => format!("__psxw_break(0x{:X});", (i.word >> 6) & 0xF_FFFF),
        Op::Invalid
        | Op::Jr
        | Op::Jalr
        | Op::J
        | Op::Jal
        | Op::Beq
        | Op::Bne
        | Op::Blez
        | Op::Bgtz
        | Op::Bltz
        | Op::Bgez
        | Op::Bltzal
        | Op::Bgezal => unreachable!("{:?} is not a plain statement", i.op),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{MODELLED, PUBLISHED};

    /// The registers a statement assigns (`rN = `) and the ones it reads.
    fn regs(s: &str) -> (BTreeSet<u8>, BTreeSet<u8>) {
        let (mut assigned, mut read) = (BTreeSet::new(), BTreeSet::new());
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let starts = b[i] == b'r' && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_'));
            let digits = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
            if starts && digits > 0 {
                let r: u8 = s[i + 1..i + 1 + digits].parse().unwrap();
                let rest = &s[i + 1 + digits..];
                if rest.starts_with(" = ") { assigned.insert(r) } else { read.insert(r) };
                i += 1 + digits;
            } else {
                i += 1;
            }
        }
        (assigned, read)
    }

    /// `Insn::reads` and `Insn::writes` are the emitter's account of every
    /// plain instruction the decoder produces: each statement assigns
    /// exactly `writes()` and reads only within `reads()`, and only
    /// `PUBLISHED` registers are published. The transport proof and the
    /// constant propagation take effects from those two functions, and
    /// the proof follows only `MODELLED` instructions.
    #[test]
    fn transport_model_matches_the_emitter() {
        let mut ops: Vec<Op> = Vec::new();
        for primary in 0..64u32 {
            for r in 0..32u32 {
                for sub in 0..64u32 {
                    let op = crate::decode::decode(primary << 26 | r << 21 | r << 16 | sub).op;
                    if !ops.contains(&op) {
                        ops.push(op);
                    }
                }
            }
        }
        let insn = |op: Op, rd: u8| Insn { word: 1, op, rs: 8, rt: 9, rd, sa: 3, simm: 4, uimm: 4, target: 0 };
        let plain: Vec<Op> = ops.into_iter().filter(|op| *op != Op::Invalid && !op.has_delay_slot()).collect();
        assert!(MODELLED.iter().all(|op| plain.contains(op) || op.has_delay_slot()));
        for &op in &plain {
            for keep in [false, true] {
                let i = insn(op, 10);
                let s = stmt(&i, 0x8001_0000, &None, keep);
                let (assigned, read) = regs(&s);
                assert_eq!(assigned, i.writes().into_iter().collect(), "{op:?}: {s}");
                assert!(read.iter().all(|&r| i.reads() & (1 << r) != 0), "{op:?} reads {read:?} beyond {:#x}: {s}", i.reads());
            }
        }
        for r in 1..32u8 {
            let s = stmt(&Insn { rt: 0, ..insn(Op::Addu, r) }, 0x8001_0000, &None, false);
            assert_eq!(s.contains("psxw_gp_set") || s.contains("psxw_sp_set"), PUBLISHED & (1 << r) != 0, "r{r}: {s}");
        }
    }
}
