//! Which registers hold a number or Boolean of a known type.
//!
//! The types are guesses from the bytecode alone: both operands of `+` and
//! its result have one type, a loop's bound has its counter's, an argument
//! its parameter's. A wrong guess costs speed, not correctness: compiled code
//! checks each value it takes from memory.

use flux_ir::flat::{FlatFn, FlatProgram, Op, Reg, Step};
use flux_ir::IrValue;
use flux_value::{Name, Names};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Int,
    Float,
    Bool,
    /// Anything else, or not known: it stays in memory.
    Any,
}

/// One value an instruction writes, by number.
type Def = u32;

/// The definitions of all functions, and what is known about them.
#[derive(Default)]
struct Defs {
    /// Union-find over what has one type.
    same: Vec<Def>,
    kind: Vec<Option<Kind>>,
    /// Per type: that of its elements.
    element: Vec<Option<Def>>,
    /// Per type: those of its fields, and all its fields' names if some
    /// instruction builds it.
    fields: Vec<Vec<(Name, Def)>>,
    names: Vec<Option<Names>>,
    /// Per type: whether some instruction builds an array of it.
    array: Vec<bool>,
    /// Union-find over what is one variable: definitions of a register that
    /// meet where paths join. A copy has the type of its source, but is
    /// another variable.
    variable: Vec<Def>,
}

fn root(up: &mut [Def], mut n: Def) -> Def {
    while up[n as usize] != n {
        up[n as usize] = up[up[n as usize] as usize];
        n = up[n as usize];
    }
    n
}

impl Defs {
    fn new_def(&mut self) -> Def {
        let n = self.same.len() as Def;
        self.same.push(n);
        self.variable.push(n);
        self.kind.push(None);
        self.element.push(None);
        self.fields.push(Vec::new());
        self.names.push(None);
        self.array.push(false);
        n
    }

    fn many(&mut self, n: usize) -> Vec<Def> {
        (0..n).map(|_| self.new_def()).collect()
    }

    /// `def` is a `kind`; contradictions make it `Any`.
    fn is(&mut self, def: Def, kind: Kind) {
        let known = &mut self.kind[root(&mut self.same, def) as usize];
        *known = Some(match *known {
            Some(other) if other != kind => Kind::Any,
            _ => kind,
        });
    }

    fn unify(&mut self, a: Def, b: Def) {
        let (a, b) = (root(&mut self.same, a), root(&mut self.same, b));
        if a == b {
            return;
        }
        self.same[b as usize] = a;
        if let Some(kind) = self.kind[b as usize] {
            self.is(a, kind);
        }
        match (self.element[a as usize], self.element[b as usize]) {
            (Some(x), Some(y)) => self.unify(x, y),
            (None, y) => self.element[a as usize] = y,
            _ => {}
        }
        self.array[a as usize] |= self.array[b as usize];
        let names = self.names[b as usize];
        if let Some(names) = names {
            self.built(a, names);
        }
        for (name, def) in std::mem::take(&mut self.fields[b as usize]) {
            let known = self.field(a, name);
            self.unify(known, def);
        }
    }

    /// `def` is a struct with fields `names`, or there is a contradiction.
    fn built(&mut self, def: Def, names: Names) {
        self.is(def, Kind::Any);
        let def = root(&mut self.same, def);
        self.names[def as usize].get_or_insert(names);
    }

    /// The type of field `name` of the struct `def`.
    fn field(&mut self, def: Def, name: Name) -> Def {
        self.is(def, Kind::Any);
        let def = root(&mut self.same, def) as usize;
        if let Some((_, known)) = self.fields[def].iter().find(|(n, _)| *n == name) {
            return *known;
        }
        let new = self.new_def();
        self.fields[def].push((name, new));
        new
    }

