//! The scheduling unit.
//!
//! A Unix process is "code plus an address space" and it runs until it exits or
//! someone signals it. A Slider task carries a **budget** as well, and the
//! kernel debits it on every tick. When it hits zero the scheduler stops
//! selecting the task — that is the kill switch, and it is not a request the
//! task can decline.
//!
//! Only CPU ticks are metered here. Token and rupee budgets attach to the same
//! structure once `infer()` exists (M9); the enforcement point is identical.
//!
//! **Known accounting gap.** Ticks arriving while interrupts are disabled are
//! lost, so a task that spends its time inside `without_interrupts` — serial
//! output, say — is undercharged. Tasks are still ring 0 today and can mask
//! interrupts at will, which makes the budget defeatable in principle. M5 fixes
//! this by construction: ring 3 cannot touch the interrupt flag.

use crate::capability::CapSet;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// 64 KiB per task. Generous for now — there is no guard page yet, so an
/// overflow would silently corrupt whatever sits below it rather than fault.
const STACK_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ready,
    Running,
    /// Budget exhausted. Never scheduled again — the state itself is the kill.
    Exhausted,
    /// Ran to completion.
    Finished,
}

pub struct Task {
    pub id: usize,
    pub name: String,
    pub state: State,
    /// Where this task's registers live while it is not running. Read and
    /// written by the assembly in sched.rs.
    pub stack_pointer: u64,
    /// Owns the stack memory. Dropping the task frees it.
    _stack: Vec<u8>,
    pub budget_ticks: u64,
    pub used_ticks: u64,
    /// Everything this task may do. Empty means it can do nothing.
    pub caps: CapSet,
}

impl Task {
    /// Build a task ready to be switched to for the first time.
    ///
    /// The trick is that a brand-new task and a preempted one must look
    /// *identical* to the context switch. So the stack is pre-loaded with
    /// exactly what the switch expects to pop: six callee-saved registers and
    /// a return address. Returning into `entry` is indistinguishable from
    /// resuming a task that was interrupted there.
    pub fn new(
        id: usize,
        name: &str,
        entry: extern "C" fn() -> !,
        budget_ticks: u64,
        caps: CapSet,
    ) -> Task {
        let mut stack = vec![0u8; STACK_SIZE];

        let stack_pointer = unsafe {
            let bottom = stack.as_mut_ptr();
            let top = bottom.add(STACK_SIZE);

            // SysV wants RSP ≡ 8 (mod 16) on entry to a function. Two return
            // addresses sit above the six saved registers, so align to 16 and
            // the arithmetic works out by the time `entry` is reached.
            let top = (top as u64) & !0xF;
            let mut sp = top as *mut u64;

            // Pushed high-to-low; sched.rs pops them low-to-high.
            sp = sp.sub(1);
            sp.write(entry as usize as u64); // the trampoline's `ret` lands here
            sp = sp.sub(1);
            sp.write(crate::sched::task_entry_trampoline as *const () as usize as u64);
            for _ in 0..6 {
                sp = sp.sub(1);
                sp.write(0); // rbp, rbx, r12, r13, r14, r15
            }

            sp as u64
        };

        Task {
            id,
            name: String::from(name),
            state: State::Ready,
            stack_pointer,
            _stack: stack,
            budget_ticks,
            used_ticks: 0,
            caps,
        }
    }

    /// The already-running kernel context, adopted as a task so the scheduler
    /// has somewhere to switch *from* on the very first tick. Its stack pointer
    /// is filled in by the first context switch; it has no budget and is never
    /// killed, so there is always something runnable.
    pub fn bootstrap(id: usize, name: &str) -> Task {
        Task {
            id,
            name: String::from(name),
            state: State::Running,
            stack_pointer: 0,
            _stack: Vec::new(),
            budget_ticks: u64::MAX,
            used_ticks: 0,
            caps: CapSet::new(),
        }
    }

    pub fn is_runnable(&self) -> bool {
        matches!(self.state, State::Ready | State::Running)
    }

    /// Charge one tick. Returns true if this exhausted the budget.
    pub fn charge_tick(&mut self) -> bool {
        self.used_ticks += 1;
        if self.used_ticks >= self.budget_ticks {
            self.state = State::Exhausted;
            true
        } else {
            false
        }
    }

}
