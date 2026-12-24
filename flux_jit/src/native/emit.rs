//! Machine code for one function.

use std::collections::HashMap;
use std::mem::offset_of;

use cranelift::codegen::ir::{AtomicRmwOp, BlockArg, FuncRef};
use cranelift::prelude::types::{F64, I64};
use cranelift::prelude::*;
use flux_ir::flat::{Bits, Cmp, FlatFn, FlatProgram, Op, Reg, Step};
use flux_ir::IrValue;
use flux_value::layout::{Layout, DATA, HOLDERS, INSIDE, TRUTH, WEAK};
use flux_value::{Name, Names, Value as V};

use super::types::{constant, writes, Facts, Held, Kind};
use super::{Context, Helpers, DONE, DONE_ON_VM, FAILED};

const REGISTER: i32 = 16;
/// Every access is aligned, and to registers or living values.
const PLAIN: MemFlagsData = MemFlagsData::trusted();

pub(super) struct Input<'a> {
    pub p: &'a FlatProgram,
    pub f: &'a FlatFn,
    pub facts: &'a Facts,
    pub me: usize,
    /// Where it starts: 0, or where a loop comes back to.
    pub start: usize,
    pub layout: Layout,
    pub helpers: Helpers<FuncRef>,
    pub callees: HashMap<usize, FuncRef>,
    /// Per function: whether it can be called as machine code.
    pub compiled: &'a [bool],
    pub fail_every: u64,
    /// See [`super::Host`].
    pub consts: *const V,
    pub units: *const V,
}

fn is_number(kind: Kind) -> bool {
    matches!(kind, Kind::Int | Kind::Float)
}

/// The names of the `n`th struct that `at` goes through, and which of them is
/// `names[name]`.
fn field(
    p: &FlatProgram,
    f: &FlatFn,
    facts: &Facts,
    at: usize,
    n: usize,
    name: usize,
) -> Option<(Names, usize)> {
    let find = |all: Names| Some((all, all.position(f.names[name], f.hints[name].into())?));
    let known = facts.names(at, n).and_then(find);
    known.or_else(|| p.shapes.iter().find_map(|s| find(s.names)))
}

/// The names of the fields that the variant in register `a` probably has at
/// instruction `at`, and which of them is `names[name]`.
fn carried(p: &FlatProgram, f: &FlatFn, at: usize, a: Reg, name: usize) -> Option<(Names, usize)> {
    // The last test of it before says which variant it is.
    let tested = f.code[..at].iter().rev().find_map(|op| match *op {
        Op::JumpVariant { a: of, n, .. } if of == a => Some(f.names[usize::from(n)]),
        _ => None,
    });
    let find = |only: Option<Name>| {
        let variants = p.variants.iter();
        variants
            .filter(|v| only.is_none_or(|n| n == v.name))
            .find_map(|v| {
                let names = p.shapes[usize::from(v.fields?)].names;
                Some((names, names.position(f.names[name], f.hints[name].into())?))
            })
    };
    tested.and_then(|n| find(Some(n))).or_else(|| find(None))
}

/// Whether instruction `at` has machine code; `compiled` names the functions
/// that do.
fn direct(p: &FlatProgram, f: &FlatFn, facts: &Facts, at: usize, compiled: &[bool]) -> bool {
    let kind = |r: Reg| facts.kind(at, r);
    let both = |a: Reg, b: Reg| kind(a) == kind(b);
    let comparable = |c: Cmp, a: Reg, b: Reg| {
        both(a, b)
            && match kind(a) {
                Kind::Int | Kind::Float => true,
                Kind::Bool => matches!(c, Cmp::Eq | Cmp::Ne),
                Kind::Any => false,
            }
    };
    match f.code[at] {
        Op::Small { .. } | Op::Jump { .. } | Op::Return { .. } => true,
        Op::Copy { .. } | Op::Take { .. } | Op::Drop { .. } | Op::Len { .. } => true,
        Op::Array { .. } | Op::Struct { .. } => true,
        Op::Const { .. } | Op::Variant { .. } | Op::EnumFields { .. } => true,
        Op::IsVariant { a, .. } | Op::JumpVariant { a, .. } => kind(a) == Kind::Any,
        Op::PayloadField { a, f: name, .. } => {
            kind(a) == Kind::Any && carried(p, f, at, a, name.into()).is_some()
        }
        Op::Field { a, f: name, .. } => {
            kind(a) == Kind::Any && field(p, f, facts, at, 0, name.into()).is_some()
        }
        Op::IndexField { a, i, f: name, .. } => {
            kind(a) == Kind::Any
                && kind(i) == Kind::Int
                && field(p, f, facts, at, 0, name.into()).is_some()
        }
        Op::SetIndex { a, i, .. } => kind(a) == Kind::Any && kind(i) == Kind::Int,
        Op::SetPlace { p: place, a, i, .. } => {
            let place = &f.places[usize::from(place)];
            let names = place.steps.iter().filter_map(|s| match s {
                Step::Field(name) => Some(usize::from(*name)),
                Step::Index => None,
            });
            kind(a) == Kind::Any
                && (i..i + place.keys() as Reg).all(|i| kind(i) == Kind::Int)
                && names
                    .enumerate()
                    .all(|(n, name)| field(p, f, facts, at, n, name).is_some())
        }
        Op::Add { a, b, .. }
        | Op::Sub { a, b, .. }
        | Op::Mul { a, b, .. }
        | Op::Div { a, b, .. }
        | Op::Rem { a, b, .. } => both(a, b) && is_number(kind(a)),
        Op::AddSmall { a, .. } | Op::SubSmall { a, .. } | Op::BitNot { a, .. } => {
            kind(a) == Kind::Int
        }
        Op::Bits { a, b, .. } => both(a, b) && kind(a) == Kind::Int,
        Op::Neg { a, .. } => is_number(kind(a)),
        Op::Not { a, .. } | Op::JumpIf { a, .. } => kind(a) == Kind::Bool,
        Op::Compare { c, a, b, .. } | Op::JumpCmp { c, a, b, .. } | Op::JumpNot { c, a, b, .. } => {
            comparable(c, a, b)
        }
        Op::JumpCmpSmall { a, .. } | Op::JumpNotSmall { a, .. } => kind(a) == Kind::Int,
        Op::ToInt { a, .. } | Op::ToFloat { a, .. } => kind(a) != Kind::Any,
        Op::Sqrt { a, .. } => kind(a) == Kind::Float,
        Op::Index { a, i, .. } => kind(a) == Kind::Any && kind(i) == Kind::Int,
        Op::Push { a, v } => kind(a) == Kind::Any && a != v,
        Op::ForStart { a } => kind(a) == Kind::Any,
        Op::ForNext { a, .. } => kind(a) == Kind::Any && kind(a + 1) == Kind::Int,
        Op::Call { f, .. } => compiled[usize::from(f)],
        _ => false,
    }
}

