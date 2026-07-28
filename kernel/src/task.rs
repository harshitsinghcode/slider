//! The scheduling unit.
//!
//! A Unix process is "code plus an address space" and it runs until it exits or
//! someone signals it. A Slider task carries a **budget** as well, and the
//! kernel debits it on every tick. When it hits zero the scheduler stops
//! selecting the task — that is the kill switch, and it is not a request the
//! task can decline.
//!
//! Two budgets are metered here against the same kill: CPU ticks, and the
//! inference tokens `infer()` spends. An agent can exhaust either one.
//!
//! **Known accounting gap.** Ticks that arrive while interrupts are disabled
//! are lost, so time spent inside the kernel is undercharged. Agents cannot
//! exploit this — ring 3 cannot touch the interrupt flag, which is why they run
//! there — but it does mean tick counts are approximate rather than exact.

use crate::capability::CapSet;
use crate::memory::AddressSpace;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use x86_64::VirtAddr;

/// 64 KiB per task. Generous for now — there is no guard page yet, so an
/// overflow would silently corrupt whatever sits below it rather than fault.
const STACK_SIZE: usize = 64 * 1024;

/// Kernel stack, used while servicing this task's syscalls and interrupts.
const KERNEL_STACK_SIZE: usize = 32 * 1024;

/// Allocate a stack and return it with its top address.
///
/// Aligned to 16 because SysV requires it and because an interrupt frame
/// pushed onto a misaligned stack faults on the first SSE access.
fn alloc_stack(size: usize) -> (Vec<u8>, VirtAddr) {
    let mut stack = vec![0u8; size];
    let top = unsafe { stack.as_mut_ptr().add(size) };
    (stack, VirtAddr::new((top as u64) & !0xF))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Ready,
    Running,
    /// Waiting on an intent. Not runnable, so it burns no budget while idle —
    /// an agent should not pay for waiting.
    Blocked,
    /// Budget exhausted. Never scheduled again — the state itself is the kill.
    Exhausted,
    /// Reached somewhere it had no mapping for. Killed by the CPU rather than
    /// by any decision in the kernel.
    Faulted,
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
    /// Inference tokens spent so far. Metered exactly like ticks, and against a
    /// separate allowance — an agent can exhaust its thinking without exhausting
    /// its CPU, and the kernel stops it either way.
    pub used_tokens: u64,
    /// Everything this task may do. Empty means it can do nothing.
    pub caps: CapSet,
    /// Private view of memory. `None` for kernel tasks, which run in the
    /// address space they were born in.
    pub address_space: Option<AddressSpace>,
    /// Stack the CPU lands on when this task traps or calls into the kernel.
    /// Per task: sharing one would let an interrupt in agent B land on top of
    /// agent A's half-finished syscall.
    pub kernel_stack_top: VirtAddr,
    _kernel_stack: Vec<u8>,
    /// The app half of a checkpoint restored at spawn, waiting to be handed to
    /// the agent when it calls restore. `None` on a first run.
    pub restored_blob: Option<Vec<u8>>,
    /// Set while the task is parked inside a syscall waiting on the host
    /// bridge. See `charge_tick` for why this exists.
    pub waiting_on_host: bool,
}

impl Task {
    /// A ring 3 agent: its own address space, its own kernel stack, and a
    /// prepared kernel stack that drops into user mode the first time it runs.
    ///
    /// The trick is that a brand-new task and a preempted one must look
    /// *identical* to the context switch. So the stack is pre-loaded with
    /// exactly what the switch expects to pop — six callee-saved registers and
    /// a return address — and the address it returns to is a trampoline that
    /// performs the drop to ring 3.
    pub fn user(
        id: usize,
        name: &str,
        address_space: AddressSpace,
        entry: VirtAddr,
        user_stack: VirtAddr,
        arg: u64,
        budget_ticks: u64,
        caps: CapSet,
    ) -> Task {
        let (mut stack, _) = alloc_stack(STACK_SIZE);
        let (kernel_stack, kernel_stack_top) = alloc_stack(KERNEL_STACK_SIZE);

        // Same trick as `new`, one level further: instead of returning into a
        // kernel function, this returns into a trampoline that performs the
        // iretq down to ring 3. A first run and a resumed one are still
        // indistinguishable to the context switch.
        let stack_pointer = unsafe {
            let top = (stack.as_mut_ptr().add(STACK_SIZE) as u64) & !0xF;
            let mut sp = top as *mut u64;

            // Pushed high-to-low; sched.rs pops them low-to-high.
            sp = sp.sub(1);
            sp.write(user_stack.as_u64());
            sp = sp.sub(1);
            sp.write(entry.as_u64());
            sp = sp.sub(1);
            sp.write(arg);
            sp = sp.sub(1);
            sp.write(crate::userspace::first_entry_trampoline as *const () as u64);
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
            used_tokens: 0,
            caps,
            address_space: Some(address_space),
            kernel_stack_top,
            _kernel_stack: kernel_stack,
            restored_blob: None,
            waiting_on_host: false,
        }
    }

    /// The already-running kernel context, adopted as a task so the scheduler
    /// has somewhere to switch *from* on the very first tick. Its stack pointer
    /// is filled in by the first context switch; it has no budget and is never
    /// killed, so there is always something runnable.
    pub fn bootstrap(id: usize, name: &str) -> Task {
        let (kernel_stack, kernel_stack_top) = alloc_stack(KERNEL_STACK_SIZE);
        Task {
            id,
            name: String::from(name),
            state: State::Running,
            stack_pointer: 0,
            _stack: Vec::new(),
            budget_ticks: u64::MAX,
            used_ticks: 0,
            used_tokens: 0,
            caps: CapSet::new(),
            address_space: None,
            kernel_stack_top,
            _kernel_stack: kernel_stack,
            restored_blob: None,
            waiting_on_host: false,
        }
    }

    pub fn is_runnable(&self) -> bool {
        matches!(self.state, State::Ready | State::Running)
    }

    /// Charge one tick. Returns true if this exhausted the budget.
    ///
    /// A task waiting on the host bridge is neither charged nor killable, for
    /// two reasons. The gentle one is the rule already applied to intents: an
    /// agent should not pay for someone else being slow, and a model taking
    /// three seconds is the host's latency, not the agent's compute.
    ///
    /// The hard one is a deadlock. The waiting task holds the single wire lock.
    /// Exhaust it here and the scheduler stops selecting it — mid-syscall,
    /// still holding that lock — and no agent can ever reach the bridge again.
    /// The budget is not weakened: tokens are still metered on the way back,
    /// and ticks resume the moment the answer arrives.
    pub fn charge_tick(&mut self) -> bool {
        if self.waiting_on_host {
            return false;
        }
        self.used_ticks += 1;
        if self.used_ticks >= self.budget_ticks {
            self.state = State::Exhausted;
            true
        } else {
            false
        }
    }
}
