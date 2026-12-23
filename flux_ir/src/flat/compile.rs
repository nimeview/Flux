//! From nested IR to [`FlatFn`]s.
//!
//! The IR is a stack machine; here its stack exists only at compile time, as
//! a list of [`Operand`]s. Operand number `j` owns temporary register
//! `locals + hidden + j`, but reading a local or a constant emits nothing
//! until the value is used.

use std::collections::{BTreeSet, HashMap, HashSet};

use flux_value::{Name, Names};

use super::moves::move_last_uses;
use super::{
    Arith, Bits, Bodies, Cmp, FlatFn, FlatProgram, Node, Op, Place, Refused, Reg, Shape, Step,
    Variant, Wrap,
};
use crate::{CompiledProgram, Inst, IrStmt, IrValue, NodeKind, PlaceOp, PlaceStep};
use crate::{SourceLoc, StmtBlock};

/// Why code cannot be compiled.
enum Stop {
    /// A number in it does not fit its instruction.
    TooLarge,
    /// Lowering does not produce such code.
    Unsupported,
}

impl From<std::num::TryFromIntError> for Stop {
    fn from(_: std::num::TryFromIntError) -> Self {
        Stop::TooLarge
    }
}

type Result<T = ()> = std::result::Result<T, Stop>;

/// A longer array literal is built in pieces of this many elements, so that
/// its length is not bounded by the number of registers.
const PIECE: usize = 1024;

/// The highest instruction a conditional jump can name.
const NEAR: usize = u16::MAX as usize;

/// Compiles every function and every other body that has code.
pub fn compile(program: &CompiledProgram) -> std::result::Result<FlatProgram, Refused> {
    let mut out = FlatProgram {
        nodes: program.nodes.len(),
        templates: program.templates.len(),
        ..Default::default()
    };
    // A later function of the same name replaces an earlier one, as in the
    // executor's table.
    let functions: HashMap<&str, usize> = program
        .functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.name.as_str(), i))
        .collect();
    out.params = program
        .functions
        .iter()
        .map(|f| u16::try_from(f.params.len()).unwrap_or(u16::MAX))
        .collect();
    let members: HashSet<usize> = program
        .templates
        .iter()
        .flat_map(|t| t.nodes.iter().copied())
        .collect();
    let member_events: HashSet<&str> = program
        .templates
        .iter()
        .flat_map(|t| t.events.iter().map(String::as_str))
        .collect();
    let mut nodes = HashMap::new();
    for (at, node) in program.nodes.iter().enumerate() {
        if member_events.contains(node.name.as_str()) {
            continue;
        }
        let Ok(n) = u16::try_from(at) else {
            return Err(Refused {
                name: node.name.clone(),
                too_large: true,
            });
        };
        let own = members.contains(&at);
        nodes.insert(node.name.as_str(), Node { own, n });
    }
    let scope = Scope {
        program,
        functions,
        nodes,
    };
    let mut tables = Tables::default();
    let mut refused = None;
    let mut add = |name: &str, params: usize, keeps_args: bool, code: Code<'_>| {
        if matches!(code, Code::None) {
            out.fns.push(None);
            return out.fns.len();
        }
        let body = Body {
            name,
            params,
            keeps_args,
            code,
        };
        let compiled = body.compile(&scope, &mut tables).map_err(|stop| {
            refused.get_or_insert_with(|| Refused {
                name: name.to_string(),
                too_large: matches!(stop, Stop::TooLarge),
            });
        });
        out.fns.push(compiled.ok());
        out.fns.len()
    };
    let mut at = 0;
    for f in &program.functions {
        at = add(&f.name, f.params.len(), false, Code::Stmts(&f.body));
    }
    let mut bodies = Bodies {
        nodes: at,
        ..Default::default()
    };
    for node in &program.nodes {
        let code = match node.kind {
            NodeKind::Derived => Code::Expr(&node.code),
            _ => Code::None,
        };
        at = add(&node.name, 0, true, code);
    }
    bodies.watches = at;
    for w in &program.watches {
        let prev = usize::from(w.prev.is_some());
        at = add("watch", prev, true, Code::Stmts(&w.body));
    }
    bodies.handlers = at;
    for h in &program.on_handlers {
        at = add(&h.event, h.params.len(), true, Code::Stmts(&h.body));
    }
    bodies.init = at;
    for stmt in &program.init_stmts {
        at = add("init", 0, true, Code::One(stmt));
    }
    for template in &program.templates {
        bodies.templates.push(at);
        for stmt in &template.init_stmts {
            at = add(&template.name, 0, true, Code::One(stmt));
        }
    }
    if let Some(refused) = refused {
        return Err(refused);
    }
    out.bodies = bodies;
    out.consts = tables.consts;
    for f in out.fns.iter_mut().flatten() {
        let hint = |name: &Name| {
            let mut found = tables
                .shapes
                .iter()
                .filter_map(|s| s.names.position(*name, 0));
            found
                .next()
                .and_then(|at| u16::try_from(at).ok())
                .unwrap_or(0)
        };
        f.hints = f.names.iter().map(hint).collect();
    }
    out.shapes = tables.shapes;
    out.variants = tables.variants;
    // An instance ends when its last holder goes, and a program can tell
    // when: with components, a value stays in its variable to the end.
    if program.templates.is_empty() {
        let mut fns = std::mem::take(&mut out.fns);
        for f in fns.iter_mut().flatten() {
            move_last_uses(f, &out);
        }
        out.fns = fns;
    }
    Ok(out)
}

/// What a global name can mean.
struct Scope<'a> {
    program: &'a CompiledProgram,
    functions: HashMap<&'a str, usize>,
    nodes: HashMap<&'a str, Node>,
}

enum Code<'a> {
    None,
    Stmts(&'a StmtBlock),
    /// One statement, whose place in the source is not known.
    One(&'a IrStmt),
    Expr(&'a [Inst]),
}

struct Body<'a> {
    name: &'a str,
    params: usize,
    /// Who runs it holds its arguments until it ends.
    keeps_args: bool,
    code: Code<'a>,
}

/// What functions share, built up as they are compiled.
#[derive(Default)]
struct Tables {
    consts: Vec<IrValue>,
    const_ids: HashMap<ConstKey, u32>,
    shapes: Vec<Shape>,
    variants: Vec<Variant>,
}

/// A constant's identity: floats by their bits, so `-0.0` is not `0.0`.
#[derive(PartialEq, Eq, Hash)]
enum ConstKey {
    Int(i128),
    Float(u64),
    Bool(bool),
    String(String),
    Unit,
}

impl Tables {
    fn constant(&mut self, v: &IrValue) -> Result<u32> {
        let key = match v {
            IrValue::Int(n) => ConstKey::Int(*n),
            IrValue::Float(n) => ConstKey::Float(n.to_bits()),
            IrValue::Bool(b) => ConstKey::Bool(*b),
            IrValue::String(s) => ConstKey::String(s.clone()),
            IrValue::Unit => ConstKey::Unit,
        };
        if let Some(&k) = self.const_ids.get(&key) {
            return Ok(k);
        }
        let k = u32::try_from(self.consts.len())?;
        self.consts.push(v.clone());
        self.const_ids.insert(key, k);
        Ok(k)
    }

    fn variant(&mut self, variant: Variant) -> Result<u16> {
        let at = self.variants.iter().position(|v| *v == variant);
        let at = at.unwrap_or_else(|| {
            self.variants.push(variant);
            self.variants.len() - 1
        });
        u16::try_from(at).map_err(Stop::from)
    }

    fn shape(&mut self, shape: Shape) -> Result<u16> {
        if let Some(at) = self.shapes.iter().position(|s| *s == shape) {
            return u16::try_from(at).map_err(Stop::from);
        }
        let id = u16::try_from(self.shapes.len())?;
        self.shapes.push(shape);
        Ok(id)
    }
}

impl Body<'_> {
    fn compile(&self, scope: &Scope<'_>, tables: &mut Tables) -> Result<FlatFn> {
        let params = u16::try_from(self.params)?;
        let mut locals = u32::from(params);
        match self.code {
            Code::Stmts(block) => count_locals(block, &mut locals),
            Code::One(stmt) => count_locals(std::slice::from_ref(stmt), &mut locals),
            Code::Expr(code) => count_code(code, &mut locals),
            Code::None => return Err(Stop::Unsupported),
        }
        let slots = u16::try_from(locals)?;
        // The caller of a function keeps its arguments until it returns, and
        // an instance's end is visible: a parameter that is written is kept
        // in a local of its own.
        let keep = !self.keeps_args && !scope.program.templates.is_empty();
        // Which locals may hold a shared value, and which parameters are
        // written, is known only at the end, yet decides what a read of one
        // gives: repeat until nothing is added.
        let mut shared: BTreeSet<Reg> = (0..params).collect();
        let mut written: BTreeSet<Reg> = BTreeSet::new();
        loop {
            let known = (shared.len(), written.len());
            let kept = if keep { written.len() as u16 } else { 0 };
            let locals = slots.checked_add(kept).ok_or(Stop::TooLarge)?;
            let mut cx = Compiler {
                scope,
                tables,
                params,
                locals,
                hidden: 0,
                regs: locals,
                shared,
                fixed: (0..params).filter(|p| !written.contains(p)).collect(),
                written,
                stack: Vec::new(),
                code: Vec::new(),
                jumps: Vec::new(),
                names: Vec::new(),
                places: Vec::new(),
                locs: Vec::new(),
                loc: None,
                label: 0,
                bound: Bound {
                    dead: false,
                    slots: (0..locals).map(|s| s < params).collect(),
                },
                loops: Vec::new(),
                alias: HashMap::new(),
            };
            if keep {
                let from: Vec<Reg> = cx.written.iter().copied().collect();
                for (d, a) in (slots..).zip(from) {
                    cx.shared.insert(d);
                    cx.emit(Op::Copy { d, a });
                }
            }
            match self.code {
                Code::Stmts(block) => cx.tail_stmts(block)?,
                Code::One(stmt) => {
                    cx.stmt(stmt)?;
                    cx.tail_stmts(&StmtBlock::default())?;
                }
                Code::Expr(code) => cx.tail_expr(code)?,
                Code::None => return Err(Stop::Unsupported),
            }
            if (cx.shared.len(), cx.written.len()) == known {
                cx.link()?;
                return Ok(FlatFn {
                    name: self.name.to_string(),
                    params,
                    locals,
                    regs: cx.regs,
                    code: cx.code,
                    names: cx.names,
                    hints: Vec::new(),
                    places: cx.places,
                    locs: cx.locs,
                    release: cx.shared.into_iter().collect(),
                });
            }
            shared = cx.shared;
            written = cx.written;
        }
    }
}

