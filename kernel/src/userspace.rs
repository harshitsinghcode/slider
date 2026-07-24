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

/// Where the user program is mapped. Far from anything the kernel uses, so a
/// stray pointer in either direction is obviously wrong.
pub const USER_CODE: u64 = 0x0000_4000_0000;
pub const USER_STACK_TOP: u64 = 0x0000_5000_0000;
const USER_STACK_PAGES: u64 = 4;

// A ring 3 program, assembled here rather than loaded from disk.
//
// M5 is about the privilege boundary; parsing ELF is a separate problem and
// lands with the loader. The code is position-independent (RIP-relative) so it
// can simply be copied to any page and jumped to.
//
// It reads a file it *was* granted, then one it was not, then reaches for
// kernel memory with no syscall at all — the same story as M4, except the
// agent now physically cannot cheat.
core::arch::global_asm!(
    r#"
.section .rodata
.global USER_PROGRAM_START
.global USER_PROGRAM_END
USER_PROGRAM_START:
    // log("ring 3 reporting in")
    mov rax, 0
    lea rdi, [rip + 3f]
    mov rsi, 19
    syscall

    // read("/work/invoices/inv-001.txt") -- granted
    mov rax, 1
    lea rdi, [rip + 4f]
    mov rsi, 26
    syscall

    // read("/secrets/.env") -- not granted
    mov rax, 1
    lea rdi, [rip + 5f]
    mov rsi, 13
    syscall

    // Touch kernel memory directly -- no syscall, no permission asked.
    // The heap lives at 0x4444_4444_0000 and is mapped without
    // USER_ACCESSIBLE, so this must fault. If it ever returns, ring 3
    // is not containing anything and the milestone is a lie.
    mov rax, 0
    lea rdi, [rip + 6f]
    mov rsi, 32
    syscall

    movabs rcx, 0x444444440000
    mov rax, [rcx]

    // Unreachable.
    mov rax, 0
    lea rdi, [rip + 7f]
    mov rsi, 31
    syscall

    // exit()
    mov rax, 2
    syscall
2:  jmp 2b

3:  .ascii "ring 3 reporting in"
4:  .ascii "/work/invoices/inv-001.txt"
5:  .ascii "/secrets/.env"
6:  .ascii "now reading kernel heap directly"
7:  .ascii "STILL ALIVE - NOT CONTAINED"
USER_PROGRAM_END:
"#
);

extern "C" {
    static USER_PROGRAM_START: u8;
    static USER_PROGRAM_END: u8;
}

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

/// Map the user program and its stack, then return the entry point.
pub fn load_program(
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut BootInfoFrameAllocator,
    physical_memory_offset: VirtAddr,
) -> (VirtAddr, VirtAddr) {
    let start = &raw const USER_PROGRAM_START as usize;
    let end = &raw const USER_PROGRAM_END as usize;
    let len = end - start;
    assert!(len <= 4096, "user program outgrew one page");

    let frame = frame_allocator
        .allocate_frame()
        .expect("no frame for user code");

    // Write through the physical-memory mapping rather than through the user
    // mapping, so the page can be mapped executable-but-not-writable. A page
    // that is both is a gift to anyone who finds a bug in it.
    unsafe {
        let dst = (physical_memory_offset + frame.start_address().as_u64()).as_mut_ptr::<u8>();
        core::ptr::copy_nonoverlapping(start as *const u8, dst, len);
    }

    map_user(
        mapper,
        frame_allocator,
        Page::containing_address(VirtAddr::new(USER_CODE)),
        frame,
        PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE,
    );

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

    serial_println!("[user] program            {} bytes at {:#x}", len, USER_CODE);

    (
        VirtAddr::new(USER_CODE),
        VirtAddr::new(USER_STACK_TOP - 16),
    )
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

/// Where the kernel resumes once the user program exits.
static mut KERNEL_RESUME_RSP: u64 = 0;
/// Stack the syscall handler runs on, and the user stack parked across it.
static mut SYSCALL_KERNEL_RSP: u64 = 0;
static mut SYSCALL_USER_RSP: u64 = 0;

pub fn enter(entry: VirtAddr, stack: VirtAddr) {
    unsafe {
        SYSCALL_KERNEL_RSP = gdt::kernel_stack_top().as_u64();
        enter_ring3(entry.as_u64(), stack.as_u64());
    }
}

/// Drop to ring 3.
///
/// `iretq` is the way in: it pops CS with a ring 3 selector and the privilege
/// change happens as part of the return. There is no instruction for "lower my
/// privilege" — you can only return into it.
#[unsafe(naked)]
unsafe extern "C" fn enter_ring3(entry: u64, stack: u64) {
    core::arch::naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "lea rax, [rip + {resume}]",
        "mov [rax], rsp",

        // iretq pops, from the top: RIP, CS, RFLAGS, RSP, SS.
        "mov rax, {user_ss}",
        "push rax",
        "push rsi",       // user rsp
        "mov rax, 0x202", // IF set: ring 3 stays preemptible
        "push rax",
        "mov rax, {user_cs}",
        "push rax",
        "push rdi",       // user rip
        "iretq",
        resume = sym KERNEL_RESUME_RSP,
        user_ss = const 0x1Bu64, // user data | RPL 3
        user_cs = const 0x23u64, // user code | RPL 3
    )
}

/// Unwind back to the kernel stack `enter_ring3` parked. Never returns to the
/// caller; it returns to `enter`.
#[unsafe(naked)]
unsafe extern "C" fn resume_kernel() -> ! {
    core::arch::naked_asm!(
        "lea rax, [rip + {resume}]",
        "mov rsp, [rax]",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        resume = sym KERNEL_RESUME_RSP,
    )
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

        "push rcx", // user return address
        "push r11", // user rflags

        // SysV wants the 4th argument in RCX, but `syscall` clobbers it, so the
        // convention puts it in R10. The number arrives in RAX.
        "mov rcx, r10",
        "mov r9, rax",
        "call {dispatch}",

        "pop r11",
        "pop rcx",
        "mov rsp, [rip + {user_rsp}]",
        "sysretq",
        user_rsp = sym SYSCALL_USER_RSP,
        kernel_rsp = sym SYSCALL_KERNEL_RSP,
        dispatch = sym dispatch,
    )
}

const SYS_LOG: u64 = 0;
const SYS_READ: u64 = 1;
const SYS_EXIT: u64 = 2;

/// Tear down the ring 3 program and return to the kernel.
///
/// Called by the page fault handler when ring 3 reaches somewhere it should
/// not. Killing the program is the correct response to a fault it caused —
/// the kernel is fine, and says so.
pub fn terminate() -> ! {
    unsafe { resume_kernel() }
}

/// Rust side of the gate. Arguments arrive in SysV order; the syscall number
/// is moved into the sixth slot by the stub above.
extern "C" fn dispatch(a0: u64, a1: u64, _a2: u64, _a3: u64, _a4: u64, number: u64) -> u64 {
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

        SYS_EXIT => unsafe { resume_kernel() },

        _ => u64::MAX,
    }
}

/// Borrow a string from user memory.
///
/// Only the shape is validated here — that it lies in the user range and is
/// UTF-8. Whether those pages are *mapped* is not this function's problem: if
/// they are not, the access faults, which is the page tables doing their job.
fn user_str<'a>(ptr: u64, len: u64) -> Option<&'a str> {
    if len > 4096 || ptr < USER_CODE || ptr >= USER_STACK_TOP {
        return None;
    }
    let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize) };
    core::str::from_utf8(bytes).ok()
}
