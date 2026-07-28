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
use crate::memory::AddressSpace;
use crate::serial_println;
use crate::task::{State, Task};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use spin::Mutex;
use x86_64::structures::paging::PhysFrame;
use x86_64::VirtAddr;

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
}

pub static SCHEDULER: Mutex<Scheduler> = Mutex::new(Scheduler::new());

pub struct Scheduler {
    tasks: Vec<Task>,
    current: usize,
    started: bool,
}

/// What `tick` decided. Raw pointers because the switch happens *after* the
/// scheduler lock is dropped — holding a lock across a context switch would
/// deadlock the moment the other task tried to take it.
pub struct Switch {
    pub save_to: *mut u64,
    pub load_from: u64,
    /// Page table to install. `None` keeps the current one — kernel tasks all
    /// share the address space they booted in.
    pub address_space: Option<PhysFrame>,
    pub kernel_stack: VirtAddr,
}

impl Scheduler {
    pub const fn new() -> Scheduler {
        Scheduler {
            tasks: Vec::new(),
            current: 0,
            started: false,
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

    /// Add a ring 3 agent.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_user(
        &mut self,
        name: &str,
        address_space: AddressSpace,
        entry: VirtAddr,
        user_stack: VirtAddr,
        arg: u64,
        budget_ticks: u64,
        caps: CapSet,
    ) -> usize {
        let id = self.tasks.len();
        serial_println!(
            "[sched] spawn {:<13} ring 3, budget {} ticks, caps: {}",
            name,
            budget_ticks,
            describe(&caps)
        );
        // Give it an address on the bus. Without this it could send but never
        // be sent to.
        crate::intent::BUS.lock().register(name);

        self.tasks.push(Task::user(
            id,
            name,
            address_space,
            entry,
            user_stack,
            arg,
            budget_ticks,
            caps,
        ));
        id
    }

    /// The task currently on the CPU. `None` before the scheduler starts.
    pub fn current_task(&self) -> Option<&Task> {
        self.tasks.get(self.current)
    }

    /// Restore a checkpointed agent by name: its budget counters carry over
    /// from before the reboot, and the app half waits for its next restore
    /// call. This is what makes a resumed agent *continue* rather than restart
    /// — its identity and spend survive the machine going down.
    pub fn restore_into(&mut self, name: &str, used_ticks: u64, used_tokens: u64, blob: Vec<u8>) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.name == name) {
            task.used_ticks = used_ticks;
            task.used_tokens = used_tokens;
            task.restored_blob = Some(blob);
        }
    }

    /// The running task's spend, for bundling into a checkpoint.
    pub fn current_budget_used(&self) -> Option<(u64, u64)> {
        self.current_task().map(|t| (t.used_ticks, t.used_tokens))
    }

    /// Hand the running task its restored app blob, once. Taken rather than
    /// cloned so a second restore call correctly sees nothing.
    pub fn take_restored_blob(&mut self) -> Option<Vec<u8>> {
        self.tasks.get_mut(self.current)?.restored_blob.take()
    }

    /// Mark the running task as parked on the host bridge. See
    /// `Task::charge_tick` for what this suspends and why.
    pub fn set_host_wait(&mut self, waiting: bool) {
        if let Some(task) = self.tasks.get_mut(self.current) {
            task.waiting_on_host = waiting;
        }
    }

    pub fn used_tokens_of(&self, name: &str) -> Option<u64> {
        self.tasks.iter().find(|t| t.name == name).map(|t| t.used_tokens)
    }

    /// Record inference-token spend, marking the task exhausted if it ran over.
    /// The same kill the tick budget uses: an agent that thinks too much stops
    /// exactly as one that runs too long does.
    pub fn charge_tokens_of(&mut self, name: &str, tokens: u64) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.name == name) {
            task.used_tokens = task.used_tokens.saturating_add(tokens);
        }
    }

    pub fn start(&mut self) {
        self.started = true;
    }

    /// One timer tick: charge the running task, then decide who runs next.
    pub fn tick(&mut self) -> Option<Switch> {
        if !self.started {
            return None;
        }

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
        let address_space = self.tasks[next].address_space.as_ref().map(|a| a.frame());
        let kernel_stack = self.tasks[next].kernel_stack_top;
        self.current = next;

        Some(Switch {
            save_to,
            load_from,
            address_space,
            kernel_stack,
        })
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

    /// Park the running task until an intent arrives for it.
    pub fn block_current(&mut self) {
        if self.current != 0 {
            self.tasks[self.current].state = State::Blocked;
        }
    }

    /// Wake an agent waiting on its inbox. Silent no-op if it was not waiting,
    /// which is the common case — most sends land while the reader is busy.
    pub fn unblock(&mut self, name: &str) {
        for task in &mut self.tasks {
            if task.name == name && task.state == State::Blocked {
                task.state = State::Ready;
            }
        }
    }

    /// Remove the running task from the runnable set after a fault. Returns its
    /// name for the log.
    pub fn fault_current(&mut self) -> String {
        if self.current != 0 {
            self.tasks[self.current].state = State::Faulted;
        }
        self.tasks[self.current].name.clone()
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
    // Before the stack swap, and in this order:
    //
    // CR3 first. Safe mid-function because every address space carries the
    // same kernel mappings, so this code and this stack stay addressable
    // across the write. Only the user half changes underneath us, and we are
    // not in it.
    if let Some(frame) = switch.address_space {
        use x86_64::registers::control::{Cr3, Cr3Flags};
        let (current, _) = Cr3::read();
        // Skipped when unchanged: writing CR3 flushes the whole TLB.
        if current != frame {
            unsafe { Cr3::write(frame, Cr3Flags::empty()) };
        }
    }

    // Then the kernel stack, so the incoming task's next trap lands on its own.
    crate::userspace::set_kernel_stack(switch.kernel_stack);

    unsafe { context_switch(switch.save_to, switch.load_from) }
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