    fn element(&mut self, array: Def) -> Def {
        self.is(array, Kind::Any);
        let array = root(&mut self.same, array) as usize;
        if let Some(e) = self.element[array] {
            return e;
        }
        let e = self.new_def();
        self.element[array] = Some(e);
        e
    }

    fn is_array(&mut self, def: Def) {
        let def = root(&mut self.same, def);
        self.array[def as usize] = true;
    }

    fn join(&mut self, a: Def, b: Def) {
        self.unify(a, b);
        let (a, b) = (root(&mut self.variable, a), root(&mut self.variable, b));
        self.variable[b as usize] = a;
    }
}

/// A register's value at some point: the variable, if it is kept in one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Held {
    pub kind: Kind,
    pub variable: u32,
    /// Surely an array and not, say, a map, unless a guess is wrong.
    pub array: bool,
}

/// What is known about one function.
pub(super) struct Facts {
    regs: usize,
    /// Per instruction and register: whether the value is read later.
    live: Vec<bool>,
    /// Per instruction and register, before the instruction.
    held: Vec<Held>,
    /// Per instruction: the values it writes, in the order of [`writes`].
    written: Vec<[Held; 2]>,
    /// Per instruction: the names of the fields of each struct it goes
    /// through, if known.
    structs: Vec<Vec<Option<Names>>>,
    /// Per instruction and register, before the instruction: whether the
    /// register's memory may hold something that must be released.
    owns: Vec<bool>,
    /// Per instruction: whether any path leads there.
    reached: Vec<bool>,
    /// Per instruction: whether it is in a loop.
    pub looped: Vec<bool>,
}

impl Facts {
    pub fn live(&self, at: usize, r: Reg) -> bool {
        self.live[at * self.regs + usize::from(r)]
    }
    pub fn held(&self, at: usize, r: Reg) -> Held {
        self.held[at * self.regs + usize::from(r)]
    }
    pub fn kind(&self, at: usize, r: Reg) -> Kind {
        self.held(at, r).kind
    }
    pub fn written(&self, at: usize) -> [Held; 2] {
        self.written[at]
    }
    /// The fields of the `n`th struct that instruction `at` goes through.
    pub fn names(&self, at: usize, n: usize) -> Option<Names> {
        self.structs[at][n]
    }
    pub fn owns(&self, at: usize, r: Reg) -> bool {
        self.owns[at * self.regs + usize::from(r)]
    }
    pub fn reached(&self, at: usize) -> bool {
        self.reached[at]
    }
}

/// The registers an instruction writes, if it goes on or if it jumps.
pub(super) fn writes(op: &Op, jumps: bool) -> impl Iterator<Item = Reg> {
    let (first, second) = match *op {
        Op::ForStart { a } => (Some(a), Some(a + 1)),
        Op::ForNext { d, a, .. } if jumps => (Some(d), Some(a + 1)),
        Op::Unwrap { a, .. } => (Some(a), None),
        _ => (op.always_writes(), None),
    };
    first.into_iter().chain(second)
}

/// Instructions times registers, above which a function stays on the VM.
const LIMIT: usize = 1 << 18;
/// Registers, for the same: each may take room on the native stack.
const MAX_REGS: usize = 1000;

fn live(f: &FlatFn, p: &FlatProgram) -> Vec<bool> {
    let (n, regs) = (f.code.len(), usize::from(f.regs));
    let mut live = vec![false; (n + 1) * regs];
    let mut now = vec![false; regs];
    loop {
        let mut changed = false;
        for at in (0..n).rev() {
            let op = &f.code[at];
            now.fill(false);
            let mut follow = |next: usize, jumps: bool| {
                // A loop's variable is written only if there is an element.
                let written: [Option<Reg>; 2] = {
                    let mut all = writes(op, jumps);
                    [all.next(), all.next()]
                };
                for (r, now) in now.iter_mut().enumerate() {
                    let kept = !written.contains(&Some(r as Reg));
                    *now |= kept && live[next * regs + r];
                }
            };
            if !matches!(op, Op::Jump { .. } | Op::Return { .. }) {
                follow(at + 1, false);
            }
            if let Some(t) = op.target() {
                follow(t, true);
            }
            op.reads(f, p, |r| now[usize::from(r)] = true);
            let before = &mut live[at * regs..(at + 1) * regs];
            if before != now {
                before.copy_from_slice(&now);
                changed = true;
            }
        }
        if !changed {
            return live;
        }
    }
}