/// What an instruction without machine code costs more than on the VM, in
/// instructions the VM would do: it is a call, and registers go to memory.
const HOSTED: usize = 4;
/// The same for a call of a function that is not compiled.
const LEFT: usize = 12;

/// Which functions gain from being compiled: those whose machine code saves
/// more than what the VM does for them costs. Of a function with a loop, only
/// the loop counts. With `all`, for tests, every function is chosen.
pub(super) fn choose(p: &FlatProgram, facts: &[Option<Facts>], all: bool) -> Vec<bool> {
    let mut chosen: Vec<bool> = facts.iter().map(Option::is_some).collect();
    chosen.resize(p.fns.len(), false);
    loop {
        let gains = |i: usize| {
            let (Some(f), Some(facts)) = (&p.fns[i], &facts[i]) else {
                return false;
            };
            let loops = facts.looped.contains(&true);
            let (mut saved, mut lost) = (0, 0);
            for at in (0..f.code.len()).filter(|at| facts.reached(*at)) {
                if loops && !facts.looped[at] {
                    continue;
                }
                match f.code[at] {
                    _ if direct(p, f, facts, at, &chosen) => saved += 1,
                    Op::Call { .. } => lost += LEFT,
                    _ => lost += HOSTED,
                }
            }
            all || saved >= lost
        };
        // A function that is left out may leave out those that call it.
        let lost: Vec<usize> = (0..facts.len())
            .filter(|i| chosen[*i] && !gains(*i))
            .collect();
        if lost.is_empty() {
            return chosen;
        }
        lost.iter().for_each(|i| chosen[*i] = false);
    }
}

/// A place where the VM goes on.
struct Exit {
    block: Block,
    at: usize,
    /// Registers whose values are in memory already.
    stored: Vec<Reg>,
}

/// A value in memory: an address, and how far from there.
type Part = (Value, i32);

struct Emit<'a, 'b> {
    b: FunctionBuilder<'b>,
    i: Input<'a>,
    context: Value,
    frame: Value,
    blocks: Vec<Option<Block>>,
    variables: HashMap<u32, Variable>,
    exits: Vec<Exit>,
}

pub(super) fn function(mut b: FunctionBuilder<'_>, i: Input<'_>) {
    let start = b.create_block();
    b.append_block_params_for_function_params(start);
    b.switch_to_block(start);
    let (context, frame) = (b.block_params(start)[0], b.block_params(start)[1]);
    let n = i.f.code.len();
    let mut blocks = vec![None; n];
    for at in (0..n).filter(|at| i.facts.reached(*at)) {
        if let Some(to) = i.f.code[at].target() {
            blocks[to].get_or_insert_with(|| b.create_block());
        }
    }
    blocks[0].get_or_insert_with(|| b.create_block());
    let mut e = Emit {
        b,
        i,
        context,
        frame,
        blocks,
        variables: HashMap::new(),
        exits: Vec::new(),
    };
    e.all();
    e.b.seal_all_blocks();
    e.b.finalize();
}

impl Emit<'_, '_> {
    fn all(&mut self) {
        let n = self.i.f.code.len();
        self.declare();
        let start = self.i.start;
        // All parameters, so that none is taken for a number and leaks.
        let given: Vec<Reg> = match start {
            0 => (0..self.i.f.params).collect(),
            _ => (0..self.i.f.regs)
                .filter(|r| self.i.facts.live(start, *r))
                .collect(),
        };
        for r in given.iter().copied() {
            let held = self.i.facts.held(start, r);
            if held.kind != Kind::Any {
                let wrong = self.exit(start, &given);
                let v = self.load_checked(self.frame, offset(r), held.kind, wrong);
                self.define(held, v);
            }
        }
        if let Some(to) = self.blocks[start] {
            self.jump(to);
        }
        // Whether the code so far goes on to the next instruction.
        let mut open = false;
        for at in 0..n {
            if let Some(block) = self.blocks[at] {
                if open {
                    self.jump(block);
                }
                self.b.switch_to_block(block);
            }
            open = self.i.facts.reached(at);
            if open {
                open = self.instruction(at);
            }
        }
        for exit in std::mem::take(&mut self.exits) {
            self.b.switch_to_block(exit.block);
            for r in 0..self.i.f.regs {
                if self.i.facts.live(exit.at, r) && !exit.stored.contains(&r) {
                    self.store_register(exit.at, r);
                }
            }
            let at = self.word(exit.at as i64);
            self.b.ins().return_(&[at]);
        }
    }

    // ---- variables and registers ----

    /// Declares every variable, with a first value on every path.
    fn declare(&mut self) {
        let facts = self.i.facts;
        let mut held = Vec::new();
        for at in (0..self.i.f.code.len()).filter(|at| facts.reached(*at)) {
            held.extend((0..self.i.f.regs).map(|r| facts.held(at, r)));
            held.extend(facts.written(at));
        }
        for h in held {
            if h.kind == Kind::Any || self.variables.contains_key(&h.variable) {
                continue;
            }
            let (ty, zero) = match h.kind {
                Kind::Float => (F64, self.b.ins().f64const(0.0)),
                _ => (I64, self.b.ins().iconst(I64, 0)),
            };
            let v = self.b.declare_var(ty);
            self.b.def_var(v, zero);
            self.variables.insert(h.variable, v);
        }
    }

    fn define(&mut self, held: Held, v: Value) {
        self.b.def_var(self.variables[&held.variable], v);
    }

    /// The number or Boolean in register `r` before instruction `at`.
    fn get(&mut self, at: usize, r: Reg) -> Value {
        let held = self.i.facts.held(at, r);
        self.b.use_var(self.variables[&held.variable])
    }

    /// Writes `v` to register `d` as instruction `at` does.
    fn set(&mut self, at: usize, d: Reg, kind: Kind, v: Value) {
        self.release(at, d);
        let [held, _] = self.i.facts.written(at);
        if held.kind == Kind::Any {
            self.store(self.frame, offset(d), kind, v);
        } else {
            self.define(held, v);
        }
    }

    fn word(&mut self, n: i64) -> Value {
        self.b.ins().iconst(I64, n)
    }

    /// The two words of a number or Boolean in memory.
    fn words(&mut self, kind: Kind, v: Value) -> (Value, Value) {
        let l = self.i.layout;
        match kind {
            Kind::Float => {
                let bits = self.b.ins().bitcast(I64, MemFlagsData::new(), v);
                (self.word(l.float64.into()), bits)
            }
            Kind::Bool => {
                let truth = self.b.ins().ishl_imm(v, i64::from(TRUTH) * 8);
                (self.b.ins().bor_imm(truth, i64::from(l.boolean)), v)
            }
            _ => (self.word(l.int64.into()), v),
        }
    }

