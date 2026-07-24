//! Ring 3, and the gate back in.
//!
//! Everything before this milestone was *policy*: capability checks a task
//! could have walked around by touching the VFS directly, budgets it could
//! have escaped with a single `cli`. Ring 3 turns policy into structure.
//!
//! From here an agent has exactly one way to affect anything outside its own
//! pages — the `syscall` instruction — and exactly one place that call can
//! land, the address in LSTAR. Not a convention. The hardware refuses the
//! alternatives.
//!
//! Concretely, ring 3 loses: `cli`/`sti` (so budgets are inescapable), access
//! to any page without USER_ACCESSIBLE (so kernel memory is not merely
//! forbidden but unaddressable), and every privileged instruction.

use crate::gdt;
use crate::memory::BootInfoFrameAllocator;
use crate::serial_println;
use x86_64::registers::model_specific::{Efer, EferFlags, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::VirtAddr;

/// Top of the user stack. Agents are linked at 0x4000_0000 and grow their
/// stack down from here — both far from anything the kernel uses, so a stray
/// pointer in either direction is obviously wrong.
pub const USER_STACK_TOP: u64 = 0x0000_5000_0000;
const USER_STACK_PAGES: u64 = 4;

/// Point the CPU at our syscall handler and enable the instruction.
pub fn init_syscall() {
    let sel = gdt::selectors();

    // The crate encodes STAR from the selectors and rejects a GDT laid out in
    // an order sysret cannot express — a useful check to have.
    Star::write(
        sel.user_code,
        sel.user_data,
        sel.kernel_code,
        sel.kernel_data,
    )
    .expect("GDT layout is incompatible with sysret");

    LStar::write(VirtAddr::new(syscall_entry as *const () as usize as u64));

    // Clear IF on entry. Otherwise an interrupt could arrive after the
    // privilege switch but before the stack switch below, pushing its frame
    // onto a stack the user controls.
    SFMask::write(RFlags::INTERRUPT_FLAG | RFlags::DIRECTION_FLAG);

    unsafe {
        Efer::update(|flags| {
            flags.insert(EferFlags::SYSTEM_CALL_EXTENSIONS);
            // Required before any page may set the no-execute bit.
            flags.insert(EferFlags::NO_EXECUTE_ENABLE);
        });
    }
}

/// Load an agent from the ramdisk and give it a stack.
///
/// Returns the entry point and initial stack pointer.
pub fn load_program(
    image: &[u8],
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut BootInfoFrameAllocator,
    physical_memory_offset: VirtAddr,
) -> (VirtAddr, VirtAddr) {
    let program = crate::elf::load(image, mapper, frame_allocator, physical_memory_offset)
        .expect("agent image is not a loadable ELF");

    for i in 1..=USER_STACK_PAGES {
        let frame = frame_allocator
            .allocate_frame()
            .expect("no frame for user stack");
        let page = Page::containing_address(VirtAddr::new(USER_STACK_TOP - i * 4096));
        map_user(
            mapper,
            frame_allocator,
            page,
            frame,
            PageTableFlags::PRESENT
                | PageTableFlags::WRITABLE
                | PageTableFlags::USER_ACCESSIBLE
                | PageTableFlags::NO_EXECUTE,
        );
    }

    serial_println!(
        "[elf]  entry              {:#x}  ({} KiB stack)",
        program.entry.as_u64(),
        USER_STACK_PAGES * 4
    );

    (program.entry, VirtAddr::new(USER_STACK_TOP - 16))
}

/// Map one page for ring 3.
///
/// The parent table entries need USER_ACCESSIBLE too. The CPU ANDs the flag
/// down the whole walk, so a correctly flagged leaf under a kernel-only
/// directory is still invisible from ring 3 — and the resulting page fault
/// looks identical to a missing mapping.
fn map_user(
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut BootInfoFrameAllocator,
    page: Page,
    frame: PhysFrame,
    flags: PageTableFlags,
) {
    let parent_flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    unsafe {
        mapper
            .map_to_with_table_flags(page, frame, flags, parent_flags, frame_allocator)
            .expect("user mapping failed")
            .flush();
    }
}

/// Stack the syscall handler runs on, and the user stack parked across it.
///
/// Single-CPU only. A second core would need these per-CPU, reached through
/// the GS base with `swapgs`, which is the standard arrangement and the reason
/// that instruction exists.
static mut SYSCALL_KERNEL_RSP: u64 = 0;
static mut SYSCALL_USER_RSP: u64 = 0;

/// Where a scheduled agent enters ring 3 for the first time.
///
/// The context switch cannot tell this task apart from a resumed one; it just
/// pops six registers and returns here. The three values below that were
/// planted by `Task::user` are then popped as arguments.
///
/// Unlike `enter_ring3`, there is nothing to come back to: a scheduled agent
/// leaves ring 3 only through the scheduler or by dying.
#[unsafe(naked)]
pub unsafe extern "C" fn first_entry_trampoline() -> ! {
    core::arch::naked_asm!(
        "pop rdi", // argument for the agent
        "pop rax", // entry point
        "pop rsi", // user stack

        "push {user_ss}",
        "push rsi",
        "push 0x202", // IF set: the agent stays preemptible from its first
        "push {user_cs}",
        "push rax",

        // Nothing in the kernel is reachable from ring 3, but leaving kernel
        // pointers lying in registers is careless.
        "xor rax, rax",
        "xor rsi, rsi",
        "xor rdx, rdx",
        "xor rcx, rcx",
        "xor r8, r8",
        "xor r9, r9",
        "xor r10, r10",
        "xor r11, r11",

        "iretq",
        user_ss = const 0x1Bu64,
        user_cs = const 0x23u64,
    )
}

/// Called by the scheduler when a task is about to run: point the kernel's
/// entry paths at *this* task's kernel stack.
pub fn set_kernel_stack(top: VirtAddr) {
    crate::gdt::set_kernel_stack(top);
    unsafe {
        SYSCALL_KERNEL_RSP = top.as_u64();
    }
}

/// The one door.
///
/// `syscall` does not switch stacks — RSP still points into user memory on
/// entry, so the very first job is to get off it. RCX holds the return address
/// and R11 the saved flags; `sysretq` puts them back.
#[unsafe(naked)]
unsafe extern "C" fn syscall_entry() {
    core::arch::naked_asm!(
        "mov [rip + {user_rsp}], rsp",
        "mov rsp, [rip + {kernel_rsp}]",
        // Park the user stack pointer on *this task's* kernel stack rather than
        // leaving it in the global. The global is only a scratch slot to get
        // here; two agents in flight would otherwise overwrite each other's.
        "push [rip + {user_rsp}]",

        "push rcx", // user return address, per the syscall instruction
        "push r11", // user rflags, likewise

        // Everything else must come back untouched. The architecture only
        // licenses clobbering RCX and R11; the caller keeps believing the rest
        // survived, and it compiled code that depends on it. `dispatch` is an
        // ordinary C function, so it will happily use these as scratch.
        "push rdi",
        "push rsi",
        "push rdx",
        "push r8",
        "push r9",
        "push r10",

        // SysV wants the 4th argument in RCX, but `syscall` clobbers it, so the
        // convention puts it in R10. The number arrives in RAX.
        "mov rcx, r10",
        "mov r9, rax",
        "call {dispatch}",

        "pop r10",
        "pop r9",
        "pop r8",
        "pop rdx",
        "pop rsi",
        "pop rdi",
        "pop r11",
        "pop rcx",
        "pop rsp",
        "sysretq",
        user_rsp = sym SYSCALL_USER_RSP,
        kernel_rsp = sym SYSCALL_KERNEL_RSP,
        dispatch = sym dispatch,
    )
}

const SYS_LOG: u64 = 0;
const SYS_READ: u64 = 1;
const SYS_EXIT: u64 = 2;
const SYS_WRITE: u64 = 3;
const SYS_SEND: u64 = 4;
const SYS_RECV: u64 = 5;

/// Kill the running agent after a fault it caused.
///
/// There is nothing to unwind to: a scheduled agent was never called, so there
/// is no kernel frame waiting for it. It simply leaves the runnable set and
/// halts. The next tick switches away and never comes back — its kernel stack
/// dies with it.
///
/// Note the interrupts::enable(): this runs inside a fault handler, where the
/// gate cleared IF. Without re-arming, the timer never fires again and the
/// whole machine halts along with the agent.
pub fn kill_current() -> ! {
    let name = x86_64::instructions::interrupts::without_interrupts(|| {
        crate::sched::SCHEDULER.lock().fault_current()
    });

    serial_println!("[sched] KILLED {} — faulted outside its address space", name);

    x86_64::instructions::interrupts::enable();
    loop {
        x86_64::instructions::hlt();
    }
}

/// Rust side of the gate. Arguments arrive in SysV order; the syscall number
/// is moved into the sixth slot by the stub above.
extern "C" fn dispatch(a0: u64, a1: u64, a2: u64, a3: u64, _a4: u64, number: u64) -> u64 {
    match number {
        SYS_LOG => {
            match user_str(a0, a1) {
                Some(msg) => serial_println!("  [ring3] {}", msg),
                None => serial_println!("  [ring3] <bad pointer>"),
            }
            0
        }

        SYS_READ => {
            let Some(path) = user_str(a0, a1) else {
                serial_println!("  [ring3] bad path pointer {:#x} len {}", a0, a1);
                return u64::MAX;
            };
            match crate::syscall::read(path) {
                Ok(bytes) => {
                    serial_println!("  [ring3] read ok, {} bytes", bytes.len());
                    bytes.len() as u64
                }
                Err(e) => {
                    serial_println!("  [ring3] read {} -> {:?}", path, e);
                    u64::MAX
                }
            }
        }

        // Path and contents both come from ring 3, so both get range-checked.
        SYS_WRITE => {
            let (Some(path), Some(contents)) = (user_str(a0, a1), user_bytes(a2, a3)) else {
                serial_println!("  [ring3] bad write arguments");
                return u64::MAX;
            };
            match crate::syscall::write(path, contents) {
                Ok(()) => contents.len() as u64,
                Err(e) => {
                    serial_println!("  [ring3] write {} -> {:?}", path, e);
                    u64::MAX
                }
            }
        }

        SYS_SEND => {
            let (Some(to), Some(payload)) = (user_str(a0, a1), user_bytes(a2, a3)) else {
                return u64::MAX;
            };
            match crate::syscall::send(to, payload) {
                Ok(()) => payload.len() as u64,
                Err(e) => {
                    serial_println!("  [ring3] send to {} -> {:?}", to, e);
                    u64::MAX
                }
            }
        }

        // Blocks until something arrives.
        //
        // The wait is a halt loop, not a spin: the task marks itself Blocked,
        // the scheduler stops selecting it, and the timer switches away. It
        // burns no budget while waiting, which is the point — an agent should
        // not pay for someone else being slow.
        //
        // Looping rather than returning after one wake, because being woken is
        // not proof there is a message: a second reader could have taken it
        // first.
        SYS_RECV => {
            let Some(buffer) = user_bytes(a0, a1) else {
                return u64::MAX;
            };

            loop {
                match crate::syscall::try_recv() {
                    Ok(Some(intent)) => return copy_intent_out(&intent, a0, a1),
                    Ok(None) => {}
                    Err(_) => return u64::MAX,
                }

                // Nothing waiting. Park, and let the timer take the CPU away.
                x86_64::instructions::interrupts::without_interrupts(|| {
                    crate::sched::SCHEDULER.lock().block_current();
                });
                x86_64::instructions::interrupts::enable();
                x86_64::instructions::hlt();

                let _ = buffer;
            }
        }

        // Same shape as a fault kill: leave the runnable set, then halt until
        // the next tick switches away for good.
        SYS_EXIT => {
            x86_64::instructions::interrupts::without_interrupts(|| {
                crate::sched::SCHEDULER.lock().finish_current();
            });
            x86_64::instructions::interrupts::enable();
            loop {
                x86_64::instructions::hlt();
            }
        }

        _ => u64::MAX,
    }
}

/// Lowest address a user pointer may name.
///
/// Not `USER_CODE`: the linker puts some read-only data well below the text
/// segment (0x200000 in practice), so anchoring the check to the code address
/// silently rejects every string literal that landed there.
const USER_MIN: u64 = 0x10_0000;

/// Borrow a string from user memory.
///
/// Only the shape is checked — that the whole span lies in the user half and
/// parses as UTF-8. Whether those pages are *mapped* is not settled here.
///
/// That last part is a known weakness: an unmapped pointer faults while the
/// kernel is dereferencing it, in ring 0, where the fault handler treats it as
/// a kernel bug and halts. Real kernels carry a fixup table so a faulting copy
/// returns an error instead. Until then a malicious agent can halt the machine,
/// which is a denial of service — not an escape, but not acceptable either.
fn user_str<'a>(ptr: u64, len: u64) -> Option<&'a str> {
    core::str::from_utf8(user_bytes(ptr, len)?).ok()
}

/// Hand a received intent to ring 3.
///
/// Framed as `[sender_len: u8][sender][payload]` so the agent learns who sent
/// it. One buffer, one length — no second syscall to ask "and who was that?",
/// which would let the answer change in between.
fn copy_intent_out(intent: &crate::intent::Intent, ptr: u64, capacity: u64) -> u64 {
    let sender = intent.from.as_bytes();
    let total = 1 + sender.len() + intent.payload.len();

    // Truncation would silently corrupt the frame, so refuse instead. The
    // message is already gone from the inbox, which is a real flaw: a caller
    // with an undersized buffer loses it. Fixing that needs peek-then-take.
    if sender.len() > u8::MAX as usize || total as u64 > capacity {
        return u64::MAX;
    }

    unsafe {
        let dst = ptr as *mut u8;
        dst.write(sender.len() as u8);
        core::ptr::copy_nonoverlapping(sender.as_ptr(), dst.add(1), sender.len());
        core::ptr::copy_nonoverlapping(
            intent.payload.as_ptr(),
            dst.add(1 + sender.len()),
            intent.payload.len(),
        );
    }

    total as u64
}

/// Borrow a byte range from user memory. Same caveat as `user_str`.
fn user_bytes<'a>(ptr: u64, len: u64) -> Option<&'a [u8]> {
    if len == 0 || len > 4096 {
        return None;
    }
    if ptr < USER_MIN || ptr.checked_add(len)? > USER_STACK_TOP {
        return None;
    }
    Some(unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize) })
}