struct Signatures {
    params: Vec<Vec<Def>>,
    results: Vec<Def>,
    /// Per reactive value.
    nodes: Vec<Def>,
}

/// What `op` says about types; `now` is what each register holds before it
/// and `d` what it writes. Returns the structs it goes through.
fn learn(
    op: &Op,
    now: &[Def],
    d: Def,
    me: usize,
    p: &FlatProgram,
    s: &Signatures,
    t: &mut Defs,
) -> Vec<Def> {
    let g = |r: Reg| now[usize::from(r)];
    let name = |n: usize| p.fns[me].as_ref().map(|f| f.names[n]);
    let mut structs = Vec::new();
    match *op {
        Op::Small { .. } | Op::Len { .. } | Op::ToInt { .. } => t.is(d, Kind::Int),
        Op::Const { k, .. } => t.is(d, constant(&p.consts[k as usize]).0),
        Op::Copy { a, .. } | Op::Take { a, .. } | Op::Neg { a, .. } => t.unify(d, g(a)),
        Op::Add { a, b, .. }
        | Op::Sub { a, b, .. }
        | Op::Mul { a, b, .. }
        | Op::Div { a, b, .. }
        | Op::Rem { a, b, .. } => {
            t.unify(d, g(a));
            t.unify(d, g(b));
        }
        Op::AddSmall { a, .. } | Op::SubSmall { a, .. } => {
            t.unify(d, g(a));
            t.is(d, Kind::Int);
        }
        Op::Bits { a, .. } | Op::BitNot { a, .. } => {
            t.unify(d, g(a));
            t.is(d, Kind::Int);
        }
        Op::Not { a, .. } => {
            t.is(d, Kind::Bool);
            t.is(g(a), Kind::Bool);
        }
        Op::JumpIf { a, .. } => t.is(g(a), Kind::Bool),
        Op::Compare { a, b, .. } => {
            t.is(d, Kind::Bool);
            t.unify(g(a), g(b));
        }
        Op::JumpCmp { a, b, .. } | Op::JumpNot { a, b, .. } => t.unify(g(a), g(b)),
        Op::JumpCmpSmall { a, .. } | Op::JumpNotSmall { a, .. } => t.is(g(a), Kind::Int),
        Op::ToFloat { .. } => t.is(d, Kind::Float),
        Op::Sqrt { a, .. } => {
            t.is(d, Kind::Float);
            t.is(g(a), Kind::Float);
        }
        Op::IsVariant { .. } => t.is(d, Kind::Bool),
        Op::Array { a, n, .. } => {
            t.is_array(d);
            let e = t.element(d);
            (a..a + n).for_each(|r| t.unify(e, g(r)));
        }
        Op::Index { a, .. } | Op::ForNext { a, .. } => {
            let e = t.element(g(a));
            t.unify(d, e);
        }
        Op::SetIndex { a, v, .. } | Op::Push { a, v } => {
            if matches!(op, Op::Push { .. }) {
                t.is_array(g(a));
            }
            let e = t.element(g(a));
            t.unify(e, g(v));
        }
        Op::Struct { a, s, .. } => {
            let shape = &p.shapes[usize::from(s)];
            t.built(d, shape.names);
            for (name, at) in shape.names.iter().zip(&shape.order) {
                let field = t.field(d, *name);
                t.unify(field, g(a + at));
            }
        }
        Op::Field { a, f, .. } => {
            if let Some(name) = name(f.into()) {
                structs.push(g(a));
                let field = t.field(g(a), name);
                t.unify(d, field);
            }
        }
        Op::IndexField { a, f, .. } => {
            if let Some(name) = name(f.into()) {
                let item = t.element(g(a));
                structs.push(item);
                let field = t.field(item, name);
                t.unify(d, field);
            }
        }
        Op::SetPlace { p: place, a, v, .. } => {
            let mut part = g(a);
            let f = p.fns[me].as_ref();
            for step in f.iter().flat_map(|f| &f.places[usize::from(place)].steps) {
                match step {
                    Step::Index => part = t.element(part),
                    Step::Field(n) => {
                        if let Some(name) = name(usize::from(*n)) {
                            structs.push(part);
                            part = t.field(part, name);
                        }
                    }
                }
            }
            t.unify(part, g(v));
        }
        Op::ForStart { a } => {
            let (from, to) = (t.element(g(a)), t.element(d));
            t.unify(from, to);
        }
        Op::Call { a, f, .. } => {
            for (i, param) in s.params[usize::from(f)].iter().enumerate() {
                t.unify(now[usize::from(a) + i], *param);
            }
            t.unify(d, s.results[usize::from(f)]);
        }
        Op::Return { a } => {
            t.unify(s.results[me], g(a));
        }
        Op::Read { n, .. } => t.unify(d, s.nodes[usize::from(n)]),
        Op::Write { a, n, .. } => t.unify(s.nodes[usize::from(n)], g(a)),
        // What the rest writes is known by how it is used, if at all.
        _ => {}
    }
    structs
}