    /// Stores a number or Boolean over a value that owns nothing.
    fn store(&mut self, to: Value, at: i32, kind: Kind, v: Value) {
        let (head, _) = self.words(kind, v);
        self.b.ins().istore16(PLAIN, head, to, at);
        if kind != Kind::Bool {
            self.b.ins().store(PLAIN, v, to, at + DATA);
        }
    }

    /// Writes register `r` to memory, if it is not there.
    fn store_register(&mut self, at: usize, r: Reg) {
        let kind = self.i.facts.kind(at, r);
        if kind != Kind::Any {
            let v = self.get(at, r);
            self.store(self.frame, offset(r), kind, v);
        }
    }

    /// The first byte of a value: which variant it is.
    fn variant(&mut self, from: Value, at: i32) -> Value {
        self.b.ins().uload8(I64, PLAIN, from, at)
    }

    /// The number or Boolean in memory; to `wrong` if it is something else.
    fn load_checked(&mut self, from: Value, at: i32, kind: Kind, wrong: Block) -> Value {
        let l = self.i.layout;
        if kind == Kind::Bool {
            let head = self.variant(from, at);
            let other = (self.b.ins()).icmp_imm(IntCC::NotEqual, head, i64::from(l.boolean));
            self.check(other, wrong);
            return self.b.ins().uload8(I64, PLAIN, from, at + TRUTH);
        }
        let (want, ty) = match kind {
            Kind::Float => (l.float64, F64),
            _ => (l.int64, I64),
        };
        let head = self.b.ins().uload16(I64, PLAIN, from, at);
        let other = self
            .b
            .ins()
            .icmp_imm(IntCC::NotEqual, head, i64::from(want));
        self.check(other, wrong);
        self.b.ins().load(ty, PLAIN, from, at + DATA)
    }

    fn address(&mut self, r: Reg) -> Value {
        self.b.ins().iadd_imm(self.frame, i64::from(offset(r)))
    }

    /// Releases what register `r` holds before instruction `at`.
    fn release(&mut self, at: usize, r: Reg) {
        if !self.i.facts.owns(at, r) {
            return;
        }
        self.release_part((self.frame, offset(r)));
    }

    /// Releases a value that may own something.
    fn release_part(&mut self, (from, at): Part) {
        let head = self.variant(from, at);
        let unit = i64::from(self.i.layout.unit);
        let owns = (self.b.ins()).icmp_imm(IntCC::UnsignedGreaterThan, head, unit);
        let after = self.b.create_block();
        self.unlikely(owns, |e| {
            let address = e.b.ins().iadd_imm(from, i64::from(at));
            e.b.ins().call(e.i.helpers.release, &[address]);
            e.jump(after);
        });
        self.jump(after);
        self.b.switch_to_block(after);
    }

    /// Moves register `a`, whatever it holds, to `d`.
    fn take(&mut self, at: usize, d: Reg, a: Reg) {
        if d == a {
            return;
        }
        self.release(at, d);
        self.move_to((self.frame, offset(d)), a);
    }

    /// Moves register `a` over a value that owns nothing.
    fn move_to(&mut self, (to, to_at): Part, a: Reg) {
        for half in [0, DATA] {
            let word = (self.b.ins()).load(I64, PLAIN, self.frame, offset(a) + half);
            self.b.ins().store(PLAIN, word, to, to_at + half);
        }
        let unit = self.word(self.i.layout.unit.into());
        self.b.ins().istore8(PLAIN, unit, self.frame, offset(a));
    }

    // ---- control ----

    fn jump(&mut self, to: Block) {
        self.b.ins().jump(to, &[]);
    }

    fn branch(&mut self, when: Value, to: Block, other: Block) {
        let none: &[BlockArg] = &[];
        self.b.ins().brif(when, to, none, other, none);
    }

    /// Runs `then` out of the way when `when`; it must not come back here.
    fn unlikely(&mut self, when: Value, then: impl FnOnce(&mut Self)) {
        let (cold, go) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(cold);
        self.branch(when, cold, go);
        self.b.switch_to_block(cold);
        then(self);
        self.b.switch_to_block(go);
    }

    /// Goes to `wrong` when `failed`.
    fn check(&mut self, mut failed: Value, wrong: Block) {
        if self.i.fail_every > 0 {
            let at = offset_of!(Context, countdown) as i32;
            let left = self.b.ins().load(I64, PLAIN, self.context, at);
            let left = self.b.ins().iadd_imm(left, -1);
            self.b.ins().store(PLAIN, left, self.context, at);
            let now = self.b.ins().icmp_imm(IntCC::Equal, left, 0);
            failed = self.b.ins().bor(failed, now);
        }
        let go = self.b.create_block();
        self.branch(failed, wrong, go);
        self.b.switch_to_block(go);
    }

    /// Where the VM goes on at `at`; `stored` are up to date in memory.
    fn exit(&mut self, at: usize, stored: &[Reg]) -> Block {
        let same = |e: &&Exit| e.at == at && e.stored == stored;
        if let Some(known) = self.exits.iter().find(same) {
            return known.block;
        }
        let block = self.b.create_block();
        self.b.set_cold_block(block);
        self.exits.push(Exit {
            block,
            at,
            stored: stored.to_vec(),
        });
        block
    }

    fn fail(&mut self) {
        let failed = self.word(FAILED);
        self.b.ins().return_(&[failed]);
    }

    fn call(&mut self, f: FuncRef, args: &[Value]) -> Value {
        let call = self.b.ins().call(f, args);
        self.b.inst_results(call)[0]
    }

    // ---- instructions ----

    fn compare(&mut self, c: Cmp, kind: Kind, a: Value, b: Value) -> Value {
        if kind == Kind::Float {
            // With NaN every one but `!=` is false.
            let c = match c {
                Cmp::Eq => FloatCC::Equal,
                Cmp::Ne => FloatCC::NotEqual,
                Cmp::Lt => FloatCC::LessThan,
                Cmp::Le => FloatCC::LessThanOrEqual,
                Cmp::Gt => FloatCC::GreaterThan,
                Cmp::Ge => FloatCC::GreaterThanOrEqual,
            };
            return self.b.ins().fcmp(c, a, b);
        }
        let c = match c {
            Cmp::Eq => IntCC::Equal,
            Cmp::Ne => IntCC::NotEqual,
            Cmp::Lt => IntCC::SignedLessThan,
            Cmp::Le => IntCC::SignedLessThanOrEqual,
            Cmp::Gt => IntCC::SignedGreaterThan,
            Cmp::Ge => IntCC::SignedGreaterThanOrEqual,
        };
        self.b.ins().icmp(c, a, b)
    }

