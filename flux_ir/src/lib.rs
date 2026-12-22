mod codegen;
pub mod flat;
mod graph_readers;
mod lower;
mod resolve;

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

pub use codegen::{Codegen, IrCodegen};
pub use flux_hir::WITH_FIELDS;
pub use graph_readers::graph_readers;
pub use lower::lower_to_ir;

/// A call of a host function is `Call { name: EXTERN_PREFIX + name }`, in
/// the body of the `extern fn` that declares it.
pub const EXTERN_PREFIX: &str = "\0extern:";
pub use resolve::resolve_locals;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NodeId(pub u32);

/// A byte offset in source file `source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLoc {
    pub source: u32,
    pub offset: u32,
}

/// Statements with where each starts. The locations sit apart because only a
/// runtime error reads them; a marker between statements cost loops 8%.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StmtBlock {
    pub stmts: Vec<IrStmt>,
    /// Parallel to `stmts`, or empty when not known.
    pub locs: Vec<SourceLoc>,
}

impl From<Vec<IrStmt>> for StmtBlock {
    fn from(stmts: Vec<IrStmt>) -> Self {
        Self {
            stmts,
            locs: Vec::new(),
        }
    }
}

impl std::ops::Deref for StmtBlock {
    type Target = Vec<IrStmt>;

    fn deref(&self) -> &Vec<IrStmt> {
        &self.stmts
    }
}

impl std::ops::DerefMut for StmtBlock {
    fn deref_mut(&mut self) -> &mut Vec<IrStmt> {
        &mut self.stmts
    }
}

/// Enough of each source file to turn a [`SourceLoc`] into a line and column.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SourceMap {
    /// Source id, path, and the byte offset of each line's start.
    pub files: Vec<(u32, String, Vec<u32>)>,
    /// Where each module-level binding is declared.
    pub bindings: BTreeMap<String, SourceLoc>,
}

impl SourceMap {
    pub fn add_file(&mut self, id: u32, path: &str, contents: &str) {
        let starts = std::iter::once(0)
            .chain(
                contents
                    .bytes()
                    .enumerate()
                    .filter(|(_, b)| *b == b'\n')
                    .map(|(i, _)| i as u32 + 1),
            )
            .collect();
        self.files.push((id, path.to_string(), starts));
    }