/// How a constant is held, and its bits.
pub(super) fn constant(v: &IrValue) -> (Kind, u64) {
    match v {
        IrValue::Int(n) => match i64::try_from(*n) {
            Ok(n) => (Kind::Int, n as u64),
            Err(_) => (Kind::Any, 0),
        },
        IrValue::Float(x) => (Kind::Float, x.to_bits()),
        IrValue::Bool(b) => (Kind::Bool, u64::from(*b)),
        _ => (Kind::Any, 0),
    }
}

/// Per instruction that is reached: what each register holds before it.
type States = Vec<Option<Vec<Def>>>;

/// What [`walk`] found: the states, and per instruction what it writes.
struct Walked {
    states: States,
    written: Vec<[Def; 2]>,
    structs: Vec<Vec<Def>>,
}

fn walk(
    me: usize,
    f: &FlatFn,
    live: &[bool],
    p: &FlatProgram,
    s: &Signatures,
    t: &mut Defs,
) -> Walked {
    let (n, regs) = (f.code.len(), usize::from(f.regs));
    let nothing = t.new_def();
    t.is(nothing, Kind::Any);
    let mut first = vec![nothing; regs];
    first[..s.params[me].len()].copy_from_slice(&s.params[me]);
    let mut states: States = vec![None; n];
    states[0] = Some(first);
    let mut written = vec![[nothing; 2]; n];
    let mut structs = vec![Vec::new(); n];
    let mut seen = vec![false; n];
    let mut next = vec![0];
    while let Some(at) = next.pop() {
        if std::mem::replace(&mut seen[at], true) {
            continue;
        }
        let Some(before) = states[at].clone() else {
            continue;
        };
        let op = &f.code[at];
        let d = t.new_def();
        structs[at] = learn(op, &before, d, me, p, s, t);
        // A loop's position is a number; the rest of a pair is not.
        let position = t.new_def();
        t.is(position, Kind::Int);
        written[at] = [d, position];
        let mut flow = |to: usize, jumps: bool, t: &mut Defs| {
            let mut after = before.clone();
            for (r, def) in writes(op, jumps).zip([d, position]) {
                after[usize::from(r)] = def;
            }
            match &states[to] {
                None => states[to] = Some(after),
                Some(known) => {
                    for r in (0..regs).filter(|r| live[to * regs + r]) {
                        t.join(known[r], after[r]);
                    }
                }
            }
            next.push(to);
        };
        if !matches!(op, Op::Jump { .. } | Op::Return { .. }) {
            flow(at + 1, false, t);
        }
        if let Some(to) = op.target() {
            flow(to, true, t);
        }
    }
    Walked {
        states,
        written,
        structs,
    }
}

