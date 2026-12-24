mod error;
mod exec;
mod graph;
mod vm;

pub use error::{ExecutorError, RuntimeError};
pub use exec::{EventSender, Executor, Host, HostFn};
pub use flux_ir::{EffectMeta, EffectTrigger, HandlerKind};
#[cfg(feature = "jit")]
pub use flux_jit::JitStats;
pub use flux_value::ArithError;
pub use graph::{NodeId, NodeKind, ReactiveGraph, RuntimeValue};
pub use vm::validate_program;

/// Which execution engine the `Executor` uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionMode {
    /// The bytecode VM (default, always available).
    #[default]
    Vm,
    /// The VM, which compiles the code that turns out hot to machine code
    /// (without the `jit` feature, just the VM).
    Jit,
}