/// A value the IR's stack would hold.
#[derive(Clone, Copy)]
enum Operand {
    /// A local, read when used.
    Local(Reg),
    /// In its own temporary. `plain`: surely a number or Boolean.
    Temp {
        reg: Reg,
        plain: bool,
    },
    Small(i16),
    Const {
        k: u32,
        plain: bool,
    },
}

/// Which locals surely have a value here. Reading another one would be a
/// mistake in lowering, and is refused.
#[derive(Clone)]
struct Bound {
    /// Unreachable: any claim holds.
    dead: bool,
    slots: Vec<bool>,
}

impl Bound {
    fn join(&mut self, other: &Bound) {
        if other.dead {
            return;
        }
        if self.dead {
            *self = other.clone();
            return;
        }
        for (a, b) in self.slots.iter_mut().zip(&other.slots) {
            *a &= b;
        }
    }

    fn covers(&self, other: &Bound) -> bool {
        self.dead || self.slots.iter().zip(&other.slots).all(|(a, b)| *a || !*b)
    }
}

struct Loop {
    /// Operands below this belong to code around the loop.
    height: Reg,
    /// What was bound when the loop began.
    entry: Bound,
    breaks: Vec<usize>,
    continues: Vec<usize>,
}

struct Compiler<'a> {
    scope: &'a Scope<'a>,
    tables: &'a mut Tables,
    params: u16,
    locals: u16,
    /// Temporaries `for` loops around this point keep.
    hidden: u16,
    regs: u16,
    shared: BTreeSet<Reg>,
    /// The parameters something writes, as far as seen.
    written: BTreeSet<Reg>,
    /// The parameters nothing was seen to write when this pass began.
    fixed: BTreeSet<Reg>,
    stack: Vec<Operand>,
    code: Vec<Op>,
    /// Where each jump goes. The instructions get it at the end: see `link`.
    jumps: Vec<(usize, usize)>,
    names: Vec<Name>,
    places: Vec<Place>,
    locs: Vec<Option<SourceLoc>>,
    loc: Option<SourceLoc>,
    /// Something jumps here: instructions before it must stay as they are.
    label: usize,
    bound: Bound,
    loops: Vec<Loop>,
    /// Locals that are another name for a parameter: what a `match` looks at.
    alias: HashMap<Reg, Reg>,
}

