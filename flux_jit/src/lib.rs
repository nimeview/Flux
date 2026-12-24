//! Cranelift JIT for Flux: [`native`] compiles the VM's bytecode to machine
//! code that works on the VM's own registers.

pub mod native;

/// What the JIT did so far in one run of a program.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JitStats {
    /// The code that is compiled: functions by name, and `on Event`, `watch`,
    /// and derived values by theirs. Only code that is hot gets here.
    pub compiled: Vec<String>,
    /// How often compiled code left the rest of a function to the VM.
    pub returns: u64,
}
