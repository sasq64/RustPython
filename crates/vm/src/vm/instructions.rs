//! A count of the bytecode instructions a thread has executed, and a hook
//! called every `interval` of them.
//!
//! The bytecode loop pays a decrement and a test for zero per instruction; the
//! hook runs out of line. An error the hook returns is raised at the
//! instruction being executed, like an exception from a signal handler, so a
//! hook can stop a runaway loop (also on wasm, which has no signals).

use super::VirtualMachine;
use crate::PyResult;
use alloc::rc::Rc;
use core::cell::{Cell, RefCell};

/// Called every `interval` instructions by [`VirtualMachine::set_instruction_hook`].
pub type InstructionHook = Rc<dyn Fn(&VirtualMachine) -> PyResult<()>>;

/// Counts down to the next check, so the bytecode loop pays one decrement
/// and a test for zero per instruction. The total is `base + (window -
/// left)`.
pub(crate) struct InstructionCounter {
    /// Instructions left until the hook runs (with no hook, the window is
    /// so long that it never ends).
    left: Cell<u64>,
    /// The length of the current window, and the count where it began.
    window: Cell<u64>,
    base: Cell<u64>,
    interval: Cell<u64>,
    hook: RefCell<Option<InstructionHook>>,
}

impl Default for InstructionCounter {
    fn default() -> Self {
        Self {
            left: Cell::new(u64::MAX),
            window: Cell::new(u64::MAX),
            base: Cell::new(0),
            interval: Cell::new(0),
            hook: RefCell::new(None),
        }
    }
}

impl InstructionCounter {
    /// Counts one instruction; returns whether the hook is due.
    #[inline(always)]
    pub(crate) fn tick(&self) -> bool {
        let left = self.left.get() - 1;
        self.left.set(left);
        left == 0
    }

    fn count(&self) -> u64 {
        self.base.get() + (self.window.get() - self.left.get())
    }

    /// Starts a new window at `count`: until the next check, or endless.
    fn arm(&self, count: u64) {
        let window = if self.hook.borrow().is_some() {
            self.interval.get()
        } else {
            u64::MAX
        };
        self.base.set(count);
        self.window.set(window);
        self.left.set(window);
    }
}

impl VirtualMachine {
    /// The number of bytecode instructions this thread has executed since it
    /// started or since [`reset_instruction_count`](Self::reset_instruction_count).
    pub fn instruction_count(&self) -> u64 {
        self.instructions.count()
    }

    /// Sets the instruction count back to 0.
    pub fn reset_instruction_count(&self) {
        self.instructions.arm(0);
    }

    /// Calls `hook` every `interval` instructions (at least 1). An error it
    /// returns is raised at the instruction being executed. Replaces any
    /// earlier hook.
    pub fn set_instruction_hook(
        &self,
        interval: u64,
        hook: impl Fn(&Self) -> PyResult<()> + 'static,
    ) {
        let counter = &self.instructions;
        counter.interval.set(interval.max(1));
        *counter.hook.borrow_mut() = Some(Rc::new(hook));
        counter.arm(counter.count());
    }

    pub fn clear_instruction_hook(&self) {
        let counter = &self.instructions;
        *counter.hook.borrow_mut() = None;
        counter.arm(counter.count());
    }

    /// Runs the hook (the bytecode loop calls this when it is due).
    #[cold]
    #[inline(never)]
    pub(crate) fn run_instruction_hook(&self) -> PyResult<()> {
        let counter = &self.instructions;
        counter.arm(counter.count());
        // Cloned out, so that the hook may replace or clear itself.
        let hook = counter.hook.borrow().clone();
        match hook {
            Some(hook) => hook(self),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{AsObject, Interpreter, PyResult, compiler::Mode};
    use core::cell::Cell;
    use std::rc::Rc;

    fn run(vm: &crate::VirtualMachine, source: &str) -> PyResult {
        let code = vm
            .compile(source, Mode::Exec, "<test>")
            .map_err(|err| err.into_pyexception(vm, Some(source)))?;
        vm.run_code_obj(code, vm.new_scope_with_builtins())
    }

    const LOOP: &str = "s = 0\nfor i in range(1000):\n    s += i * i\n";

    #[test]
    fn counts_and_resets() {
        Interpreter::builder(Default::default())
            .build()
            .enter(|vm| {
                vm.reset_instruction_count();
                run(vm, LOOP).unwrap();
                let n = vm.instruction_count();
                assert!((7000..20000).contains(&n), "{n} instructions");
                vm.reset_instruction_count();
                assert_eq!(vm.instruction_count(), 0);
                run(vm, LOOP).unwrap();
                assert_eq!(vm.instruction_count(), n, "the same code counts the same");
            });
    }

    #[test]
    fn hook_runs_every_interval() {
        Interpreter::builder(Default::default())
            .build()
            .enter(|vm| {
                let calls = Rc::new(Cell::new(0u64));
                let c = calls.clone();
                vm.reset_instruction_count();
                vm.set_instruction_hook(100, move |_| {
                    c.set(c.get() + 1);
                    Ok(())
                });
                run(vm, LOOP).unwrap();
                assert_eq!(calls.get(), vm.instruction_count() / 100);
                vm.clear_instruction_hook();
                let before = calls.get();
                run(vm, LOOP).unwrap();
                assert_eq!(calls.get(), before);
            });
    }

    #[test]
    fn hook_error_ends_an_endless_loop() {
        Interpreter::builder(Default::default()).build().enter(|vm| {
            vm.set_instruction_hook(1000, |vm| {
                if vm.instruction_count() > 100_000 {
                    Err(vm.new_exception_empty(vm.ctx.exceptions.keyboard_interrupt.to_owned()))
                } else {
                    Ok(())
                }
            });
            // Catching the first interrupt does not help: the hook raises again.
            let source = "try:\n    while True: pass\nexcept KeyboardInterrupt:\n    pass\nwhile True: pass\n";
            let err = run(vm, source).unwrap_err();
            assert!(err.fast_isinstance(vm.ctx.exceptions.keyboard_interrupt));
            assert!(err.__traceback__().is_some());
        });
    }
}