impl Compiler<'_> {
    // ---- instructions and registers ----

    fn emit(&mut self, op: Op) -> usize {
        self.code.push(op);
        self.locs.push(self.loc);
        self.code.len() - 1
    }

    fn name(&mut self, name: &str) -> Result<u16> {
        let at = self.names.iter().position(|n| **n == *name);
        let at = at.unwrap_or_else(|| {
            self.names.push(name.into());
            self.names.len() - 1
        });
        u16::try_from(at).map_err(Stop::from)
    }

    fn place(&mut self, place: Place) -> Result<u16> {
        let at = self.places.iter().position(|p| *p == place);
        let at = at.unwrap_or_else(|| {
            self.places.push(place);
            self.places.len() - 1
        });
        u16::try_from(at).map_err(Stop::from)
    }

    /// The temporary the next operand pushed will own.
    fn next(&self) -> Result<Reg> {
        let at = usize::from(self.locals) + usize::from(self.hidden) + self.stack.len();
        // Room for the few registers past it that instructions use.
        u16::try_from(at)
            .ok()
            .filter(|&r| r < u16::MAX - 8)
            .ok_or(Stop::TooLarge)
    }

    fn touch(&mut self, r: Reg) {
        self.regs = self.regs.max(r + 1);
    }

    /// Pushes a result, and gives the register it must be written to.
    fn push_temp(&mut self, plain: bool) -> Result<Reg> {
        let reg = self.next()?;
        self.touch(reg);
        self.stack.push(Operand::Temp { reg, plain });
        Ok(reg)
    }

    fn pop(&mut self) -> Result<Operand> {
        self.stack.pop().ok_or(Stop::Unsupported)
    }

    fn is_plain(&self, o: Operand) -> bool {
        match o {
            Operand::Local(r) => !self.shared.contains(&r),
            Operand::Temp { plain, .. } | Operand::Const { plain, .. } => plain,
            Operand::Small(_) => true,
        }
    }

    /// The register that holds `o`; a constant is first put in `at`.
    fn reg(&mut self, o: Operand, at: Reg) -> Reg {
        match o {
            Operand::Local(r) | Operand::Temp { reg: r, .. } => r,
            Operand::Small(k) => {
                self.touch(at);
                self.emit(Op::Small { d: at, k });
                at
            }
            Operand::Const { k, .. } => {
                self.touch(at);
                self.emit(Op::Const { d: at, k });
                at
            }
        }
    }

    /// Puts `o` in register `d`.
    fn put(&mut self, o: Operand, d: Reg) {
        self.touch(d);
        match o {
            Operand::Local(a) if a != d => {
                self.emit(Op::Copy { d, a });
            }
            Operand::Temp { reg: a, .. } if a != d => {
                if !self.retarget(a, d) {
                    self.emit(Op::Take { d, a });
                }
            }
            Operand::Local(_) | Operand::Temp { .. } => {}
            Operand::Small(_) | Operand::Const { .. } => {
                self.reg(o, d);
            }
        }
    }

    /// Makes the instruction that just wrote temporary `from` write `to`.
    fn retarget(&mut self, from: Reg, to: Reg) -> bool {
        if self.code.len() <= self.label {
            return false;
        }
        let Some(op) = self.code.last_mut() else {
            return false;
        };
        match op {
            // Overwriting `d` is also what releases a container in `a`.
            Op::Index { a, .. }
            | Op::IndexField { a, .. }
            | Op::Field { a, .. }
            | Op::Payload { a, .. }
            | Op::PayloadField { a, .. }
            | Op::IsVariant { a, .. }
            | Op::Member { a, .. }
            | Op::Len { a, .. }
                if *a == from =>
            {
                false
            }
            Op::Copy { d, .. }
            | Op::Take { d, .. }
            | Op::Small { d, .. }
            | Op::Const { d, .. }
            | Op::Add { d, .. }
            | Op::Sub { d, .. }
            | Op::Mul { d, .. }
            | Op::Div { d, .. }
            | Op::Rem { d, .. }
            | Op::AddSmall { d, .. }
            | Op::SubSmall { d, .. }
            | Op::Neg { d, .. }
            | Op::Not { d, .. }
            | Op::Bits { d, .. }
            | Op::BitNot { d, .. }
            | Op::Compare { d, .. }
            | Op::ToInt { d, .. }
            | Op::ToFloat { d, .. }
            | Op::Array { d, .. }
            | Op::Index { d, .. }
            | Op::Len { d, .. }
            | Op::Sqrt { d, .. }
            | Op::Struct { d, .. }
            | Op::Field { d, .. }
            | Op::IndexField { d, .. }
            | Op::Variant { d, .. }
            | Op::Enum { d, .. }
            | Op::EnumFields { d, .. }
            | Op::Wrap { d, .. }
            | Op::IsVariant { d, .. }
            | Op::Payload { d, .. }
            | Op::PayloadField { d, .. }
            | Op::Call { d, .. }
            | Op::Library { d, .. }
            | Op::CallNamed { d, .. }
            | Op::Closure { d, .. }
            | Op::CallValue { d, .. }
            | Op::Read { d, .. }
            | Op::SourcePart { d, .. }
            | Op::Member { d, .. }
            | Op::Construct { d, .. }
            | Op::CallMember { d, .. }
                if *d == from =>
            {
                *d = to;
                true
            }
            _ => false,
        }
    }

    /// Releases the temporaries from `low` up to the next free one.
    fn drop_from(&mut self, low: Reg) -> Result {
        let next = self.next()?;
        let holds = self.hidden > 0 || self.stack.iter().any(|o| !self.is_plain(*o));
        if next > low && holds {
            self.touch(next - 1);
            self.emit(Op::Drop {
                a: low,
                n: next - low,
            });
        }
        Ok(())
    }

    fn discard(&mut self, o: Operand) {
        if let Operand::Temp { reg, plain: false } = o {
            self.emit(Op::Drop { a: reg, n: 1 });
        }
    }

    // ---- jumps ----

    fn here(&mut self) -> usize {
        self.label = self.code.len();
        self.label
    }

    fn patch(&mut self, jumps: &[usize]) {
        if !jumps.is_empty() {
            let to = self.here();
            self.aim(jumps, to);
        }
    }

    fn aim(&mut self, jumps: &[usize], to: usize) {
        self.jumps.extend(jumps.iter().map(|&at| (at, to)));
    }

    /// Gives the jumps their targets. A conditional jump can name only the
    /// first instructions of a very long function: one that goes further
    /// goes through a plain jump, and those are put before the code.
    fn link(&mut self) -> Result {
        let mut far: Vec<usize> = Vec::new();
        if self.code.len() > NEAR {
            let conditional =
                |&&(at, _): &&(usize, usize)| !matches!(self.code[at], Op::Jump { .. });
            let targets = self.jumps.iter().filter(conditional).map(|&(_, to)| to);
            far = targets.collect::<BTreeSet<_>>().into_iter().collect();
            // The code moves by one jump per far target, and one over them.
            let moved = far.len() + 1;
            far.retain(|to| to + moved > NEAR);
        }
        let moved = if far.is_empty() { 0 } else { far.len() + 1 };
        for &(at, to) in &self.jumps {
            let conditional = !matches!(self.code[at], Op::Jump { .. });
            let through = far.binary_search(&to).ok().filter(|_| conditional);
            let to = through.map_or(to + moved, |i| i + 1);
            self.code[at].set_target(to)?;
        }
        if moved > 0 {
            let over = std::iter::once(moved);
            let first = over.chain(far.iter().map(|to| to + moved));
            let first = first.map(|to| {
                Ok(Op::Jump {
                    t: u32::try_from(to)?,
                })
            });
            let first = first.collect::<Result<Vec<_>>>()?;
            self.locs.splice(0..0, first.iter().map(|_| None));
            self.code.splice(0..0, first);
        }
        Ok(())
    }

    // ---- locals ----

    /// Writes local `slot`. Operands that still mean its old value get it first.
    fn write_local(&mut self, slot: u32, value: Operand) -> Result {
        let slot = self.slot(slot)?;
        self.before_write(slot)?;
        if !self.is_plain(value) {
            self.shared.insert(slot);
        }
        self.put(value, slot);
        self.bound.slots[usize::from(slot)] = true;
        Ok(())
    }

    fn slot(&self, slot: u32) -> Result<Reg> {
        u16::try_from(slot)
            .ok()
            .filter(|&s| s < self.locals)
            .ok_or(Stop::Unsupported)
    }

    fn before_write(&mut self, slot: Reg) -> Result {
        // A parameter may have a second name only if nothing writes it: if
        // something does after all, the next pass gives it none.
        if slot < self.params {
            self.written.insert(slot);
        }
        if self.alias.contains_key(&slot) {
            return Err(Stop::Unsupported);
        }
        self.settle(|o| matches!(o, Operand::Local(s) if s == slot));
        Ok(())
    }

    /// Copies the chosen operands into their own temporaries.
    fn settle(&mut self, which: impl Fn(Operand) -> bool) {
        for j in 0..self.stack.len() {
            let o = self.stack[j];
            if matches!(o, Operand::Local(_)) && which(o) {
                let reg = self.locals + self.hidden + j as u16;
                let plain = self.is_plain(o);
                self.put(o, reg);
                self.stack[j] = Operand::Temp { reg, plain };
            }
        }
    }

    /// Before code that may be skipped: a copy made inside it would be
    /// missing when it is.
    fn settle_for(&mut self, code: &[Inst]) {
        if writes(code) {
            self.settle(|_| true);
        }
    }

    fn read_local(&mut self, slot: u32) -> Result<Reg> {
        let slot = self.slot(slot)?;
        if self.bound.dead || self.bound.slots[usize::from(slot)] {
            Ok(self.alias.get(&slot).copied().unwrap_or(slot))
        } else {
            Err(Stop::Unsupported)
        }
    }

    // ---- expressions ----

    /// Compiles a whole expression, which leaves one value.
    fn expr(&mut self, code: &[Inst]) -> Result<Operand> {
        if code.is_empty() {
            return self.unit();
        }
        let before = self.stack.len();
        match code {
            [cond @ .., Inst::LazyIf {
                then_branch,
                else_branch,
            }] if !cond.is_empty() => {
                if is_last_arm(cond, else_branch) {
                    return self.expr(then_branch);
                }
                self.settle_for(code);
                let skip = self.jump(cond, false)?;
                self.branches(then_branch, else_branch, &skip)?;
            }
            _ => self.run(code)?,
        }
        if self.stack.len() != before + 1 {
            return Err(Stop::Unsupported);
        }
        self.pop()
    }

    fn unit(&mut self) -> Result<Operand> {
        let k = self.tables.constant(&IrValue::Unit)?;
        Ok(Operand::Const { k, plain: true })
    }

    /// Both branches of a condition into one pushed value; `skip` jumps to
    /// the second.
    fn branches(&mut self, then_branch: &[Inst], else_branch: &[Inst], skip: &[usize]) -> Result {
        let at = self.next()?;
        let start = self.bound.clone();
        let a = self.expr(then_branch)?;
        let mut plain = self.is_plain(a);
        self.put(a, at);
        let end = self.emit(Op::Jump { t: 0 });
        let after_then = std::mem::replace(&mut self.bound, start);
        self.patch(skip);
        self.here();
        let b = self.expr(else_branch)?;
        plain &= self.is_plain(b);
        self.put(b, at);
        self.patch(&[end]);
        self.bound.join(&after_then);
        self.push_temp(plain)?;
        Ok(())
    }

    /// Jumps taken when the condition `code` is `when`; otherwise falls through.
    fn jump(&mut self, code: &[Inst], when: bool) -> Result<Vec<usize>> {
        // A match's last arm, `while true`.
        if let [Inst::Const(IrValue::Bool(value))] = code {
            return Ok(if *value == when {
                vec![self.emit(Op::Jump { t: 0 })]
            } else {
                Vec::new()
            });
        }
        if let Some((last, left)) = code.split_last() {
            match last {
                Inst::VariantTagEq(variant) | Inst::EnumTagEq(variant) => {
                    self.run(left)?;
                    let o = self.pop()?;
                    let at = self.next()?;
                    let a = self.reg(o, at);
                    let n = self.name(variant)?;
                    return Ok(vec![self.emit(Op::JumpVariant { when, a, n, t: 0 })]);
                }
                Inst::Not => return self.jump(left, !when),
                Inst::ShortAnd(right) | Inst::ShortOr(right) => {
                    self.settle_for(right);
                    // The value of the left side that decides the result.
                    let decides = matches!(last, Inst::ShortOr(_));
                    let mut early = self.jump(left, decides)?;
                    let skipped = self.bound.clone();
                    let mut late = self.jump(right, when)?;
                    if decides == when {
                        late.append(&mut early);
                    } else {
                        self.patch(&early);
                    }
                    self.bound.join(&skipped);
                    return Ok(late);
                }
                _ => {}
            }
            if let Some(c) = comparison(last) {
                self.run(left)?;
                let b = self.pop()?;
                let a = self.pop()?;
                let at = self.next()?;
                let a = self.reg(a, at);
                let op = if let Operand::Small(k) = b {
                    if when {
                        Op::JumpCmpSmall { c, a, k, t: 0 }
                    } else {
                        Op::JumpNotSmall { c, a, k, t: 0 }
                    }
                } else {
                    let b = self.reg(b, at + 1);
                    if when {
                        Op::JumpCmp { c, a, b, t: 0 }
                    } else {
                        Op::JumpNot { c, a, b, t: 0 }
                    }
                };
                return Ok(vec![self.emit(op)]);
            }
        }
        let o = self.expr(code)?;
        let at = self.next()?;
        let a = self.reg(o, at);
        Ok(vec![self.emit(Op::JumpIf { when, a, t: 0 })])
    }

    /// Runs `code` on the compile-time stack.
    fn run(&mut self, code: &[Inst]) -> Result {
        let long = |inst: &Inst| matches!(inst, Inst::MakeArray(n) if *n > PIECE);
        if code.iter().any(long) {
            return self.run_long(code);
        }
        for inst in code {
            self.inst(inst)?;
        }
        Ok(())
    }

    /// `run` of code with long array literals, built piece by piece.
    fn run_long(&mut self, code: &[Inst]) -> Result {
        let ends = piece_ends(code)?;
        for (at, inst) in code.iter().enumerate() {
            match inst {
                Inst::MakeArray(n) if *n > PIECE => {
                    let last = (n - 1) % PIECE + 1;
                    self.piece(last, false)?;
                }
                _ => self.inst(inst)?,
            }
            // Of arrays inside one another, the inner one ends first.
            for &first in ends.get(&at).into_iter().flatten() {
                self.piece(PIECE, first)?;
            }
        }
        Ok(())
    }

    /// Makes the top `n` operands an array, and unless it is the `first`
    /// piece, appends it to the one below them.
    fn piece(&mut self, n: usize, first: bool) -> Result {
        let a = self.gather(n)?;
        let n = u16::try_from(n)?;
        if first {
            let d = self.push_temp(false)?;
            self.emit(Op::Array { d, a, n });
            return Ok(());
        }
        let Some(&Operand::Temp { reg, .. }) = self.stack.last() else {
            return Err(Stop::Unsupported);
        };
        self.emit(Op::Extend { d: reg, a, n });
        Ok(())
    }

    fn unary(&mut self, plain: bool, op: impl FnOnce(Reg, Reg) -> Op) -> Result {
        let a = self.pop()?;
        let at = self.next()?;
        let a = self.reg(a, at);
        let d = self.push_temp(plain)?;
        self.emit(op(d, a));
        Ok(())
    }

    fn binary(&mut self, plain: bool, op: impl FnOnce(Reg, Reg, Reg) -> Op) -> Result {
        let b = self.pop()?;
        let a = self.pop()?;
        let at = self.next()?;
        let a = self.reg(a, at);
        let b = self.reg(b, at + 1);
        let d = self.push_temp(plain)?;
        self.emit(op(d, a, b));
        Ok(())
    }

    fn arith(&mut self, op: Arith) -> Result {
        let [.., a, b] = self.stack[..] else {
            return Err(Stop::Unsupported);
        };
        // `+` on two strings is the only result that is not a number.
        let plain = op != Arith::Add || self.is_plain(a) || self.is_plain(b);
        if let (Operand::Small(k), Arith::Add | Arith::Sub) = (b, op) {
            self.pop()?;
            return self.unary(plain, |d, a| match op {
                Arith::Add => Op::AddSmall { d, a, k },
                _ => Op::SubSmall { d, a, k },
            });
        }
        self.binary(plain, |d, a, b| match op {
            Arith::Add => Op::Add { d, a, b },
            Arith::Sub => Op::Sub { d, a, b },
            Arith::Mul => Op::Mul { d, a, b },
            Arith::Div => Op::Div { d, a, b },
            Arith::Rem => Op::Rem { d, a, b },
        })
    }

    /// Moves the top `n` operands into consecutive temporaries and pops them.
    fn gather(&mut self, n: usize) -> Result<Reg> {
        let from = self.stack.len().checked_sub(n).ok_or(Stop::Unsupported)?;
        self.next()?;
        for j in from..self.stack.len() {
            let reg = self.locals + self.hidden + j as u16;
            let o = self.stack[j];
            self.put(o, reg);
        }
        self.stack.truncate(from);
        let at = self.next()?;
        self.touch(at);
        Ok(at)
    }

    fn inst(&mut self, inst: &Inst) -> Result {
        if let Some(c) = comparison(inst) {
            return self.binary(true, |d, a, b| Op::Compare { c, d, a, b });
        }
        match inst {
            Inst::Const(value) => {
                let o = match value {
                    IrValue::Int(n) => match i16::try_from(*n) {
                        Ok(k) => Operand::Small(k),
                        Err(_) => Operand::Const {
                            k: self.tables.constant(value)?,
                            plain: true,
                        },
                    },
                    _ => Operand::Const {
                        k: self.tables.constant(value)?,
                        plain: !matches!(value, IrValue::String(_)),
                    },
                };
                self.next()?;
                self.stack.push(o);
            }
            Inst::LoadLocal { slot, .. } => {
                let slot = self.read_local(*slot)?;
                self.next()?;
                self.stack.push(Operand::Local(slot));
            }
            Inst::TakeLocal { slot, .. } => {
                let slot = self.read_local(*slot)?;
                self.before_write(slot)?;
                let plain = !self.shared.contains(&slot);
                let d = self.push_temp(plain)?;
                self.emit(Op::Take { d, a: slot });
                self.bound.slots[usize::from(slot)] = false;
            }
            Inst::BindLocal { slot, name } => {
                let value = self.pop()?;
                match value {
                    Operand::Local(p) if self.fixed.contains(&p) && name.starts_with(MATCH) => {
                        let slot = self.slot(*slot)?;
                        self.alias.insert(slot, p);
                        self.bound.slots[usize::from(slot)] = true;
                    }
                    _ => self.write_local(*slot, value)?,
                }
            }
            Inst::Block(stmts) => {
                self.settle(|_| true);
                self.stmts(stmts)?;
            }
            Inst::Add => self.arith(Arith::Add)?,
            Inst::Sub => self.arith(Arith::Sub)?,
            Inst::Mul => self.arith(Arith::Mul)?,
            Inst::Div => self.arith(Arith::Div)?,
            Inst::Rem => self.arith(Arith::Rem)?,
            Inst::Neg => self.unary(true, |d, a| Op::Neg { d, a })?,
            Inst::Not => self.unary(true, |d, a| Op::Not { d, a })?,
            Inst::BitNot => self.unary(true, |d, a| Op::BitNot { d, a })?,
            Inst::BitAnd => self.bits(Bits::And)?,
            Inst::BitOr => self.bits(Bits::Or)?,
            Inst::BitXor => self.bits(Bits::Xor)?,
            Inst::Shl => self.bits(Bits::Shl)?,
            Inst::Shr => self.bits(Bits::Shr)?,
            Inst::ShortAnd(right) | Inst::ShortOr(right) => {
                self.settle_for(right);
                let left = self.pop()?;
                let at = self.next()?;
                self.put(left, at);
                // The left value stays as the result when it decides.
                let when = matches!(inst, Inst::ShortOr(_));
                let end = self.emit(Op::JumpIf { when, a: at, t: 0 });
                let skipped = self.bound.clone();
                let right = self.expr(right)?;
                self.put(right, at);
                self.patch(&[end]);
                self.bound.join(&skipped);
                self.push_temp(true)?;
            }
            Inst::LazyIf {
                then_branch,
                else_branch,
            } => {
                self.settle_for(then_branch);
                self.settle_for(else_branch);
                let cond = self.pop()?;
                let at = self.next()?;
                let a = self.reg(cond, at);
                let skip = self.emit(Op::JumpIf {
                    when: false,
                    a,
                    t: 0,
                });
                self.branches(then_branch, else_branch, &[skip])?;
            }
            Inst::Index => {
                // An index that is not a number is a map key.
                self.binary(false, |d, a, i| Op::Index { d, a, i })?;
            }
            Inst::FieldGet(field) => {
                let f = self.name(field)?;
                if let (Some(&Operand::Temp { reg, .. }), true, Ok(f)) = (
                    self.stack.last(),
                    self.code.len() > self.label,
                    u8::try_from(f),
                ) {
                    if let Some(last) = self.code.last_mut() {
                        if let Op::Index { d, a, i } = *last {
                            // `a` itself may be the temporary it overwrites.
                            if d == reg {
                                *last = Op::IndexField { f, d, a, i };
                                return Ok(());
                            }
                        }
                    }
                }
                self.unary(false, |d, a| Op::Field { d, a, f })?;
            }
            Inst::MakeArray(n) => {
                let a = self.gather(*n)?;
                let n = u16::try_from(*n)?;
                let d = self.push_temp(false)?;
                self.emit(Op::Array { d, a, n });
            }
            Inst::MakeUserStruct { type_name, fields } => {
                let mut sorted = Vec::with_capacity(fields.len());
                for (at, field) in fields.iter().enumerate() {
                    let at = u16::try_from(at)?;
                    sorted.push((*field, at));
                }
                sorted.sort();
                if sorted.windows(2).any(|w| w[0].0 == w[1].0) {
                    return Err(Stop::Unsupported);
                }
                let s = self.tables.shape(Shape {
                    type_name: *type_name,
                    names: Names::new(&sorted.iter().map(|(n, _)| *n).collect::<Vec<_>>()),
                    order: sorted.iter().map(|(_, at)| *at).collect(),
                })?;
                let a = self.gather(fields.len())?;
                let d = self.push_temp(false)?;
                self.emit(Op::Struct { d, a, s });
            }
            Inst::MakeUserEnum {
                type_name,
                variant,
                has_payload,
            } => {
                let mut built = Variant {
                    type_name: *type_name,
                    name: *variant,
                    fields: None,
                };
                // A struct variant's fields arrive as a struct just built.
                if let (true, true, Some(&Op::Struct { d, a, s })) =
                    (*has_payload, self.code.len() > self.label, self.code.last())
                {
                    let shape = &self.tables.shapes[usize::from(s)];
                    if &*shape.type_name == flux_value::VARIANT_FIELDS_TYPE {
                        built.fields = Some(s);
                        let e = self.tables.variant(built)?;
                        self.code.pop();
                        self.locs.pop();
                        self.emit(Op::EnumFields { d, a, e });
                        return Ok(());
                    }
                }
                let e = self.tables.variant(built)?;
                if *has_payload {
                    let a = self.gather(1)?;
                    let d = self.push_temp(false)?;
                    self.emit(Op::Enum { d, a, e });
                } else {
                    let d = self.push_temp(false)?;
                    self.emit(Op::Variant { d, e });
                }
            }
            Inst::VariantTagEq(variant) | Inst::EnumTagEq(variant) => {
                let n = self.name(variant)?;
                self.unary(true, |d, a| Op::IsVariant { d, a, n })?;
            }
            Inst::VariantPayloadGet { field: None } => {
                self.unary(false, |d, a| Op::Payload { d, a })?;
            }
            Inst::VariantPayloadGet { field: Some(field) } => {
                let f = self.name(field)?;
                self.unary(false, |d, a| Op::PayloadField { d, a, f })?;
            }
            Inst::Try => {
                let a = self.gather(1)?;
                let go_on = self.emit(Op::Unwrap { a, t: 0 });
                let bound = self.bound.clone();
                // `Err(e)` or `None` is the function's result.
                self.ret(Operand::Temp {
                    reg: a,
                    plain: false,
                })?;
                self.bound = bound;
                self.patch(&[go_on]);
                self.push_temp(false)?;
            }
            Inst::Cast { ty } => match ty.as_str() {
                "Int" | "Int64" => self.unary(true, |d, a| Op::ToInt { d, a })?,
                "Float" | "Float64" => self.unary(true, |d, a| Op::ToFloat { d, a })?,
                _ => {
                    let ty = self.name(ty)?;
                    self.unary(false, |d, a| Op::Cast { d, a, ty })?;
                }
            },
            Inst::Call { name, argc } => self.call(name, *argc)?,
            Inst::Load(name) | Inst::Take(name) => self.global(name)?,
            Inst::MakeClosure { name, captures } => {
                let count = u8::try_from(*captures)?;
                let n = self.name(name)?;
                let a = self.gather(*captures)?;
                let d = self.push_temp(false)?;
                self.emit(Op::Closure { count, d, a, n });
            }
            Inst::CallValue { argc } => {
                let n = u8::try_from(*argc)?;
                let a = self.gather(argc + 1)?;
                let d = self.push_temp(false)?;
                self.emit(Op::CallValue { argc: n, d, a });
            }
            Inst::CallOnSource { name, argc, source } => {
                let from = self
                    .stack
                    .len()
                    .checked_sub(*argc)
                    .ok_or(Stop::Unsupported)?;
                let Node { own, n } = self.node(source)?;
                // Always a temporary: reading a source gives one.
                if let Some(&Operand::Temp { reg: a, .. }) = self.stack.get(from) {
                    self.emit(Op::LetGo { own, a, n });
                }
                self.call(name, *argc)?;
            }
            Inst::Member(name) => {
                let Node { n, .. } = self.node(name)?;
                self.unary(false, |d, a| Op::Member { d, a, n })?;
            }
            Inst::Construct { template, argc } => {
                let t = u16::try_from(*template)?;
                let n = u8::try_from(*argc)?;
                let a = self.gather(*argc)?;
                let d = self.push_temp(false)?;
                self.emit(Op::Construct { argc: n, d, a, t });
            }
            Inst::CallMember { name, argc } => {
                let f = self.function(name, argc.checked_sub(1).ok_or(Stop::Unsupported)?)?;
                let a = self.gather(*argc)?;
                let d = self.push_temp(false)?;
                self.emit(Op::CallMember { d, a, f });
            }
            Inst::Select => return Err(Stop::Unsupported),
            // `comparison` has taken these.
            Inst::CmpEq | Inst::CmpNe | Inst::CmpLt | Inst::CmpLe | Inst::CmpGt | Inst::CmpGe => {
                return Err(Stop::Unsupported)
            }
        }
        Ok(())
    }

    fn bits(&mut self, op: Bits) -> Result {
        self.binary(true, |d, a, b| Op::Bits { op, d, a, b })
    }

    fn node(&self, name: &str) -> Result<Node> {
        self.scope.nodes.get(name).copied().ok_or(Stop::Unsupported)
    }

    /// The number of the user function `name`, which takes `argc` arguments.
    fn function(&self, name: &str, argc: usize) -> Result<u16> {
        let f = *self.scope.functions.get(name).ok_or(Stop::Unsupported)?;
        if self.scope.program.functions[f].params.len() != argc {
            return Err(Stop::Unsupported);
        }
        u16::try_from(f).map_err(Stop::from)
    }

    /// Reads a name that is not a local: a reactive value, or a function,
    /// whose value is its name.
    fn global(&mut self, name: &str) -> Result {
        if let Ok(Node { own, n }) = self.node(name) {
            let d = self.push_temp(false)?;
            self.emit(Op::Read { own, d, n });
            return Ok(());
        }
        if !self.scope.functions.contains_key(name) && !flux_std::is_builtin_fn(name) {
            return Err(Stop::Unsupported);
        }
        let k = self.tables.constant(&IrValue::String(name.to_string()))?;
        self.next()?;
        self.stack.push(Operand::Const { k, plain: false });
        Ok(())
    }

    fn call(&mut self, name: &str, argc: usize) -> Result {
        if self.scope.functions.contains_key(name) {
            let f = self.function(name, argc)?;
            let a = self.gather(argc)?;
            let d = self.push_temp(false)?;
            self.emit(Op::Call { d, a, f });
            return Ok(());
        }
        match (name, argc) {
            (crate::WITH_FIELDS, _) => return self.with_fields(argc),
            ("Some" | "Ok" | "Err", 1) => {
                let w = match name {
                    "Some" => Wrap::Some,
                    "Ok" => Wrap::Ok,
                    _ => Wrap::Err,
                };
                let a = self.gather(1)?;
                let d = self.push_temp(false)?;
                self.emit(Op::Wrap { w, d, a });
                return Ok(());
            }
            ("len", 1) => return self.unary(true, |d, a| Op::Len { d, a }),
            ("sqrt", 1) => return self.unary(true, |d, a| Op::Sqrt { d, a }),
            ("push", 2) => {
                let v = self.pop()?;
                let xs = self.pop()?;
                let a = self.next()?;
                let v = self.reg(v, a + 1);
                self.put(xs, a);
                self.emit(Op::Push { a, v });
                self.push_temp(false)?;
                return Ok(());
            }
            ("set", 3) => {
                let a = self.gather(3)?;
                self.emit(Op::SetIndex {
                    a,
                    i: a + 1,
                    v: a + 2,
                });
                self.push_temp(false)?;
                return Ok(());
            }
            _ => {}
        }
        // What the executor's lookup would find last.
        let library = flux_std::is_builtin_fn(name)
            && !flux_std::is_hof(name)
            && !flux_std::is_timer_fn(name)
            && !name.starts_with(crate::EXTERN_PREFIX);
        let name = self.name(name)?;
        let n = u8::try_from(argc)?;
        let a = self.gather(argc)?;
        let d = self.push_temp(false)?;
        self.emit(if library {
            Op::Library {
                argc: n,
                d,
                a,
                name,
            }
        } else {
            Op::CallNamed {
                argc: n,
                d,
                a,
                name,
            }
        });
        Ok(())
    }

    /// `base with { x: v }`: the arguments are `base`, `"x"`, `v`, ….
    fn with_fields(&mut self, argc: usize) -> Result {
        let from = self
            .stack
            .len()
            .checked_sub(argc)
            .ok_or(Stop::Unsupported)?;
        let at = self.locals + self.hidden + from as u16;
        self.next()?;
        let args = self.stack[from..].to_vec();
        let Some((base, fields)) = args.split_first() else {
            return Err(Stop::Unsupported);
        };
        // Constants among the values are put in place first, then the base,
        // all before the first field changes.
        let mut values = Vec::new();
        for (j, pair) in fields.chunks(2).enumerate() {
            let [Operand::Const { k, .. }, value] = pair else {
                return Err(Stop::Unsupported);
            };
            let Some(IrValue::String(field)) = self.tables.consts.get(*k as usize) else {
                return Err(Stop::Unsupported);
            };
            let field = field.clone();
            let v = self.reg(*value, at + 2 + 2 * j as u16);
            values.push((self.name(&field)?, v));
        }
        self.put(*base, at);
        for (field, v) in values {
            let p = self.place(Place {
                steps: vec![Step::Field(field)],
                source: None,
            })?;
            let p = u8::try_from(p)?;
            self.emit(Op::SetPlace { p, a: at, i: at, v });
        }
        self.stack.truncate(from);
        self.push_temp(false)?;
        Ok(())
    }

    // ---- statements ----

    fn ret(&mut self, o: Operand) -> Result {
        let at = self.next()?;
        let a = self.reg(o, at);
        // What enclosing expressions and loops still hold.
        self.drop_from(self.locals)?;
        self.emit(Op::Return { a });
        self.bound.dead = true;
        Ok(())
    }

    /// The value of `code` is the function's.
    fn tail_expr(&mut self, code: &[Inst]) -> Result {
        if let [cond @ .., Inst::LazyIf {
            then_branch,
            else_branch,
        }] = code
        {
            if is_last_arm(cond, else_branch) {
                return self.tail_expr(then_branch);
            }
            if !cond.is_empty() {
                self.settle_for(code);
                let skip = self.jump(cond, false)?;
                let start = self.bound.clone();
                self.tail_expr(then_branch)?;
                self.bound = start;
                self.patch(&skip);
                return self.tail_expr(else_branch);
            }
        }
        let o = self.expr(code)?;
        self.ret(o)
    }

    /// A body whose last statement's value is the function's.
    fn tail_stmts(&mut self, block: &StmtBlock) -> Result {
        let outer = self.loc;
        if let Some((last, rest)) = block.stmts.split_last() {
            for (i, stmt) in rest.iter().enumerate() {
                self.loc = block.locs.get(i).copied().or(outer);
                self.stmt(stmt)?;
            }
            self.loc = block.locs.get(rest.len()).copied().or(outer);
            match last {
                IrStmt::Expr { code } => {
                    self.tail_expr(code)?;
                    self.loc = outer;
                    return Ok(());
                }
                IrStmt::If {
                    cond,
                    then_body,
                    else_body: Some(else_body),
                } => {
                    let skip = self.jump(cond, false)?;
                    let start = self.bound.clone();
                    self.tail_stmts(then_body)?;
                    self.bound = start;
                    self.patch(&skip);
                    self.tail_stmts(else_body)?;
                    self.loc = outer;
                    return Ok(());
                }
                _ => self.stmt(last)?,
            }
        }
        // The code needs an end, even where control never gets.
        let ended = matches!(self.code.last(), Some(Op::Return { .. }));
        if self.bound.dead && ended && self.label < self.code.len() {
            self.loc = outer;
            return Ok(());
        }
        let unit = self.unit()?;
        self.ret(unit)?;
        self.loc = outer;
        Ok(())
    }

    fn stmts(&mut self, block: &StmtBlock) -> Result {
        let outer = self.loc;
        for (i, stmt) in block.stmts.iter().enumerate() {
            self.loc = block.locs.get(i).copied().or(outer);
            self.stmt(stmt)?;
        }
        self.loc = outer;
        Ok(())
    }

    fn stmt(&mut self, stmt: &IrStmt) -> Result {
        match stmt {
            IrStmt::Let { slot, expr, .. }
            | IrStmt::Assign {
                slot: Some(slot),
                expr,
                ..
            } => self.assign(*slot, expr),
            IrStmt::AssignPlace {
                slot: Some(slot),
                path,
                op,
                expr,
                ..
            } => self.assign_place(*slot, path, *op, expr),
            IrStmt::Expr { code } => {
                let o = self.expr(code)?;
                self.discard(o);
                Ok(())
            }
            IrStmt::Return { expr } => match expr {
                Some(code) => self.tail_expr(code),
                None => {
                    let unit = self.unit()?;
                    self.ret(unit)
                }
            },
            IrStmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let skip = self.jump(cond, false)?;
                let mut other = self.bound.clone();
                self.stmts(then_body)?;
                if let Some(else_body) = else_body {
                    let end = self.emit(Op::Jump { t: 0 });
                    std::mem::swap(&mut self.bound, &mut other);
                    self.patch(&skip);
                    self.stmts(else_body)?;
                    self.patch(&[end]);
                } else {
                    self.patch(&skip);
                }
                self.bound.join(&other);
                Ok(())
            }
            IrStmt::While { cond, body } => {
                // The test sits at the bottom: one jump per iteration.
                let enter = self.emit(Op::Jump { t: 0 });
                let top = self.here();
                self.begin_loop()?;
                self.stmts(body)?;
                let breaks = self.next_turn()?;
                self.patch(&[enter]);
                let entry = self.bound.clone();
                let again = self.jump(cond, true)?;
                self.aim(&again, top);
                if !self.bound.covers(&entry) {
                    return Err(Stop::Unsupported);
                }
                self.bound = entry;
                self.end_loop(breaks)
            }
            IrStmt::For {
                slot, iter, body, ..
            } => {
                let items = self.expr(iter)?;
                let a = self.next()?;
                self.put(items, a);
                self.touch(a + 1);
                let d = self.slot(*slot)?;
                self.before_write(d)?;
                self.shared.insert(d);
                self.emit(Op::ForStart { a });
                self.hidden += 2;
                let enter = self.emit(Op::Jump { t: 0 });
                let top = self.here();
                self.begin_loop()?;
                self.bound.slots[usize::from(d)] = true;
                self.stmts(body)?;
                let breaks = self.next_turn()?;
                self.patch(&[enter]);
                let again = self.emit(Op::ForNext { d, a, t: 0 });
                self.aim(&[again], top);
                self.end_loop(breaks)?;
                self.hidden -= 2;
                self.emit(Op::Drop { a, n: 1 });
                Ok(())
            }
            IrStmt::Break | IrStmt::Continue => {
                let Some(height) = self.loops.last().map(|l| l.height) else {
                    return Err(Stop::Unsupported);
                };
                self.drop_from(height)?;
                let at = self.emit(Op::Jump { t: 0 });
                let Some(l) = self.loops.last_mut() else {
                    return Err(Stop::Unsupported);
                };
                if !self.bound.covers(&l.entry) {
                    return Err(Stop::Unsupported);
                }
                match stmt {
                    IrStmt::Break => l.breaks.push(at),
                    _ => l.continues.push(at),
                }
                self.bound.dead = true;
                Ok(())
            }
            IrStmt::Assign {
                target,
                slot: None,
                expr,
            } => {
                let Node { own, n } = self.node(target)?;
                let value = self.expr(expr)?;
                let at = self.next()?;
                let a = self.reg(value, at);
                self.emit(Op::Write { own, a, n });
                Ok(())
            }
            IrStmt::AssignPlace {
                target,
                slot: None,
                path,
                op,
                expr,
            } => {
                let source = self.node(target)?;
                self.assign_part(Whole::Source(source), path, *op, expr)
            }
            IrStmt::Emit { event, args } => {
                let argc = u8::try_from(args.len())?;
                let n = self.name(event)?;
                let a = self.values(args)?;
                self.emit(Op::Emit { argc, a, n });
                Ok(())
            }
            IrStmt::EmitMember { event, args } => {
                let argc = args.len().checked_sub(1).ok_or(Stop::Unsupported)?;
                let argc = u8::try_from(argc)?;
                let n = self.name(event)?;
                let a = self.values(args)?;
                self.emit(Op::EmitMember { argc, a, n });
                Ok(())
            }
        }
    }

    /// Computes `args` in order into registers side by side.
    fn values(&mut self, args: &[Vec<Inst>]) -> Result<Reg> {
        for code in args {
            let value = self.expr(code)?;
            self.next()?;
            self.stack.push(value);
        }
        self.gather(args.len())
    }

    fn begin_loop(&mut self) -> Result {
        let height = self.next()?;
        self.loops.push(Loop {
            height,
            entry: self.bound.clone(),
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        Ok(())
    }

    /// After a loop's body: `continue` comes here, and what was bound before
    /// the loop must be bound again. Gives the loop's `break`s.
    fn next_turn(&mut self) -> Result<Vec<usize>> {
        let l = self.loops.pop().ok_or(Stop::Unsupported)?;
        if !self.bound.covers(&l.entry) {
            return Err(Stop::Unsupported);
        }
        self.patch(&l.continues);
        self.bound = l.entry;
        Ok(l.breaks)
    }

    fn end_loop(&mut self, breaks: Vec<usize>) -> Result {
        self.patch(&breaks);
        self.here();
        Ok(())
    }

    fn assign(&mut self, slot: u32, code: &[Inst]) -> Result {
        // `x = push(x, v)`: in the local itself.
        if let [Inst::TakeLocal { slot: from, .. }, value @ .., Inst::Call { name, argc: 2 }] = code
        {
            if *from == slot
                && name == "push"
                && !self.scope.functions.contains_key("push")
                && !writes(value)
            {
                let a = self.read_local(slot)?;
                self.before_write(a)?;
                let v = self.expr(value)?;
                let at = self.next()?;
                let v = self.reg(v, at);
                self.shared.insert(a);
                self.emit(Op::Push { a, v });
                return Ok(());
            }
        }
        let value = self.expr(code)?;
        self.write_local(slot, value)
    }

    /// `p.x = v`, `grid[i][j] = v`, `xs[i].n += v`: a place of several steps.
    fn assign_part(
        &mut self,
        whole: Whole,
        path: &[PlaceStep],
        op: Option<PlaceOp>,
        expr: &[Inst],
    ) -> Result {
        let height = self.stack.len();
        // The indices in order, each evaluated once, in registers side by
        // side; one alone can stay in its variable.
        let alone = path.iter().filter_map(PlaceStep::code).count() == 1;
        let mut steps = Vec::with_capacity(path.len());
        for step in path {
            match step {
                PlaceStep::Field(name) => steps.push(Step::Field(self.name(name)?)),
                PlaceStep::Index(code) => {
                    steps.push(Step::Index);
                    let index = self.expr(code)?;
                    let keep = alone && matches!(index, Operand::Local(_));
                    if keep {
                        self.stack.push(index);
                    } else {
                        let at = self.next()?;
                        self.put(index, at);
                        let plain = self.is_plain(index);
                        self.stack.push(Operand::Temp { reg: at, plain });
                    }
                }
            }
        }
        let source = match whole {
            Whole::Source(node) => Some(node),
            Whole::Local(_) => None,
        };
        let p = self.place(Place {
            steps: steps.clone(),
            source,
        })?;
        if let Some(op) = op {
            // The old part is read before the value is computed.
            let keys = self.stack[height..].to_vec();
            match whole {
                Whole::Local(a) => self.read_part(a, &steps, &keys)?,
                Whole::Source(_) => {
                    let d = self.push_temp(false)?;
                    let i = match keys.first() {
                        Some(Operand::Local(r) | Operand::Temp { reg: r, .. }) => *r,
                        _ => d,
                    };
                    self.emit(Op::SourcePart { d, p, i });
                }
            }
            let value = self.expr(expr)?;
            self.stack.push(value);
            self.arith(place_op(op))?;
        } else {
            let value = self.expr(expr)?;
            self.stack.push(value);
        }
        let v = self.pop()?;
        let at = self.next()?;
        let v = self.reg(v, at);
        // A write inside the value may have settled the index elsewhere.
        let i = match self.stack.get(height) {
            Some(Operand::Local(r) | Operand::Temp { reg: r, .. }) => *r,
            _ => v,
        };
        self.stack.truncate(height);
        match whole {
            Whole::Local(a) => {
                self.before_write(a)?;
                self.shared.insert(a);
                let p = u8::try_from(p)?;
                self.emit(Op::SetPlace { p, a, i, v });
            }
            Whole::Source(_) => {
                self.emit(Op::SetSource { p, i, v });
            }
        }
        Ok(())
    }

    /// Pushes the part of local `a` that `steps` reach, leaving the keys.
    fn read_part(&mut self, a: Reg, steps: &[Step], keys: &[Operand]) -> Result {
        let d = self.push_temp(false)?;
        let mut from = a;
        let mut keys = keys.iter();
        let mut at = 0;
        while at < steps.len() {
            match steps[at] {
                Step::Field(f) => {
                    self.emit(Op::Field { d, a: from, f });
                }
                Step::Index => {
                    let (mut i, plain) = match keys.next() {
                        Some(Operand::Local(r)) => (*r, true),
                        Some(Operand::Temp { reg, plain }) => (*reg, *plain),
                        _ => return Err(Stop::Unsupported),
                    };
                    // Reading releases a temporary map key; the write needs
                    // it once more.
                    if !plain {
                        self.touch(d + 1);
                        self.emit(Op::Copy { d: d + 1, a: i });
                        i = d + 1;
                    }
                    match steps.get(at + 1) {
                        Some(Step::Field(f)) if u8::try_from(*f).is_ok() => {
                            at += 1;
                            self.emit(Op::IndexField {
                                f: *f as u8,
                                d,
                                a: from,
                                i,
                            });
                        }
                        _ => {
                            self.emit(Op::Index { d, a: from, i });
                        }
                    }
                }
            }
            from = d;
            at += 1;
        }
        Ok(())
    }

    fn assign_place(
        &mut self,
        slot: u32,
        path: &[PlaceStep],
        op: Option<PlaceOp>,
        expr: &[Inst],
    ) -> Result {
        let a = self.read_local(slot)?;
        let [PlaceStep::Index(index)] = path else {
            return self.assign_part(Whole::Local(a), path, op, expr);
        };
        let index = self.expr(index)?;
        self.stack.push(index);
        if let Some(op) = op {
            // The old part is read before the value is computed.
            let at = self.next()?;
            let mut i = match index {
                Operand::Local(slot) => slot,
                _ => {
                    self.put(index, at - 1);
                    at - 1
                }
            };
            let d = self.push_temp(false)?;
            // `Index` releases a temporary map key, which `SetIndex` needs too.
            if !matches!(index, Operand::Local(_)) && !self.is_plain(index) {
                self.emit(Op::Copy { d, a: i });
                i = d;
            }
            self.emit(Op::Index { d, a, i });
            if let Some(top) = self.stack.iter_mut().rev().nth(1) {
                if !matches!(index, Operand::Local(_)) {
                    *top = Operand::Temp {
                        reg: at - 1,
                        plain: false,
                    };
                }
            }
            let value = self.expr(expr)?;
            self.stack.push(value);
            self.arith(place_op(op))?;
        } else {
            let value = self.expr(expr)?;
            self.stack.push(value);
        }
        let v = self.pop()?;
        let i = self.pop()?;
        let at = self.next()?;
        let i = self.reg(i, at);
        let v = self.reg(v, at + 1);
        self.before_write(a)?;
        self.shared.insert(a);
        self.emit(Op::SetIndex { a, i, v });
        Ok(())
    }
}

/// What a place is a part of.
#[derive(Clone, Copy)]
enum Whole {
    Local(Reg),
    Source(Node),
}

/// How the local that holds what a `match` looks at is called, followed by
/// the match's place in the source; no other code writes it.
const MATCH: &str = "\0flux_match_";

/// Whether this is a match's last arm: a match covers every variant, so what
/// comes to it is that variant, and the `()` after it is never reached.
fn is_last_arm(cond: &[Inst], else_branch: &[Inst]) -> bool {
    matches!(
        (cond, else_branch),
        (
            [Inst::LoadLocal { .. }, Inst::VariantTagEq(_)],
            [Inst::Const(IrValue::Unit)]
        )
    )
}

fn place_op(op: PlaceOp) -> Arith {
    match op {
        PlaceOp::Add => Arith::Add,
        PlaceOp::Sub => Arith::Sub,
        PlaceOp::Mul => Arith::Mul,
        PlaceOp::Div => Arith::Div,
        PlaceOp::Rem => Arith::Rem,
    }
}

fn comparison(inst: &Inst) -> Option<Cmp> {
    Some(match inst {
        Inst::CmpEq => Cmp::Eq,
        Inst::CmpNe => Cmp::Ne,
        Inst::CmpLt => Cmp::Lt,
        Inst::CmpLe => Cmp::Le,
        Inst::CmpGt => Cmp::Gt,
        Inst::CmpGe => Cmp::Ge,
        _ => return None,
    })
}

/// Whether running `code` may write a local.
fn writes(code: &[Inst]) -> bool {
    code.iter().any(|inst| match inst {
        Inst::Block(_) | Inst::BindLocal { .. } | Inst::TakeLocal { .. } => true,
        Inst::ShortAnd(inner) | Inst::ShortOr(inner) => writes(inner),
        Inst::LazyIf {
            then_branch,
            else_branch,
        } => writes(then_branch) || writes(else_branch),
        _ => false,
    })
}

/// Raises `n` to one more than the highest slot `stmts` name.
fn count_locals(stmts: &[IrStmt], n: &mut u32) {
    let mut see = |slot: u32| *n = (*n).max(slot.saturating_add(1));
    for stmt in stmts {
        match stmt {
            IrStmt::Let { slot, .. } | IrStmt::For { slot, .. } => see(*slot),
            IrStmt::Assign { slot, .. } | IrStmt::AssignPlace { slot, .. } => {
                slot.iter().for_each(|s| see(*s))
            }
            _ => {}
        }
    }
    for stmt in stmts {
        match stmt {
            IrStmt::Assign { expr, .. }
            | IrStmt::Let { expr, .. }
            | IrStmt::Expr { code: expr }
            | IrStmt::Return { expr: Some(expr) } => count_code(expr, n),
            IrStmt::AssignPlace { path, expr, .. } => {
                path.iter()
                    .filter_map(PlaceStep::code)
                    .for_each(|c| count_code(c, n));
                count_code(expr, n);
            }
            IrStmt::If {
                cond,
                then_body,
                else_body,
            } => {
                count_code(cond, n);
                count_locals(then_body, n);
                if let Some(body) = else_body {
                    count_locals(body, n);
                }
            }
            IrStmt::While { cond, body } => {
                count_code(cond, n);
                count_locals(body, n);
            }
            IrStmt::For { iter, body, .. } => {
                count_code(iter, n);
                count_locals(body, n);
            }
            IrStmt::Emit { args, .. } | IrStmt::EmitMember { args, .. } => {
                args.iter().for_each(|c| count_code(c, n));
            }
            IrStmt::Return { expr: None } | IrStmt::Break | IrStmt::Continue => {}
        }
    }
}

fn count_code(code: &[Inst], n: &mut u32) {
    for inst in code {
        match inst {
            Inst::BindLocal { slot, .. } => *n = (*n).max(slot.saturating_add(1)),
            Inst::Block(stmts) => count_locals(stmts, n),
            Inst::ShortAnd(inner) | Inst::ShortOr(inner) => count_code(inner, n),
            Inst::LazyIf {
                then_branch,
                else_branch,
            } => {
                count_code(then_branch, n);
                count_code(else_branch, n);
            }
            _ => {}
        }
    }
}

/// For each instruction that ends a piece of a long array literal but not the
/// literal: whether it is the literal's first piece.
fn piece_ends(code: &[Inst]) -> Result<HashMap<usize, Vec<bool>>> {
    let mut ends: HashMap<usize, Vec<bool>> = HashMap::new();
    // Per value on the stack: the instruction that finished it.
    let mut stack: Vec<usize> = Vec::new();
    for (at, inst) in code.iter().enumerate() {
        let (takes, gives) = effect(inst);
        let from = stack.len().checked_sub(takes).ok_or(Stop::Unsupported)?;
        if matches!(inst, Inst::MakeArray(n) if *n > PIECE) {
            let values = &stack[from..];
            for i in (PIECE..values.len()).step_by(PIECE) {
                let first = i == PIECE;
                ends.entry(values[i - 1]).or_default().push(first);
            }
        }
        stack.truncate(from);
        if gives {
            stack.push(at);
        }
    }
    Ok(ends)
}

/// How many values an instruction takes off the stack, and whether it leaves
/// one there.
fn effect(inst: &Inst) -> (usize, bool) {
    match inst {
        Inst::Const(_)
        | Inst::Load(_)
        | Inst::Take(_)
        | Inst::LoadLocal { .. }
        | Inst::TakeLocal { .. } => (0, true),
        Inst::Block(_) => (0, false),
        Inst::BindLocal { .. } => (1, false),
        Inst::Neg
        | Inst::Not
        | Inst::BitNot
        | Inst::Try
        | Inst::Member(_)
        | Inst::FieldGet(_)
        | Inst::Cast { .. }
        | Inst::EnumTagEq(_)
        | Inst::VariantTagEq(_)
        | Inst::VariantPayloadGet { .. }
        | Inst::ShortAnd(_)
        | Inst::ShortOr(_)
        | Inst::LazyIf { .. } => (1, true),
        Inst::Add
        | Inst::Sub
        | Inst::Mul
        | Inst::Div
        | Inst::Rem
        | Inst::BitAnd
        | Inst::BitOr
        | Inst::BitXor
        | Inst::Shl
        | Inst::Shr
        | Inst::CmpEq
        | Inst::CmpNe
        | Inst::CmpLt
        | Inst::CmpLe
        | Inst::CmpGt
        | Inst::CmpGe
        | Inst::Index => (2, true),
        Inst::Select => (3, true),
        Inst::MakeArray(n) => (*n, true),
        Inst::MakeUserStruct { fields, .. } => (fields.len(), true),
        Inst::MakeUserEnum { has_payload, .. } => (usize::from(*has_payload), true),
        Inst::MakeClosure { captures, .. } => (*captures, true),
        Inst::CallValue { argc } => (argc + 1, true),
        Inst::Call { argc, .. }
        | Inst::CallOnSource { argc, .. }
        | Inst::CallMember { argc, .. }
        | Inst::Construct { argc, .. } => (*argc, true),
    }
}