    /// Jumps to instruction `to` if `v` is `when`, else goes on.
    fn jump_if(&mut self, v: Value, when: bool, to: u16) {
        let go = self.b.create_block();
        if let Some(to) = self.blocks[usize::from(to)] {
            if when {
                self.branch(v, to, go);
            } else {
                self.branch(v, go, to);
            }
        }
        self.b.switch_to_block(go);
    }

    fn whole(&mut self, at: usize, op: Op, a: Value, b: Value) -> Value {
        let wrong = self.exit(at, &[]);
        let (v, over) = match op {
            Op::Add { .. } | Op::AddSmall { .. } => self.b.ins().sadd_overflow(a, b),
            Op::Sub { .. } | Op::SubSmall { .. } | Op::Neg { .. } => {
                self.b.ins().ssub_overflow(a, b)
            }
            Op::Mul { .. } => self.b.ins().smul_overflow(a, b),
            _ => {
                // The processor traps on both of these.
                let zero = self.b.ins().icmp_imm(IntCC::Equal, b, 0);
                self.check(zero, wrong);
                let least = self.b.ins().icmp_imm(IntCC::Equal, a, i64::MIN);
                let minus = self.b.ins().icmp_imm(IntCC::Equal, b, -1);
                let over = self.b.ins().band(least, minus);
                self.check(over, wrong);
                return if matches!(op, Op::Div { .. }) {
                    self.b.ins().sdiv(a, b)
                } else {
                    self.b.ins().srem(a, b)
                };
            }
        };
        self.check(over, wrong);
        v
    }

    fn real(&mut self, op: Op, a: Value, b: Value) -> Value {
        match op {
            Op::Add { .. } => self.b.ins().fadd(a, b),
            Op::Sub { .. } => self.b.ins().fsub(a, b),
            Op::Mul { .. } => self.b.ins().fmul(a, b),
            Op::Div { .. } => self.b.ins().fdiv(a, b),
            _ => self.call(self.i.helpers.float_rem, &[a, b]),
        }
    }

    /// The pointer of the array in register `a`; to `wrong` if there is none.
    fn array(&mut self, a: Reg, wrong: Block) -> Value {
        self.shared((self.frame, offset(a)), self.i.layout.array, wrong)
    }

    /// The pointer of the array or struct in `part`; to `wrong` if there is
    /// none.
    fn shared(&mut self, (from, at): Part, tag: u8, wrong: Block) -> Value {
        let head = self.variant(from, at);
        let other = (self.b.ins()).icmp_imm(IntCC::NotEqual, head, i64::from(tag));
        self.check(other, wrong);
        self.b.ins().load(I64, PLAIN, from, at + DATA)
    }

    /// Makes what `part` holds, by pointer `shared`, its own before a change:
    /// the pointer from then on.
    fn own(&mut self, (from, at): Part, shared: Value) -> Value {
        // Another thread may have let go of it just now.
        let holders = self.b.ins().iadd_imm(shared, i64::from(HOLDERS));
        let holders = self.b.ins().atomic_load(I64, PLAIN, holders);
        let weak = self.b.ins().load(I64, PLAIN, shared, WEAK);
        let both = self.b.ins().bor(holders, weak);
        let others = self.b.ins().icmp_imm(IntCC::NotEqual, both, 1);
        let after = self.b.create_block();
        self.b.append_block_param(after, I64);
        self.unlikely(others, |e| {
            let part = e.b.ins().iadd_imm(from, i64::from(at));
            let own = e.call(e.i.helpers.own, &[part]);
            e.b.ins().jump(after, &[BlockArg::Value(own)]);
        });
        self.b.ins().jump(after, &[BlockArg::Value(shared)]);
        self.b.switch_to_block(after);
        self.b.block_params(after)[0]
    }

    /// Element `i` of the array in `part`, to be changed if `change`.
    fn item(&mut self, part: Part, i: Value, change: bool, wrong: Block) -> Part {
        let mut array = self.shared(part, self.i.layout.array, wrong);
        let n = (self.b.ins()).load(I64, PLAIN, array, self.i.layout.len);
        // Below zero counts as far above.
        let c = IntCC::UnsignedGreaterThanOrEqual;
        let none = self.b.ins().icmp(c, i, n);
        self.check(none, wrong);
        if change {
            array = self.own(part, array);
        }
        (self.element(array, i), 0)
    }

    /// Field `names[name]` of the struct in `part`, the `n`th that `at` goes
    /// through.
    fn field(
        &mut self,
        at: usize,
        (n, name): (usize, usize),
        part: Part,
        change: bool,
        wrong: Block,
    ) -> Part {
        let Some((names, place)) = field(self.i.p, self.i.f, self.i.facts, at, n, name) else {
            // `direct` has seen to it that there is one.
            return part;
        };
        let l = self.i.layout;
        let mut shared = self.shared(part, l.structure, wrong);
        let has = self.b.ins().load(I64, PLAIN, shared, l.names);
        let want = self.word(names.address() as i64);
        let other = self.b.ins().icmp(IntCC::NotEqual, has, want);
        self.check(other, wrong);
        if change {
            shared = self.own(part, shared);
        }
        let place = place as i32 * REGISTER;
        if names.len() > INSIDE {
            let values = self.b.ins().load(I64, PLAIN, shared, l.outside);
            (values, place)
        } else {
            (shared, l.inside + place)
        }
    }

    /// The field of the variant in register `a` that is `names[place]`.
    fn payload(&mut self, a: Reg, (names, place): (Names, usize), wrong: Block) -> Part {
        let l = self.i.layout;
        let e = self.shared((self.frame, offset(a)), l.enumeration, wrong);
        let carries = self.b.ins().uload8(I64, PLAIN, e, l.carries);
        let fields = i64::from(l.carries_fields);
        let other = (self.b.ins()).icmp_imm(IntCC::NotEqual, carries, fields);
        self.check(other, wrong);
        let has = self.b.ins().load(I64, PLAIN, e, l.enum_names);
        let want = self.word(names.address() as i64);
        let other = self.b.ins().icmp(IntCC::NotEqual, has, want);
        self.check(other, wrong);
        let place = place as i32 * REGISTER;
        if names.len() > INSIDE {
            (self.b.ins().load(I64, PLAIN, e, l.enum_outside), place)
        } else {
            (e, l.enum_inside + place)
        }
    }

