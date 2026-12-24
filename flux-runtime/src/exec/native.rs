//! The VM's side of compiled bytecode (`flux_jit::native`): starting it, and
//! what it asks of the VM. Without the `jit` feature nothing is compiled.

use super::Executor;
use crate::graph::RuntimeValue;

/// What came of trying to go on with a loop in compiled code.
#[cfg_attr(not(feature = "jit"), allow(dead_code))]
pub(super) enum Went {
    /// The VM goes on from this instruction.
    On(usize),
    /// The function returned this.
    Done(RuntimeValue),
    /// A runtime error, which names the function already.
    Failed,
}

/// The functions of a program that are compiled.
#[derive(Default)]
pub(super) struct Compiled {
    #[cfg(feature = "jit")]
    native: Option<std::rc::Rc<flux_jit::native::Native>>,
    /// See `flux_jit::native::fail_every`: checks left until one fails.
    #[cfg(feature = "jit")]
    countdown: u64,
    /// After how many turns of loops [`Executor::hot_loop`] is tried; `None`
    /// if nothing can be compiled.
    turns: Option<u32>,
}

impl Compiled {
    #[inline]
    pub(super) fn turns(&self) -> Option<u32> {
        self.turns
    }

    /// Whether `function` is compiled and does not return too often.
    #[inline]
    pub(super) fn ready(&self, function: usize) -> bool {
        #[cfg(feature = "jit")]
        return self.native.as_ref().is_some_and(|n| n.takes(function));
        #[cfg(not(feature = "jit"))]
        {
            let _ = function;
            false
        }
    }

    /// Counts a call of `function`, which is [`Self::may_take`]: whether it
    /// runs as compiled code.
    #[inline]
    pub(super) fn calls(&self, function: usize) -> bool {
        #[cfg(feature = "jit")]
        return self.native.as_ref().is_some_and(|n| n.calls(function));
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
        Self::default()
    }

    pub(super) fn has(&self, _: usize) -> bool {
        false
    }

    pub(super) fn may_take(&self, _: usize) -> bool {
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

    pub(super) fn hot_loop(
        &mut self,
        _: &mut Vec<RuntimeValue>,
        _: usize,
        _: usize,
        at: usize,
    ) -> Went {
        Went::On(at)
    }
}

#[cfg(feature = "jit")]
mod with_jit {
    use super::{Compiled, Executor, RuntimeValue, Went};
    use crate::exec::flat::{is_plain, COUNTING, SINGLE};
    use flux_ir::flat::FlatProgram;
    use flux_jit::native::{Context, Host, Native, DONE, DONE_ON_VM, FAILED};
    use std::ptr::addr_of_mut;
    use std::rc::Rc;

    /// Registers kept free after a compiled function's own, for its calls.
    const SPARE: usize = 1024;
    /// Native stack that compiled code leaves for what it calls.
    const RESERVE: usize = 256 * 1024;
    /// How much more it gets when less than twice that is left.
    const MORE: usize = 4 * 1024 * 1024;

    impl Compiled {
        /// Finds which of the functions `wanted` names gain from being
        /// compiled, which happens once they are hot.
        pub(in crate::exec) fn new(program: &FlatProgram, wanted: &[bool]) -> Self {
            let host = Host {
                step,
                finish,
                call,
                trace,
            };
            let native = Native::new(program, wanted, host).map(Rc::new);
            Self {
                countdown: native.as_ref().map_or(0, |n| n.fail_every),
                turns: native.as_ref().map(|n| n.hot_after),
                native,
            }
        }

        pub(in crate::exec) fn has(&self, function: usize) -> bool {
            (self.native.as_ref()).is_some_and(|n| n.chosen(function))
        }

        /// Whether the VM may call `function` as compiled code.
        pub(in crate::exec) fn may_take(&self, function: usize) -> bool {
            (self.native.as_ref()).is_some_and(|n| n.worth_entering(function))
        }

        pub(in crate::exec) fn compiled(&self, function: usize) -> bool {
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
            let native = Rc::clone(self.compiled.native.as_ref()?);
            match self.enter(&native, regs, at, index, 0) {
                Went::Done(value) => Some(value),
                Went::Failed => None,
                // Each such call in a chain of them takes native stack.
                Went::On(next) => {
                    stacker::maybe_grow(RESERVE, MORE, || self.go_on(&mut regs[at..], index, next))
                }
            }
        }

        /// The VM has been in a loop of function `index` for long, with its
        /// registers from `at` on, and is about to do instruction `next`:
        /// goes on in compiled code if possible.
        #[cold]
        #[inline(never)]
        pub(in crate::exec) fn hot_loop(
            &mut self,
            regs: &mut Vec<RuntimeValue>,
            at: usize,
            index: usize,
            next: usize,
        ) -> Went {
            let Some(native) = self.compiled.native.as_ref().map(Rc::clone) else {
                return Went::On(next);
            };
            // Compiled code would overwrite those without releasing them.
            let frame = &regs[at..];
            if !native.takes_loop(index, next)
                || !native.free(index, next).all(|r| is_plain(&frame[r]))
            {
                return Went::On(next);
            }
            self.enter(&native, regs, at, index, next)
        }

        /// Runs compiled function `index` from instruction `start` on.
        fn enter(
            &mut self,
            native: &Native,
            regs: &mut Vec<RuntimeValue>,
            at: usize,
            index: usize,
            start: usize,
        ) -> Went {
            let need = at + self.flat.regs(index) + SPARE;
            if regs.len() < need {
                regs.resize(need + SPARE, RuntimeValue::Unit);
            }
            let frame = &mut regs[at..];
            stacker::maybe_grow(2 * RESERVE, MORE, || {
                self.enter_here(native, frame, index, start)
            })
        }

        fn enter_here(
            &mut self,
            native: &Native,
            frame: &mut [RuntimeValue],
            index: usize,
            start: usize,
        ) -> Went {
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
            // SAFETY: `enter` made room for the function's registers.
            // Registers that hold no local or temporary in use own nothing,
            // as everywhere in the VM. `self` is used only through `context`
            // until this returns.
            let status = unsafe { native.enter(index, start, &mut context, registers.start) };
            self.compiled.countdown = self.compiled.restarted(context.countdown);
            match status {
                DONE => Went::Done(std::mem::replace(&mut frame[0], RuntimeValue::Unit)),
                FAILED => Went::Failed,
                next => {
                    self.compiled.returned(index);
                    Went::On(next as usize)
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
            let value = self.run_loop::<COUNTING>(&mut stack, index, next, &[], &[]);
            self.keep_flat_stack(stack);
            self.trap.is_none().then_some(value)
        }

        /// The VM does one instruction of a compiled function: the next one,
        /// or `None` after a runtime error.
        fn step(&mut self, frame: &mut [RuntimeValue], index: usize, at: usize) -> Option<usize> {
            let mut stack = self.flat_stacks.pop().unwrap_or_default();
            stack.swap(frame);
            self.run_loop::<SINGLE>(&mut stack, index, at, &[], &[]);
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
                if this.compiled.ready(f) {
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
