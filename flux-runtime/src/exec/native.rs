//! The VM's side of compiled bytecode (`flux_jit::native`): starting it, and
//! what it asks of the VM. Without the `jit` feature nothing is compiled.

use super::Executor;
use crate::graph::RuntimeValue;

/// The functions of a program that are compiled.
#[derive(Default)]
pub(super) struct Compiled {
    #[cfg(feature = "jit")]
    native: Option<std::rc::Rc<flux_jit::native::Native>>,
    /// See `flux_jit::native::fail_every`: checks left until one fails.
    #[cfg(feature = "jit")]
    countdown: u64,
}

impl Compiled {
    /// Whether the VM calls `function` as compiled code.
    #[inline]
    pub(super) fn takes(&self, function: usize) -> bool {
        #[cfg(feature = "jit")]
        return self
            .native
            .as_ref()
            .is_some_and(|n| n.worth_entering(function) && n.takes(function));
        #[cfg(not(feature = "jit"))]
        {
            let _ = function;
            false
        }
    }
}

#[cfg(not(feature = "jit"))]
impl Compiled {
    pub(super) fn new(_: &flux_ir::flat::FlatProgram, _: &[bool]) -> Self {
        Self {}
    }

    pub(super) fn has(&self, _: usize) -> bool {
        false
    }
}

#[cfg(not(feature = "jit"))]
impl Executor {
    /// Never called: nothing is compiled.
    pub(super) fn run_compiled(
        &mut self,
        _: &mut Vec<RuntimeValue>,
        _: usize,
        _: usize,
    ) -> Option<RuntimeValue> {
        None
    }
}

#[cfg(feature = "jit")]
mod with_jit {
    use super::{Compiled, Executor, RuntimeValue};
    use flux_ir::flat::FlatProgram;
    use flux_jit::native::{self, Context, Host, DONE, DONE_ON_VM, FAILED};
    use std::ptr::addr_of_mut;
    use std::rc::Rc;

    /// Registers kept free after a compiled function's own, for its calls.
    const SPARE: usize = 1024;
    /// Native stack that compiled code leaves for what it calls.
    const RESERVE: usize = 256 * 1024;
    /// How much more it gets when less than twice that is left.
    const MORE: usize = 4 * 1024 * 1024;

    impl Compiled {
        /// Compiles the functions `wanted` names, where that helps.
        pub(in crate::exec) fn new(program: &FlatProgram, wanted: &[bool]) -> Self {
            let host = Host {
                step,
                finish,
                call,
                trace,
            };
            let native = native::compile(program, wanted, &host).map(Rc::new);
            Self {
                countdown: native.as_ref().map_or(0, |n| n.fail_every),
                native,
            }
        }

        /// Whether compiled code goes on calling `function`.
        fn keeps(&self, function: usize) -> bool {
            self.native.as_ref().is_some_and(|n| n.takes(function))
        }

        pub(in crate::exec) fn has(&self, function: usize) -> bool {
            (self.native.as_ref()).is_some_and(|n| n.compiled(function))
        }

        /// How often compiled code went back to the VM.
        pub(in crate::exec) fn returns(&self) -> u64 {
            self.native.as_ref().map_or(0, |n| n.returns())
        }

        fn returned(&self, function: usize) {
            if let Some(native) = &self.native {
                native.returned(function);
            }
        }

        /// What `countdown` becomes once `left` checks are left.
        fn restarted(&self, left: u64) -> u64 {
            match (left, &self.native) {
                (0, Some(native)) => native.fail_every,
                _ => left,
            }
        }
    }

    impl Executor {
        /// Runs compiled function `index` on the registers from `at` on,
        /// which its arguments are in; `None` after a runtime error. `regs`
        /// may grow, and then moves.
        #[inline(never)]
        pub(in crate::exec) fn run_compiled(
            &mut self,
            regs: &mut Vec<RuntimeValue>,
            at: usize,
            index: usize,
        ) -> Option<RuntimeValue> {
            let need = at + self.flat.regs(index) + SPARE;
            if regs.len() < need {
                regs.resize(need + SPARE, RuntimeValue::Unit);
            }
            stacker::maybe_grow(2 * RESERVE, MORE, || self.enter(&mut regs[at..], index))
        }

        fn enter(&mut self, frame: &mut [RuntimeValue], index: usize) -> Option<RuntimeValue> {
            // Runs may nest, and must not be affected by what they do.
            let native = Rc::clone(self.compiled.native.as_ref()?);
            let registers = frame.as_mut_ptr_range();
            let here = 0u8;
            let left = stacker::remaining_stack().unwrap_or(0);
            let countdown = self.compiled.countdown;
            let host: *mut Self = self;
            let mut context = Context {
                host: host.cast(),
                // SAFETY: `host` was just made from a reference.
                depth: unsafe { addr_of_mut!((*host).call_depth) },
                end: registers.end,
                stack_limit: (std::ptr::from_ref(&here) as usize)
                    .saturating_sub(left.saturating_sub(RESERVE)),
                countdown,
            };
            // SAFETY: `run_compiled` made room for the function's registers.
            // Registers that hold no local or temporary in use own nothing,
            // as everywhere in the VM. `self` is used only through `context`
            // until this returns.
            let status = unsafe { native.enter(index, &mut context, registers.start) };
            self.compiled.countdown = self.compiled.restarted(context.countdown);
            match status {
                DONE => Some(std::mem::replace(&mut frame[0], RuntimeValue::Unit)),
                FAILED => None,
                next => {
                    self.compiled.returned(index);
                    self.go_on(frame, index, next as usize)
                }
            }
        }