    /// Copies a value to register `d` as instruction `at` does.
    fn copy(&mut self, at: usize, d: Reg, (from, from_at): Part) {
        let l = self.i.layout;
        let head = self.b.ins().load(I64, PLAIN, from, from_at);
        let data = self.b.ins().load(I64, PLAIN, from, from_at + DATA);
        let tag = self.b.ins().band_imm(head, 0xff);
        let (shared, counted) = (self.b.create_block(), self.b.create_block());
        let (ready, after) = (self.b.create_block(), self.b.create_block());
        let unit = i64::from(l.unit);
        let owns = (self.b.ins()).icmp_imm(IntCC::UnsignedGreaterThan, tag, unit);
        self.branch(owns, shared, ready);
        self.b.switch_to_block(shared);
        let boxed = self.b.ins().iadd_imm(tag, -i64::from(l.option));
        let most = i64::from(l.err - l.option);
        let boxed = (self.b.ins()).icmp_imm(IntCC::UnsignedLessThanOrEqual, boxed, most);
        self.unlikely(boxed, |e| {
            let (to, from) = (e.address(d), e.b.ins().iadd_imm(from, i64::from(from_at)));
            e.b.ins().call(e.i.helpers.copy, &[to, from]);
            e.jump(after);
        });
        self.jump(counted);
        self.b.switch_to_block(counted);
        self.hold(data);
        self.jump(ready);
        self.b.switch_to_block(ready);
        // Only now: `d` may hold what the value is a part of.
        self.release(at, d);
        self.b.ins().store(PLAIN, head, self.frame, offset(d));
        (self.b.ins()).store(PLAIN, data, self.frame, offset(d) + DATA);
        self.jump(after);
        self.b.switch_to_block(after);
    }

    /// Counts one more holder of what `pointer` points to.
    fn hold(&mut self, pointer: Value) {
        let one = self.word(1);
        let holders = self.b.ins().iadd_imm(pointer, i64::from(HOLDERS));
        let add = AtomicRmwOp::Add;
        self.b.ins().atomic_rmw(I64, PLAIN, add, holders, one);
    }

    /// Writes to register `d`, as instruction `at` does, a value of the
    /// program's, which is always there: a constant that is not a number, or
    /// a variant without a payload.
    fn known(&mut self, at: usize, d: Reg, v: *const V) {
        // SAFETY: `v` is one of the values `Host` gave, and has two words. If
        // it is counted the second is its pointer; else it is not used.
        let (counted, [head, data]) = unsafe {
            let counted = matches!(&*v, V::String(_) | V::UserEnum(_));
            (counted, v.cast::<[std::mem::MaybeUninit<i64>; 2]>().read())
        };
        if !counted {
            let from = self.word(v as i64);
            return self.copy(at, d, (from, 0));
        }
        // SAFETY: the bytes of the first word besides the variant's may be
        // anything, so only that one is read; the pointer is initialized.
        let (tag, data) = unsafe { (head.as_ptr().cast::<u8>().read(), data.assume_init()) };
        let (head, data) = (self.word(tag.into()), self.word(data));
        self.hold(data);
        self.release(at, d);
        self.b.ins().store(PLAIN, head, self.frame, offset(d));
        (self.b.ins()).store(PLAIN, data, self.frame, offset(d) + DATA);
    }

    /// Whether register `a` holds the variant called `name`.
    fn is_variant(&mut self, a: Reg, name: Name) -> Value {
        let l = self.i.layout;
        let head = self.variant(self.frame, offset(a));
        let data = (self.b.ins()).load(I64, PLAIN, self.frame, offset(a) + DATA);
        let after = self.b.create_block();
        self.b.append_block_param(after, I64);
        let (own, other) = (self.b.create_block(), self.b.create_block());
        let is_enum = (self.b.ins()).icmp_imm(IntCC::Equal, head, i64::from(l.enumeration));
        self.branch(is_enum, own, other);
        self.b.switch_to_block(own);
        let has = self.b.ins().load(I64, PLAIN, data, l.variant);
        let is = (self.b.ins()).icmp_imm(IntCC::Equal, has, name.address() as i64);
        let is = self.b.ins().uextend(I64, is);
        self.b.ins().jump(after, &[BlockArg::Value(is)]);
        self.b.switch_to_block(other);
        let tagged = |e: &mut Self, tag: u8| {
            let is = (e.b.ins()).icmp_imm(IntCC::Equal, head, i64::from(tag));
            e.b.ins().uextend(I64, is)
        };
        let is = match &*name {
            "Some" | "None" => {
                let c = if &*name == "Some" {
                    IntCC::NotEqual
                } else {
                    IntCC::Equal
                };
                let option = tagged(self, l.option);
                let is = self.b.ins().icmp_imm(c, data, 0);
                let is = self.b.ins().uextend(I64, is);
                self.b.ins().band(option, is)
            }
            "Ok" => tagged(self, l.ok),
            "Err" => tagged(self, l.err),
            _ => self.word(0),
        };
        self.b.ins().jump(after, &[BlockArg::Value(is)]);
        self.b.switch_to_block(after);
        self.b.block_params(after)[0]
    }

    /// Does instruction `at` as `fast` does, which goes to the block it gets
    /// if register `a` holds no array. If that may well be, the VM does the
    /// instruction then; if not, it takes over.
    fn on_array(&mut self, at: usize, a: Reg, fast: impl FnOnce(&mut Self, Block)) {
        if self.i.facts.held(at, a).array {
            let wrong = self.exit(at, &[]);
            fast(self, wrong);
        } else {
            self.or_host(at, fast);
        }
    }

    /// Does instruction `at`, which does not jump, as `fast` does, or lets
    /// the VM do it where that goes to the block it gets.
    fn or_host(&mut self, at: usize, fast: impl FnOnce(&mut Self, Block)) {
        let (slow, after) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(slow);
        fast(self, slow);
        self.jump(after);
        self.b.switch_to_block(slow);
        self.step(at);
        self.jump(after);
        self.b.switch_to_block(after);
    }

    /// Copies a part of a value to register `d`, as instruction `at` does.
    fn read(&mut self, at: usize, d: Reg, (from, from_at): Part, wrong: Block) {
        let [held, _] = self.i.facts.written(at);
        if held.kind == Kind::Any {
            self.copy(at, d, (from, from_at));
        } else {
            let v = self.load_checked(from, from_at, held.kind, wrong);
            self.set(at, d, held.kind, v);
        }
    }

    /// Replaces a part of a value with register `v`.
    fn write(&mut self, at: usize, part: Part, v: Reg) {
        let kind = self.i.facts.kind(at, v);
        if kind != Kind::Any {
            let v = self.get(at, v);
            self.release_part(part);
            self.store(part.0, part.1, kind, v);
        } else if v >= self.i.f.locals {
            self.release_part(part);
            self.move_to(part, v);
        } else {
            let from = self.address(v);
            let to = self.b.ins().iadd_imm(part.0, i64::from(part.1));
            self.b.ins().call(self.i.helpers.copy, &[to, from]);
        }
    }

