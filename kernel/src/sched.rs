//! Preemptive round-robin scheduler with budget enforcement.
//!
//! Textbook round-robin asks "who is next in the queue?". This one asks
//! "who is next **and still has budget**?" — a task whose budget is spent is
//! not at the back of the queue, it is out of the set entirely.
//!
//! That is the difference between a kill switch and a polite request. Nothing
//! in a task's control affects the answer: the decision happens inside a timer
//! interrupt the task cannot mask, using a counter it cannot reach.

use crate::capability::CapSet;
use crate::serial_println;
use crate::task::{State, Task};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use spin::Mutex;

/// Render a capability set for the spawn log. What an agent was granted is
/// only meaningful if it is stated at the moment of granting.
fn describe(caps: &CapSet) -> String {
    if caps.is_empty() {
        return String::from("none");
    }
    let mut out = String::new();
    for (i, cap) in caps.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{cap}");
    }
    out
}

/// A task as the board sees it.
pub struct TaskView {
    pub name: String,
    pub state: State,
    pub used_ticks: u64,
    pub budget_ticks: u64,
    /// Rendered rather than borrowed, so the board never holds the scheduler
    /// lock while drawing.
    pub caps: String,
}

pub static SCHEDULER: Mutex<Scheduler> = Mutex::new(Scheduler::new());

pub struct Scheduler {
    tasks: Vec<Task>,
    current: usize,
    started: bool,
    pub ticks: u64,
}

/// What `tick` decided. Raw pointers because the switch happens *after* the
/// scheduler lock is dropped — holding a lock across a context switch would
/// deadlock the moment the other task tried to take it.
pub struct Switch {
    pub save_to: *mut u64,
    pub load_from: u64,
}

impl Scheduler {
    pub const fn new() -> Scheduler {
        Scheduler {
            tasks: Vec::new(),
            current: 0,
            started: false,
            ticks: 0,
        }
    }

    /// Adopt the running kernel context as task 0. Must be called before any
    /// other task is added, so index 0 is always the idle task.
    pub fn bootstrap(&mut self, name: &str) {
        self.bootstrap_with_caps(name, CapSet::new());
    }

    /// Bootstrap with capabilities. The ring 3 demo runs before the scheduler
    /// starts, but the syscall layer still resolves caps through the current
    /// task, so it needs to be one.
    pub fn bootstrap_with_caps(&mut self, name: &str, caps: CapSet) {
        if self.tasks.is_empty() {
            self.tasks.push(Task::bootstrap(0, name));
        }
        self.tasks[0].caps = caps;
        self.current = 0;
    }

    pub fn spawn(
        &mut self,
        name: &str,
        entry: extern "C" fn() -> !,
        budget_ticks: u64,
        caps: CapSet,
    ) -> usize {
        let id = self.tasks.len();
        serial_println!(
            "[sched] spawn {:<13} budget {} ticks, caps: {}",
            name,
            budget_ticks,
            describe(&caps)
        );
        self.tasks
            .push(Task::new(id, name, entry, budget_ticks, caps));
        id
    }

    /// The task currently on the CPU. `None` before the scheduler starts.
    pub fn current_task(&self) -> Option<&Task> {
        self.tasks.get(self.current)
    }

    pub fn start(&mut self) {
        self.started = true;
    }