        /// The VM finishes a compiled function from instruction `next` on.
        fn go_on(
            &mut self,
            frame: &mut [RuntimeValue],
            index: usize,
            next: usize,
        ) -> Option<RuntimeValue> {
            let mut stack = self.flat_stacks.pop().unwrap_or_default();
            let n = self.flat.regs(index);
            stack.swap(&mut frame[..n]);
            let value = self.run_loop::<false>(&mut stack, index, next, &[], &[]);
            self.keep_flat_stack(stack);
            self.trap.is_none().then_some(value)
        }

        /// The VM does one instruction of a compiled function: the next one,
        /// or `None` after a runtime error.
        fn step(&mut self, frame: &mut [RuntimeValue], index: usize, at: usize) -> Option<usize> {
            let mut stack = self.flat_stacks.pop().unwrap_or_default();
            stack.swap(frame);
            self.run_loop::<true>(&mut stack, index, at, &[], &[]);
            let failed = self.trap.is_some();
            let next = stack.next;
            if !failed {
                stack.swap(frame);
            }
            self.keep_flat_stack(stack);
            (!failed).then_some(next)
        }

        /// Calls compiled function `index` on registers of its own.
        fn call_apart(&mut self, args: &mut [RuntimeValue], index: usize) -> Option<RuntimeValue> {
            let mut stack = self.flat_stacks.pop().unwrap_or_default();
            stack.swap(args);
            let value = self.run_compiled(&mut stack.regs, 0, index);
            if value.is_none() {
                stack.regs.clear();
            }
            self.keep_flat_stack(stack);
            value
        }
    }

    /// The executor and the first `n` registers of a frame.
    ///
    /// # Safety
    /// For the functions below, which compiled code calls with the context
    /// [`Executor::enter`] made and a frame whose registers all exist. It
    /// touches neither until they return.
    unsafe fn parts<'a>(
        context: *mut Context,
        frame: *mut RuntimeValue,
        n: impl FnOnce(&Executor) -> usize,
    ) -> (&'a mut Executor, &'a mut [RuntimeValue]) {
        let this = &mut *(*context).host.cast::<Executor>();
        let n = n(this);
        (this, std::slice::from_raw_parts_mut(frame, n))
    }

    extern "C" fn step(context: *mut Context, frame: *mut RuntimeValue, f: i64, at: i64) -> i64 {
        let f = f as usize;
        // SAFETY: see `parts`.
        let (this, frame) = unsafe { parts(context, frame, |e| e.flat.regs(f)) };
        match this.step(frame, f, at as usize) {
            Some(next) => next as i64,
            None => FAILED,
        }
    }

    extern "C" fn finish(context: *mut Context, frame: *mut RuntimeValue, f: i64, at: i64) -> i64 {
        let f = f as usize;
        // SAFETY: see `parts`.
        let (this, frame) = unsafe { parts(context, frame, |e| e.flat.regs(f)) };
        this.compiled.returned(f);
        // SAFETY: as above; nothing else refers to the context.
        unsafe { (*context).countdown = this.compiled.restarted((*context).countdown) };
        // The caller has counted the call as over.
        this.call_depth += 1;
        let value = this.go_on(frame, f, at as usize);
        this.call_depth -= 1;
        match value {
            Some(value) => {
                frame[0] = value;
                if this.compiled.keeps(f) {
                    DONE
                } else {
                    DONE_ON_VM
                }
            }
            None => FAILED,
        }
    }

    extern "C" fn call(context: *mut Context, frame: *mut RuntimeValue, f: i64) -> i64 {
        let f = f as usize;
        // SAFETY: see `parts`. A result needs a register too, and the caller
        // has one there even for a function without parameters.
        let (this, frame) = unsafe { parts(context, frame, |e| e.flat.params(f).max(1)) };
        let args = this.flat.params(f);
        match this.call_apart(&mut frame[..args], f) {
            Some(value) => {
                frame[0] = value;
                DONE
            }
            None => FAILED,
        }
    }

    extern "C" fn trace(context: *mut Context, f: i64, at: i64) {
        // SAFETY: see `parts`; no registers are used.
        let this = unsafe { &mut *(*context).host.cast::<Executor>() };
        this.name_frame(f as usize, at as usize);
    }
}