    /// The address of element `i`, which exists.
    fn element(&mut self, array: Value, i: Value) -> Value {
        let items = (self.b.ins()).load(I64, PLAIN, array, self.i.layout.items);
        let at = self.b.ins().imul_imm(i, i64::from(REGISTER));
        self.b.ins().iadd(items, at)
    }

    /// Emits instruction `at`; whether the code goes on to the next one.
    fn instruction(&mut self, at: usize) -> bool {
        let (p, f, facts) = (self.i.p, self.i.f, self.i.facts);
        let op = f.code[at];
        if !direct(p, f, facts, at, self.i.compiled) {
            self.step(at);
            return true;
        }
        let kind = |r: Reg| facts.kind(at, r);
        match op {
            Op::Small { d, k } => {
                let v = self.word(k.into());
                self.set(at, d, Kind::Int, v);
            }
            Op::Const { d, k } if matches!(p.consts[k as usize], IrValue::Unit) => {
                self.release(at, d);
                let unit = self.word(self.i.layout.unit.into());
                self.b.ins().istore8(PLAIN, unit, self.frame, offset(d));
            }
            Op::Const { d, k } if constant(&p.consts[k as usize]).0 == Kind::Any => {
                self.known(at, d, self.i.consts.wrapping_add(k as usize));
                self.checked(at, d);
            }
            Op::Variant { d, e } => {
                self.known(at, d, self.i.units.wrapping_add(e.into()));
                self.checked(at, d);
            }
            Op::EnumFields { d, a, e } => {
                let variant = &p.variants[usize::from(e)];
                let Some(shape) = variant.fields else {
                    self.step(at);
                    return true;
                };
                let shape = &p.shapes[usize::from(shape)];
                (a..a + shape.order.len() as Reg).for_each(|r| self.store_register(at, r));
                let (to, from) = (self.address(d), self.address(a));
                let variant = self.word(std::ptr::from_ref(variant) as i64);
                let shape = self.word(std::ptr::from_ref(shape) as i64);
                (self.b.ins()).call(self.i.helpers.fields, &[to, from, variant, shape]);
                self.checked(at, d);
            }
            Op::IsVariant { d, a, n } => {
                let is = self.is_variant(a, f.names[usize::from(n)]);
                self.set(at, d, Kind::Bool, is);
            }
            Op::JumpVariant { when, a, n, t } => {
                let is = self.is_variant(a, f.names[usize::from(n)]);
                if a >= f.locals {
                    self.release(at, a);
                }
                self.jump_if(is, when, t);
            }
            Op::PayloadField { d, a, f: name } => self.or_host(at, |e, slow| {
                if let Some(which) = carried(p, f, at, a, name.into()) {
                    let part = e.payload(a, which, slow);
                    e.read(at, d, part, slow);
                }
            }),
            Op::Const { d, k } => {
                let (kind, bits) = constant(&p.consts[k as usize]);
                let v = match kind {
                    Kind::Float => self.b.ins().f64const(f64::from_bits(bits)),
                    _ => self.word(bits as i64),
                };
                self.set(at, d, kind, v);
            }
            Op::Copy { d, a } | Op::Take { d, a } if kind(a) != Kind::Any => {
                let v = self.get(at, a);
                self.set(at, d, kind(a), v);
            }
            Op::Take { d, a } => self.take(at, d, a),
            Op::Copy { d, a } => self.copy(at, d, (self.frame, offset(a))),
            Op::Drop { a, n } => {
                for r in (a..a + n).filter(|r| facts.owns(at, *r)) {
                    self.release(at, r);
                }
            }
            Op::Add { d, a, b }
            | Op::Sub { d, a, b }
            | Op::Mul { d, a, b }
            | Op::Div { d, a, b }
            | Op::Rem { d, a, b } => {
                let (x, y) = (self.get(at, a), self.get(at, b));
                let v = if kind(a) == Kind::Int {
                    self.whole(at, op, x, y)
                } else {
                    self.real(op, x, y)
                };
                self.set(at, d, kind(a), v);
            }
            Op::AddSmall { d, a, k } | Op::SubSmall { d, a, k } => {
                let (x, y) = (self.get(at, a), self.word(k.into()));
                let v = self.whole(at, op, x, y);
                self.set(at, d, Kind::Int, v);
            }
            Op::Neg { d, a } => {
                let x = self.get(at, a);
                let v = if kind(a) == Kind::Int {
                    let zero = self.word(0);
                    self.whole(at, op, zero, x)
                } else {
                    self.b.ins().fneg(x)
                };
                self.set(at, d, kind(a), v);
            }
            Op::Not { d, a } => {
                let x = self.get(at, a);
                let v = self.b.ins().bxor_imm(x, 1);
                self.set(at, d, Kind::Bool, v);
            }
            Op::BitNot { d, a } => {
                let x = self.get(at, a);
                let v = self.b.ins().bnot(x);
                self.set(at, d, Kind::Int, v);
            }
            Op::Bits { op, d, a, b } => {
                let (x, y) = (self.get(at, a), self.get(at, b));
                if matches!(op, Bits::Shl | Bits::Shr) {
                    let wrong = self.exit(at, &[]);
                    let far = (self.b.ins()).icmp_imm(IntCC::UnsignedGreaterThan, y, 63);
                    self.check(far, wrong);
                }
                let v = match op {
                    Bits::And => self.b.ins().band(x, y),
                    Bits::Or => self.b.ins().bor(x, y),
                    Bits::Xor => self.b.ins().bxor(x, y),
                    Bits::Shl => self.b.ins().ishl(x, y),
                    Bits::Shr => self.b.ins().sshr(x, y),
                };
                self.set(at, d, Kind::Int, v);
            }
            Op::Compare { c, d, a, b } => {
                let (x, y) = (self.get(at, a), self.get(at, b));
                let v = self.compare(c, kind(a), x, y);
                let v = self.b.ins().uextend(I64, v);
                self.set(at, d, Kind::Bool, v);
            }
            Op::ToInt { d, a } => {
                let mut v = self.get(at, a);
                if kind(a) == Kind::Float {
                    // The least `Int64` is left to the VM too.
                    let wrong = self.exit(at, &[]);
                    let size = self.b.ins().fabs(v);
                    let limit = self.b.ins().f64const(9_223_372_036_854_775_808.0);
                    let c = FloatCC::UnorderedOrGreaterThanOrEqual;
                    let far = self.b.ins().fcmp(c, size, limit);
                    self.check(far, wrong);
                    v = self.b.ins().fcvt_to_sint_sat(I64, v);
                }
                self.set(at, d, Kind::Int, v);
            }
            Op::ToFloat { d, a } => {
                let mut v = self.get(at, a);
                if kind(a) != Kind::Float {
                    v = self.b.ins().fcvt_from_sint(F64, v);
                }
                self.set(at, d, Kind::Float, v);
            }
            Op::Sqrt { d, a } => {
                let x = self.get(at, a);
                let v = self.b.ins().sqrt(x);
                self.set(at, d, Kind::Float, v);
            }
            Op::Jump { t } => {
                if let Some(to) = self.blocks[t as usize] {
                    self.jump(to);
                }
                return false;
            }
            Op::JumpIf { when, a, t } => {
                let x = self.get(at, a);
                self.jump_if(x, when, t);
            }
            Op::JumpCmp { c, a, b, t } | Op::JumpNot { c, a, b, t } => {
                let (x, y) = (self.get(at, a), self.get(at, b));
                let v = self.compare(c, kind(a), x, y);
                self.jump_if(v, matches!(op, Op::JumpCmp { .. }), t);
            }
            Op::JumpCmpSmall { c, a, k, t } | Op::JumpNotSmall { c, a, k, t } => {
                let (x, y) = (self.get(at, a), self.word(k.into()));
                let v = self.compare(c, Kind::Int, x, y);
                self.jump_if(v, matches!(op, Op::JumpCmpSmall { .. }), t);
            }
            // The VM does these for what is not an array.
            Op::Len { d, a } => self.on_array(at, a, |e, slow| {
                let array = e.array(a, slow);
                let n = (e.b.ins()).load(I64, PLAIN, array, e.i.layout.len);
                e.set(at, d, Kind::Int, n);
            }),
            Op::Index { d, a, i } => self.on_array(at, a, |e, slow| {
                let i = e.get(at, i);
                let item = e.item((e.frame, offset(a)), i, false, slow);
                e.read(at, d, item, slow);
            }),
            Op::Field { d, a, f } => {
                let wrong = self.exit(at, &[]);
                let part = (self.frame, offset(a));
                let part = self.field(at, (0, f.into()), part, false, wrong);
                self.read(at, d, part, wrong);
            }
            Op::IndexField { f, d, a, i } => {
                let wrong = self.exit(at, &[]);
                let i = self.get(at, i);
                let item = self.item((self.frame, offset(a)), i, false, wrong);
                let part = self.field(at, (0, f.into()), item, false, wrong);
                self.read(at, d, part, wrong);
            }
            Op::SetIndex { a, i, v } => self.on_array(at, a, |e, slow| {
                let i = e.get(at, i);
                let item = e.item((e.frame, offset(a)), i, true, slow);
                e.write(at, item, v);
            }),
            Op::SetPlace { p, a, i, v } => {
                // Until the last check only copies nobody can tell are made.
                let wrong = self.exit(at, &[]);
                let mut part = (self.frame, offset(a));
                let (mut key, mut structs) = (i, 0);
                for step in &f.places[usize::from(p)].steps {
                    part = match step {
                        Step::Index => {
                            let i = self.get(at, key);
                            key += 1;
                            self.item(part, i, true, wrong)
                        }
                        Step::Field(name) => {
                            let which = (structs, usize::from(*name));
                            structs += 1;
                            self.field(at, which, part, true, wrong)
                        }
                    };
                }
                self.write(at, part, v);
            }
            Op::Struct { d, a, s } => {
                let shape = &self.i.p.shapes[usize::from(s)];
                (a..a + shape.order.len() as Reg).for_each(|r| self.store_register(at, r));
                let (to, from) = (self.address(d), self.address(a));
                let shape = self.word(std::ptr::from_ref(shape) as i64);
                (self.b.ins()).call(self.i.helpers.structure, &[to, from, shape]);
            }
            Op::Array { d, a, n } => {
                (a..a + n).for_each(|r| self.store_register(at, r));
                let (to, from) = (self.address(d), self.address(a));
                let n = self.word(n.into());
                self.b.ins().call(self.i.helpers.array, &[to, from, n]);
            }
            Op::Push { a, v } => {
                let wrong = self.exit(at, &[]);
                let to = self.address(a);
                let refused = if is_number(kind(v)) {
                    let x = self.get(at, v);
                    let (head, bits) = self.words(kind(v), x);
                    self.call(self.i.helpers.push, &[to, head, bits])
                } else {
                    self.store_register(at, v);
                    let from = self.address(v);
                    let take = self.word((v >= f.locals).into());
                    self.call(self.i.helpers.push_value, &[to, from, take])
                };
                // Not a `check`: it has been done.
                let go = self.b.create_block();
                self.branch(refused, wrong, go);
                self.b.switch_to_block(go);
            }
            Op::ForStart { a } => self.on_array(at, a, |e, slow| {
                // The VM makes an array of anything else.
                e.array(a, slow);
                e.release(at, a + 1);
                let zero = e.word(0);
                let [_, position] = facts.written(at);
                if position.kind == Kind::Any {
                    e.store(e.frame, offset(a + 1), Kind::Int, zero);
                } else {
                    e.define(position, zero);
                }
            }),
            Op::ForNext { d, a, t } => {
                let wrong = self.exit(at, &[]);
                let array = self.array(a, wrong);
                let i = self.get(at, a + 1);
                let n = (self.b.ins()).load(I64, PLAIN, array, self.i.layout.len);
                let left = self.b.ins().icmp(IntCC::UnsignedLessThan, i, n);
                let (next, after) = (self.b.create_block(), self.b.create_block());
                self.branch(left, next, after);
                self.b.switch_to_block(next);
                let [item, position] = facts.written(at);
                if item.kind == Kind::Any {
                    let (to, items) = (self.address(d), self.address(a));
                    self.b.ins().call(self.i.helpers.item, &[to, items, i]);
                } else {
                    let from = self.element(array, i);
                    let v = self.load_checked(from, 0, item.kind, wrong);
                    self.set(at, d, item.kind, v);
                }
                let i = self.b.ins().iadd_imm(i, 1);
                self.define(position, i);
                if let Some(to) = self.blocks[usize::from(t)] {
                    self.jump(to);
                }
                self.b.switch_to_block(after);
            }
            Op::Call { d, a, f } => self.call_function(at, d, a, usize::from(f)),
            Op::Return { a } => {
                self.return_value(at, a);
                return false;
            }
            // `direct` lets nothing else through.
            _ => self.step(at),
        }
        true
    }