    /// One timer tick: charge the running task, then decide who runs next.
    pub fn tick(&mut self) -> Option<Switch> {
        if !self.started {
            return None;
        }
        self.ticks += 1;

        // Task 0 is the idle task and is not metered — it exists precisely so
        // there is always somewhere to go once everything else is spent.
        let mut exhausted = None;
        if self.current != 0 {
            let task = &mut self.tasks[self.current];
            if task.charge_tick() {
                exhausted = Some((task.id, task.used_ticks));
            }
        }

        // Reported here rather than in the task, so the message comes from the
        // component that actually did the killing.
        if let Some((id, used)) = exhausted {
            serial_println!(
                "[sched] KILLED {} — budget exhausted after {} ticks",
                self.tasks[id].name,
                used
            );
        }

        let next = self.next_runnable();
        if next == self.current {
            return None;
        }

        if self.tasks[self.current].state == State::Running {
            self.tasks[self.current].state = State::Ready;
        }
        self.tasks[next].state = State::Running;

        let save_to = &mut self.tasks[self.current].stack_pointer as *mut u64;
        let load_from = self.tasks[next].stack_pointer;
        self.current = next;

        Some(Switch { save_to, load_from })
    }

    /// Round robin: scan forward from the current task, wrapping. Falls back to
    /// task 0, which is always runnable.
    fn next_runnable(&self) -> usize {
        let n = self.tasks.len();
        for offset in 1..=n {
            let candidate = (self.current + offset) % n;
            if self.tasks[candidate].is_runnable() {
                return candidate;
            }
        }
        0
    }

    /// Mark the running task finished and hand the CPU on at the next tick.
    pub fn finish_current(&mut self) {
        if self.current != 0 {
            self.tasks[self.current].state = State::Finished;
        }
    }

    pub fn report(&self) {
        serial_println!("");
        serial_println!("[sched] {} ticks elapsed", self.ticks);
        for task in &self.tasks {
            if task.id == 0 {
                serial_println!("        {:<14} idle", task.name);
            } else {
                serial_println!(
                    "        {:<14} {:?}  {}/{} ticks",
                    task.name,
                    task.state,
                    task.used_ticks,
                    task.budget_ticks
                );
            }
        }
    }

    pub fn all_done(&self) -> bool {
        self.tasks.iter().skip(1).all(|t| !t.is_runnable())
    }

    /// Copy out what the board needs, so the renderer never holds this lock
    /// while drawing. Skips task 0 — the idle task is not an agent.
    pub fn snapshot(&self) -> Vec<TaskView> {
        self.tasks
            .iter()
            .skip(1)
            .map(|t| TaskView {
                name: t.name.clone(),
                state: t.state,
                used_ticks: t.used_ticks,
                budget_ticks: t.budget_ticks,
                caps: describe(&t.caps),
            })
            .collect()
    }
}

/// Called from the timer interrupt once the lock is released.
///
/// # Safety
/// `switch` must come from `Scheduler::tick`, so the pointers refer to live
/// tasks and `load_from` is a stack prepared by `Task::new` or saved here.
pub unsafe fn perform(switch: Switch) {
    unsafe { context_switch(switch.save_to, switch.load_from) }
}

/// First instructions a brand-new task ever executes.
///
/// A task that was preempted earlier resumes with an `iretq` still pending,
/// which restores the interrupt flag for it. A task being entered for the very
/// first time has no such frame — it arrives straight out of `ret`, with
/// interrupts still disabled by the gate that got us into the timer handler.
/// It would then run forever without another tick: unpreemptable, and beyond
/// the reach of its own budget.
///
/// `Task::new` leaves the real entry point just above this on the stack, so the
/// `ret` below falls through into it.
#[unsafe(naked)]
pub(crate) unsafe extern "C" fn task_entry_trampoline() {
    core::arch::naked_asm!(
        "sti", // re-arm preemption before any task code runs
        "ret", // ... then continue into the entry point
    )
}

/// Swap stacks.
///
/// The interrupt handler already saved the caller-saved registers, so only the
/// callee-saved six need pushing. After `mov rsp, rsi` every subsequent pop
/// reads the *other* task's stack — the function is entered by one task and
/// returned from by another.
#[unsafe(naked)]
unsafe extern "C" fn context_switch(save_to: *mut u64, load_from: u64) {
    core::arch::naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov [rdi], rsp", // stash the outgoing task's stack pointer
        "mov rsp, rsi",   // ... and adopt the incoming one
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}