/// Per instruction and register: whether its memory may own something.
fn owning(f: &FlatFn, held: &[Held], written: &[[Held; 2]], reached: &[bool]) -> Vec<bool> {
    let (n, regs) = (f.code.len(), usize::from(f.regs));
    let mut owns = vec![false; (n + 1) * regs];
    for r in 0..usize::from(f.params) {
        owns[r] = held[r].kind == Kind::Any;
    }
    let mut changed = true;
    while std::mem::take(&mut changed) {
        for at in (0..n).filter(|at| reached[*at]) {
            let op = &f.code[at];
            let mut flow = |to: usize, jumps: bool| {
                let mut after = owns[at * regs..(at + 1) * regs].to_vec();
                match *op {
                    Op::Take { a, .. } => after[usize::from(a)] = false,
                    Op::Drop { a, n } => {
                        after[usize::from(a)..usize::from(a) + usize::from(n)].fill(false);
                    }
                    _ => {}
                }
                for (r, new) in writes(op, jumps).zip(written[at]) {
                    after[usize::from(r)] = new.kind == Kind::Any;
                }
                for (known, new) in owns[to * regs..].iter_mut().zip(after) {
                    changed |= new && !*known;
                    *known |= new;
                }
            };
            if !matches!(op, Op::Jump { .. } | Op::Return { .. }) {
                flow(at + 1, false);
            }
            if let Some(to) = op.target() {
                flow(to, true);
            }
        }
    }
    owns
}