    /// Lets the VM do the instruction.
    fn step(&mut self, at: usize) {
        let (p, f) = (self.i.p, self.i.f);
        let op = f.code[at];
        op.reads(f, p, |r| self.store_register(at, r));
        let (me, here) = (self.word(self.i.me as i64), self.word(at as i64));
        let next = self.call(self.i.helpers.step, &[self.context, self.frame, me, here]);
        let failed = self.b.ins().icmp_imm(IntCC::Equal, next, FAILED);
        self.unlikely(failed, Self::fail);
        if let Some(to) = op.target() {
            let jumped = self.b.ins().icmp_imm(IntCC::Equal, next, to as i64);
            let (jump, go) = (self.b.create_block(), self.b.create_block());
            self.branch(jumped, jump, go);
            self.b.switch_to_block(jump);
            self.written_by_vm(at, to, true);
            if let Some(to) = self.blocks[to] {
                self.jump(to);
            }
            self.b.switch_to_block(go);
        }
        self.written_by_vm(at, at + 1, false);
    }

    /// After instruction `at` has written to `d` in memory something that is
    /// not a number, though one may have been expected.
    fn checked(&mut self, at: usize, d: Reg) {
        debug_assert!(writes(&self.i.f.code[at], false).eq([d]));
        self.written_by_vm(at, at + 1, false);
    }