    /// Path, 1-based line, and 1-based byte column of `loc`.
    pub fn resolve(&self, loc: SourceLoc) -> Option<(&str, u32, u32)> {
        let (_, path, starts) = self.files.iter().find(|(id, ..)| *id == loc.source)?;
        let line = starts.partition_point(|&start| start <= loc.offset);
        let column = loc.offset - starts[line.checked_sub(1)?] + 1;
        Some((path, line as u32, column))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind {
    Source,
    Derived,
    /// Declared event (`event Click`).
    Event,
    /// Side-effect node (`watch` / `on` handler).
    Effect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandlerKind {
    Watch,
    On,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectTrigger {
    /// Runs when the named event is emitted.
    OnEvent(String),
    /// Runs when reactive bindings change (`watch` / `watch target`).
    Watch { target: Option<String> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectMeta {
    pub trigger: EffectTrigger,
    pub handler_index: usize,
    pub handler_kind: HandlerKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrNode {
    pub name: String,
    pub kind: NodeKind,
    pub deps: Vec<NodeId>,
    pub init: Option<IrValue>,
    pub code: Vec<Inst>,
    /// Present for [`NodeKind::Effect`] nodes.
    pub effect: Option<EffectMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IrValue {
    Int(i128),
    Float(f64),
    Bool(bool),
    String(String),
    Unit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Inst {
    Const(IrValue),
    /// A binding, function, or builtin by name. Locals are `LoadLocal` once
    /// [`resolve_locals`] has run.
    Load(String),
    /// A local's frame slot. An unbound slot (a `let` not yet run) reads
    /// `name` as a global instead, exactly like a name-based lookup.
    LoadLocal {
        slot: u32,
        name: String,
    },
    /// Moves a local out (it is unbound until reassigned). Only emitted for
    /// `x = push(x, v)` / `x = set(x, i, v)` when the other arguments do not
    /// read `x`, so the array is not shared and is updated in place.
    Take(String),
    /// `Take` of a local's frame slot; resolved like `LoadLocal`.
    TakeLocal {
        slot: u32,
        name: String,
    },
    /// Statements run in the current locals, pushing nothing: a match arm
    /// block with control flow. A `return`/`break`/`continue` inside leaves
    /// the expression and acts on the enclosing function or loop.
    Block(StmtBlock),
    /// `?`: replaces `Ok(v)`/`Some(v)` with `v`; on `Err`/`None` returns that
    /// value from the enclosing function.
    Try,
    /// `xs[i]`: pops the index, then the array; pushes the element, or fails
    /// with `IndexOutOfBounds` outside `0..len`.
    Index,
    Add,
    Sub,
    Mul,
    Div,
    /// Integer remainder (sign of the dividend) or IEEE float remainder.
    Rem,
    Neg,
    Not,
    /// Bit operations on integers (`flux_value::bitwise`, `bit_not`).
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    BitNot,
    CmpEq,
    CmpNe,
    CmpLt,
    CmpLe,
    CmpGt,
    CmpGe,
    ShortAnd(Vec<Inst>),
    ShortOr(Vec<Inst>),
    /// Lazy conditional: condition on stack; only the taken branch runs.
    LazyIf {
        then_branch: Vec<Inst>,
        else_branch: Vec<Inst>,
    },
    Select,
    MakeArray(usize),
    EnumTagEq(String),
    VariantTagEq(String),
    VariantPayloadGet {
        field: Option<String>,
    },
    /// Binds a pattern variable; `slot` is assigned by [`resolve_locals`].
    BindLocal {
        name: String,
        slot: u32,
    },
    /// Names are shared (`Arc<str>`): building a value copies pointers.
    MakeUserEnum {
        type_name: std::sync::Arc<str>,
        variant: std::sync::Arc<str>,
        has_payload: bool,
    },
    MakeUserStruct {
        type_name: std::sync::Arc<str>,
        fields: Vec<std::sync::Arc<str>>,
    },
    FieldGet(String),
    /// Pops `captures` values and pushes a closure over function `name`,
    /// which takes them after its own parameters.
    MakeClosure {
        name: String,
        captures: usize,
    },
    Call {
        name: String,
        argc: usize,
    },
    /// Calls a function value: pops `argc` arguments, then the function (its
    /// name, or a closure); pushes the result.
    CallValue {
        argc: usize,
    },
    /// Explicit cast to a named type (`x as Int32`).
    Cast {
        ty: String,
    },
    /// `a.n`: pops an instance and pushes the current value of its member
    /// (by the member's internal name), a reactive read of that instance.
    Member(String),
    /// Pops `argc` arguments and pushes a new instance of `templates[template]`.
    Construct {
        template: u32,
        argc: usize,
    },
    /// `xs = push(xs, v)` (or `set`) on a reactive source `source`: like
    /// `Call`, but when the first argument is still the array the source
    /// holds, the source lets go of it first, so the call changes it in
    /// place instead of copying it (the assignment then stores it back).
    CallOnSource {
        name: String,
        argc: usize,
        source: String,
    },
    /// `a.f(x)`: pops `argc` arguments, the first the instance, and calls
    /// the component's function `name` on that instance with the rest.
    CallMember {
        name: String,
        argc: usize,
    },
}

/// One step of an assigned place.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PlaceStep {
    /// `[index]` of an array or map.
    Index(Vec<Inst>),
    /// `.field` of a struct.
    Field(String),
}

impl PlaceStep {
    /// The index's code, if the step has one.
    pub fn code(&self) -> Option<&Vec<Inst>> {
        match self {
            PlaceStep::Index(code) => Some(code),
            PlaceStep::Field(_) => None,
        }
    }
}

/// The operator of a compound assignment (`+=` and the like).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlaceOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IrStmt {
    /// `slot` is the target's frame slot, or `None` for a reactive source
    /// (assigned by name); set by [`resolve_locals`].
    Assign {
        target: String,
        slot: Option<u32>,
        expr: Vec<Inst>,
    },
    /// `p.x = v`, `grid[i][j] = v`, `xs[i] += v`: a part of `target`, reached
    /// through `path`. The path's indices are evaluated once, in order, then
    /// `expr`; with `op`, the part becomes `part op value`. The value is
    /// updated in place when nothing else holds it. `slot` as for `Assign`.
    AssignPlace {
        target: String,
        slot: Option<u32>,
        path: Vec<PlaceStep>,
        op: Option<PlaceOp>,
        expr: Vec<Inst>,
    },
    /// `slot` is set by [`resolve_locals`].
    Let {
        name: String,
        slot: u32,
        expr: Vec<Inst>,
    },
    /// One code sequence per value the event carries.
    Emit {
        event: String,
        args: Vec<Vec<Inst>>,
    },
    /// `emit a.Inc(1)`: `args[0]` is the instance, the rest the values;
    /// `event` is the component's event, by internal name.
    EmitMember {
        event: String,
        args: Vec<Vec<Inst>>,
    },
    Expr {
        code: Vec<Inst>,
    },
    If {
        cond: Vec<Inst>,
        then_body: StmtBlock,
        else_body: Option<StmtBlock>,
    },
    While {
        cond: Vec<Inst>,
        body: StmtBlock,
    },
    /// `slot` (the loop variable's) is set by [`resolve_locals`].
    For {
        var: String,
        slot: u32,
        iter: Vec<Inst>,
        body: StmtBlock,
    },
    Return {
        expr: Option<Vec<Inst>>,
    },
    Break,
    Continue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledFunction {
    pub name: String,
    pub reactive: bool,
    /// An `act fn`: a call is one change to reactive state.
    #[serde(default)]
    pub act: bool,
    pub params: Vec<String>,
    pub body: StmtBlock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledWatch {
    pub target: Option<String>,
    /// `watch total(prev)`: the name of `prev`, the body's first local slot.
    #[serde(default)]
    pub prev: Option<String>,
    pub deps: Vec<String>,
    pub body: StmtBlock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledOnHandler {
    pub event: String,
    /// The names of the event's values; locals `0..n` of the body. Empty when
    /// the handler names none.
    pub params: Vec<String>,
    pub body: StmtBlock,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledProgram {
    /// Resolves [`SourceLoc`]s; no effect on execution.
    pub source_map: SourceMap,
    pub nodes: Vec<IrNode>,
    pub init_stmts: Vec<IrStmt>,
    pub functions: Vec<CompiledFunction>,
    pub watches: Vec<CompiledWatch>,
    pub on_handlers: Vec<CompiledOnHandler>,
    pub events: Vec<String>,
    /// User functions that share a name with a library function are kept
    /// under another name; this maps the name in the source to it, so that
    /// the host can still call `run` or `abs` by name.
    #[serde(default)]
    pub renamed_functions: HashMap<String, String>,
    /// Modules initialize one after another, dependencies first: each group
    /// runs its statements of `init_stmts`, then the first run of its
    /// watches. Empty: all statements, then all watches.
    #[serde(default)]
    pub init_groups: Vec<InitGroup>,
    /// `live fn` components. Their nodes, watches, handlers, and events are
    /// in the lists above, as templates: each instance gets copies.
    #[serde(default)]
    pub templates: Vec<CompiledTemplate>,
}

/// A `live fn` component.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompiledTemplate {
    /// The internal name of the component (and of its instances' type).
    pub name: String,
    /// Its parameters' members, in order: an instance starts with the
    /// constructor's arguments in them.
    pub params: Vec<String>,
    /// Its sources and derived values, by index into `nodes`.
    pub nodes: Vec<usize>,
    /// Its events, by name.
    pub events: Vec<String>,
    /// Its watches and `on` handlers, by index into `watches` and `on_handlers`.
    pub watches: Vec<usize>,
    pub on_handlers: Vec<usize>,
    /// What runs when an instance is made, after its parameters are set:
    /// its computed initial values, in dependency order.
    pub init_stmts: Vec<IrStmt>,
}

/// One module's part of initialization.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InitGroup {
    /// `init_stmts[..stmts_end]` have run when this group's watches run.
    pub stmts_end: usize,
    /// The indices into `watches` of this module's watches.
    pub watches: Vec<usize>,
    /// This module's derived values, computed once its statements have run.
    #[serde(default)]
    pub derived: Vec<NodeId>,
}

impl CompiledProgram {
    /// The name a user function called `name` in the source runs under.
    pub fn function_name<'a>(&'a self, name: &'a str) -> &'a str {
        self.renamed_functions
            .get(name)
            .map_or(name, String::as_str)
    }

    pub fn function_map(&self) -> HashMap<&str, &CompiledFunction> {
        self.functions
            .iter()
            .map(|f| (f.name.as_str(), f))
            .collect()
    }

    pub fn handlers_for<'a>(&'a self, event: &str) -> Vec<&'a CompiledOnHandler> {
        self.on_handlers
            .iter()
            .filter(|h| h.event == event)
            .collect()
    }

    pub fn event_node<'a>(&'a self, name: &str) -> Option<&'a IrNode> {
        self.nodes
            .iter()
            .find(|n| n.kind == NodeKind::Event && n.name == name)
    }

    pub fn effect_nodes(&self) -> impl Iterator<Item = &IrNode> {
        self.nodes.iter().filter(|n| n.kind == NodeKind::Effect)
    }
}