/// The facts of each function `wanted` names; `None` for the others and for
/// those too large.
pub(super) fn analyse(p: &FlatProgram, wanted: &[bool]) -> Vec<Option<Facts>> {
    let mut t = Defs::default();
    let s = Signatures {
        // Of functions, then of the other bodies.
        params: (0..p.fns.len())
            .map(|i| match (p.params.get(i), &p.fns[i]) {
                (Some(n), _) => t.many(usize::from(*n)),
                (None, Some(f)) => t.many(usize::from(f.params)),
                (None, None) => Vec::new(),
            })
            .collect(),
        results: t.many(p.fns.len()),
        nodes: t.many(p.nodes),
    };
    let chosen = |i: usize| {
        let f = p.fns[i].as_ref().filter(|_| wanted[i])?;
        let regs = usize::from(f.regs);
        (regs <= MAX_REGS && (f.code.len() + 1) * regs <= LIMIT).then_some(f)
    };
    let walked: Vec<_> = (0..wanted.len())
        .map(|i| {
            let f = chosen(i)?;
            let live = live(f, p);
            let walked = walk(i, f, &live, p, &s, &mut t);
            Some((f, live, walked))
        })
        .collect();
    let hold = |t: &mut Defs, def: Def| Held {
        kind: t.kind[root(&mut t.same, def) as usize].unwrap_or(Kind::Any),
        variable: root(&mut t.variable, def),
        array: t.array[root(&mut t.same, def) as usize],
    };
    let mut facts = |(f, live, walked): (&FlatFn, Vec<bool>, Walked)| {
        let regs = usize::from(f.regs);
        let states = walked.states;
        let written: Vec<_> = (walked.written.iter())
            .map(|w| w.map(|def| hold(&mut t, def)))
            .collect();
        let structs = walked.structs.iter().map(|all| {
            let names = |def: &Def| t.names[root(&mut t.same, *def) as usize];
            all.iter().map(names).collect()
        });
        let structs = structs.collect();
        let nothing = Held {
            kind: Kind::Any,
            variable: 0,
            array: false,
        };
        let mut held = vec![nothing; (f.code.len() + 1) * regs];
        for (at, state) in states.iter().enumerate() {
            for (r, def) in state.iter().flatten().enumerate() {
                held[at * regs + r] = hold(&mut t, *def);
            }
        }
        let reached: Vec<bool> = states.iter().map(Option::is_some).collect();
        let mut looped = vec![false; f.code.len()];
        for (at, op) in f.code.iter().enumerate() {
            if let Some(to) = op.target().filter(|to| *to <= at) {
                looped[to..=at].fill(true);
            }
        }
        Facts {
            regs,
            owns: owning(f, &held, &written, &reached),
            live,
            held,
            written,
            structs,
            reached,
            looped,
        }
    };
    walked.into_iter().map(|w| w.map(&mut facts)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flux_ir::flat::Cmp;

    fn function(params: u16, regs: u16, code: Vec<Op>) -> FlatFn {
        FlatFn {
            name: "f".into(),
            params,
            locals: regs,
            regs,
            locs: vec![None; code.len()],
            code,
            names: vec![],
            hints: vec![],
            places: vec![],
            release: vec![],
        }
    }

    fn facts(f: FlatFn) -> Facts {
        let p = FlatProgram {
            params: vec![f.params],
            fns: vec![Some(f)],
            ..Default::default()
        };
        analyse(&p, &[true]).remove(0).unwrap()
    }

    #[test]
    fn a_use_tells_the_type_and_a_copy_is_another_variable() {
        // let mut s = 0; let mut i = p; while i < 9 { s += i; i += 1 }; s
        let f = facts(function(
            1,
            3,
            vec![
                Op::Small { d: 1, k: 0 },
                Op::Copy { d: 2, a: 0 },
                Op::JumpNotSmall {
                    c: Cmp::Lt,
                    a: 2,
                    k: 9,
                    t: 6,
                },
                Op::Add { d: 1, a: 1, b: 2 },
                Op::AddSmall { d: 2, a: 2, k: 1 },
                Op::Jump { t: 2 },
                Op::Return { a: 1 },
            ],
        ));
        assert_eq!(f.kind(0, 0), Kind::Int);
        let (s, i) = (f.held(3, 1), f.held(3, 2));
        assert_eq!((s.kind, i.kind), (Kind::Int, Kind::Int));
        assert_ne!(s.variable, i.variable);
        assert_eq!(f.held(6, 1), s);
        assert!(f.live(3, 2) && !f.live(6, 2));
        assert_eq!(f.looped, [false, false, true, true, true, true, false]);
    }

    #[test]
    fn a_register_used_for_two_types_is_two_variables() {
        let f = facts(function(
            1,
            2,
            vec![
                Op::ToFloat { d: 1, a: 0 },
                Op::Sqrt { d: 0, a: 1 },
                Op::Small { d: 1, k: 3 },
                Op::Return { a: 1 },
            ],
        ));
        assert_eq!((f.kind(1, 1), f.kind(3, 1)), (Kind::Float, Kind::Int));
        assert_eq!(f.kind(2, 0), Kind::Float);
    }

    #[test]
    fn a_register_that_held_an_array_owns_it_until_it_is_taken() {
        let array = Op::Array { d: 0, a: 0, n: 0 };
        let f = facts(function(
            0,
            2,
            vec![
                array,
                Op::Len { d: 1, a: 0 },
                Op::Small { d: 0, k: 1 },
                array,
                Op::Take { d: 1, a: 0 },
                Op::Return { a: 1 },
            ],
        ));
        let owns: Vec<_> = (0..6).map(|at| (f.owns(at, 0), f.owns(at, 1))).collect();
        let (y, n) = (true, false);
        assert_eq!(owns, [(n, n), (y, n), (y, n), (n, n), (y, n), (n, y)]);
    }
}