    /// Takes what the VM wrote at `at` out of memory; `to` runs next.
    fn written_by_vm(&mut self, at: usize, to: usize, jumped: bool) {
        let stored: Vec<Reg> = writes(&self.i.f.code[at], jumped).collect();
        for (r, held) in stored.iter().zip(self.i.facts.written(at)) {
            if held.kind != Kind::Any && self.i.facts.live(to, *r) {
                let wrong = self.exit(to, &stored);
                let v = self.load_checked(self.frame, offset(*r), held.kind, wrong);
                self.define(held, v);
            }
        }
    }

    fn call_function(&mut self, at: usize, d: Reg, a: Reg, callee: usize) {
        let (Some(target), Some(f)) = (self.i.callees.get(&callee).copied(), &self.i.p.fns[callee])
        else {
            return self.step(at);
        };
        let helpers = self.i.helpers;
        // The VM reports calls that are too deep.
        let wrong = self.exit(at, &[]);
        let depth_at = offset_of!(Context, depth) as i32;
        let depth_at = (self.b.ins()).load(I64, PLAIN, self.context, depth_at);
        let depth = self.b.ins().load(I64, PLAIN, depth_at, 0);
        let most = flux_value::MAX_CALL_DEPTH as i64;
        let deep = (self.b.ins()).icmp_imm(IntCC::UnsignedGreaterThanOrEqual, depth, most);
        self.check(deep, wrong);
        for r in a..a + f.params {
            self.store_register(at, r);
        }
        let deeper = self.b.ins().iadd_imm(depth, 1);
        self.b.ins().store(PLAIN, deeper, depth_at, 0);

        // Out of registers or native stack: the host has more.
        let frame = self.address(a);
        let last = (self.b.ins()).iadd_imm(frame, i64::from(f.regs) * i64::from(REGISTER));
        let end = offset_of!(Context, end) as i32;
        let end = self.b.ins().load(I64, PLAIN, self.context, end);
        let long = self.b.ins().icmp(IntCC::UnsignedGreaterThan, last, end);
        let stack = self.b.ins().get_stack_pointer(I64);
        let limit = offset_of!(Context, stack_limit) as i32;
        let limit = self.b.ins().load(I64, PLAIN, self.context, limit);
        let low = self.b.ins().icmp(IntCC::UnsignedLessThan, stack, limit);
        let more = self.b.ins().bor(long, low);
        let called = self.b.create_block();
        self.b.append_block_param(called, I64);
        let number = self.word(callee as i64);
        self.unlikely(more, |e| {
            let status = e.call(helpers.call, &[e.context, frame, number]);
            e.b.ins().jump(called, &[BlockArg::Value(status)]);
        });
        let status = self.call(target, &[self.context, frame]);
        self.b.ins().jump(called, &[BlockArg::Value(status)]);
        self.b.switch_to_block(called);
        let status = self.b.block_params(called)[0];
        self.b.ins().store(PLAIN, depth, depth_at, 0);

        // The result is in `a`; when it is moved but not what was expected,
        // or the callee does better on the VM, the VM goes on.
        let next = at + 1;
        let (done, leave) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(leave);
        let other = self.b.ins().icmp_imm(IntCC::NotEqual, status, DONE);
        self.unlikely(other, |e| {
            let fail = |e: &mut Self| {
                let (me, next) = (e.word(e.i.me as i64), e.word(next as i64));
                e.b.ins().call(helpers.trace, &[e.context, me, next]);
                e.fail();
            };
            let failed = e.b.ins().icmp_imm(IntCC::Equal, status, FAILED);
            e.unlikely(failed, fail);
            let status = e.call(helpers.finish, &[e.context, frame, number, status]);
            let failed = e.b.ins().icmp_imm(IntCC::Equal, status, FAILED);
            e.unlikely(failed, fail);
            let on_vm = e.b.ins().icmp_imm(IntCC::Equal, status, DONE_ON_VM);
            e.branch(on_vm, leave, done);
        });
        self.jump(done);

        self.b.switch_to_block(leave);
        self.take(at, d, a);
        let exit = self.exit(next, &[d]);
        self.jump(exit);

        self.b.switch_to_block(done);
        let [held, _] = self.i.facts.written(at);
        if held.kind == Kind::Any {
            self.take(at, d, a);
        } else {
            let v = self.load_checked(self.frame, offset(a), held.kind, leave);
            self.set(at, d, held.kind, v);
        }
    }

    fn return_value(&mut self, at: usize, a: Reg) {
        let kind = self.i.facts.kind(at, a);
        let words = if kind == Kind::Any {
            // It outlives the locals, of which it may be one.
            let load = |e: &mut Self, half| (e.b.ins()).load(I64, PLAIN, e.frame, offset(a) + half);
            let words = (load(self, 0), load(self, DATA));
            let unit = self.word(self.i.layout.unit.into());
            self.b.ins().istore8(PLAIN, unit, self.frame, offset(a));
            words
        } else {
            let v = self.get(at, a);
            self.words(kind, v)
        };
        for r in &self.i.f.release {
            self.release(at, *r);
        }
        self.b.ins().store(PLAIN, words.0, self.frame, 0);
        self.b.ins().store(PLAIN, words.1, self.frame, DATA);
        let done = self.word(DONE);
        self.b.ins().return_(&[done]);
    }
}

fn offset(r: Reg) -> i32 {
    i32::from(r) * REGISTER
}
