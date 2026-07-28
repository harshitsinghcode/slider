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
use spin::Mutex;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::VirtAddr;

/// Top of the user stack. Agents are linked at 0x4000_0000 and grow their
/// stack down from here — both far from anything the kernel uses, so a stray
/// pointer in either direction is obviously wrong.
pub const USER_STACK_TOP: u64 = 0x0000_5000_0000;

/// Where the framebuffer appears in the shell's address space. Only the shell
/// ever has this mapped — the pixels have exactly one owner.
pub const USER_FB_BASE: u64 = 0x0000_7000_0000;
const USER_STACK_PAGES: u64 = 4;

/// Everything the shell needs to draw: where the pixels are and how to read
/// them. Captured at boot, before the console takes the framebuffer.
#[derive(Clone, Copy)]
pub struct FbMeta {
    /// The framebuffer's address in the *kernel* mapping. Used to translate to
    /// physical frames, which then get a second mapping in the shell.
    pub kernel_virt: u64,
    pub len: usize,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub bytes_per_pixel: u32,
    /// 0 = RGB, 1 = BGR, 2 = other.
    pub format: u32,
}

static FB_META: Mutex<Option<FbMeta>> = Mutex::new(None);

pub fn set_fb_meta(meta: FbMeta) {
    *FB_META.lock() = Some(meta);
}

pub fn fb_meta() -> Option<FbMeta> {
    *FB_META.lock()
}

/// Map the framebuffer into a task's address space.
///
/// The pixels already live somewhere — the bootloader mapped them for the
/// kernel. This does not copy them; it hands the *same physical frames* a
/// second virtual address inside the shell, USER_ACCESSIBLE this time. The
/// shell and the kernel console then write the same screen, which is fine:
/// after boot the kernel writes only serial and leaves the pixels to the shell.
pub fn map_framebuffer_into(
    dst: &mut impl Mapper<Size4KiB>,
    kernel: &impl Mapper<Size4KiB>,
    frame_allocator: &mut BootInfoFrameAllocator,
    meta: &FbMeta,
) {
    let pages = meta.len.div_ceil(4096);
    let parent_flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;
    let page_flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::USER_ACCESSIBLE
        | PageTableFlags::NO_EXECUTE;

    for i in 0..pages {
        let kernel_page: Page =
            Page::containing_address(VirtAddr::new(meta.kernel_virt + (i * 4096) as u64));
        let frame = kernel
            .translate_page(kernel_page)
            .expect("framebuffer page not mapped in the kernel");

        let user_page: Page =
            Page::containing_address(VirtAddr::new(USER_FB_BASE + (i * 4096) as u64));

        unsafe {
            dst.map_to_with_table_flags(user_page, frame, page_flags, parent_flags, frame_allocator)
                .expect("framebuffer mapping failed")
                .flush();
        }
    }

    serial_println!(
        "[shell] framebuffer       {} pages at {:#x} (ring 3)",
        pages,
        USER_FB_BASE
    );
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
const SYS_OBSERVE: u64 = 6;
const SYS_FB_MAP: u64 = 7;
const SYS_KEY: u64 = 8;
const SYS_INFER: u64 = 9;
const SYS_CHECKPOINT: u64 = 10;
const SYS_RESTORE: u64 = 11;

/// Bytes per agent record handed to `observe`. Both sides know this layout by
/// hand — the kernel and the shell are separate crates with no shared type.
///
///   [0..16]  name, null-padded      [16] name length
///   [17]     state code             [18..20] pad
///   [20..24] used ticks   (u32 LE)  [24..28] budget ticks (u32 LE)
///   [28..32] pad
const OBSERVE_RECORD: usize = 32;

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

        // Path at (a0,a1), contents into (a2,a3). Returns bytes written, or
        // u64::MAX if denied or absent.
        //
        // A caller that only wants to know whether it may read can pass a zero
        // length for the output; the capability check has already run by then.
        SYS_READ => {
            let Some(path) = user_str(a0, a1) else {
                serial_println!("  [ring3] bad path pointer {:#x} len {}", a0, a1);
                return u64::MAX;
            };
            match crate::syscall::read(path) {
                Ok(bytes) => {
                    let n = match user_bytes(a2, a3) {
                        Some(out) => {
                            let n = bytes.len().min(out.len());
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    bytes.as_ptr(),
                                    out.as_ptr() as *mut u8,
                                    n,
                                );
                            }
                            n
                        }
                        None => 0,
                    };
                    serial_println!("  [ring3] read ok, {} of {} bytes", n, bytes.len());
                    n as u64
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

        // Fill the caller's buffer with one record per agent. Gated: reading
        // the scheduler's whole view is exactly the ambient knowledge agents
        // are otherwise denied, so only a holder of `observe` gets it.
        SYS_OBSERVE => {
            if !current_has(&crate::capability::Capability::Observe) {
                return u64::MAX;
            }
            let capacity = a1 as usize / OBSERVE_RECORD;
            let snapshot = x86_64::instructions::interrupts::without_interrupts(|| {
                crate::sched::SCHEDULER.lock().snapshot()
            });
            let count = snapshot.len().min(capacity);
            for (i, view) in snapshot.iter().take(count).enumerate() {
                write_observe_record(a0 + (i * OBSERVE_RECORD) as u64, view);
            }
            count as u64
        }

        // Report where the framebuffer is and how to read it. The pages were
        // mapped into this task at spawn; this only tells it the dimensions.
        SYS_FB_MAP => {
            if !current_has(&crate::capability::Capability::Framebuffer) {
                return 0;
            }
            let Some(meta) = *FB_META.lock() else {
                return 0;
            };
            if user_bytes(a0, a1).is_none() || a1 < 20 {
                return 0;
            }
            unsafe {
                let dst = a0 as *mut u32;
                dst.add(0).write(meta.width);
                dst.add(1).write(meta.height);
                dst.add(2).write(meta.stride);
                dst.add(3).write(meta.bytes_per_pixel);
                dst.add(4).write(meta.format);
            }
            USER_FB_BASE
        }

        // One key, or zero. Non-blocking: the shell polls between redraws
        // rather than parking, because it also has a screen to keep current.
        SYS_KEY => crate::keyboard::pop_key().map_or(0, u64::from),

        // Think. Prompt at (a0,a1), completion written to (a2,a3) — a separate
        // buffer, because the prompt is usually a string literal in a read-only
        // page and writing the answer over it would fault. Returns the byte
        // length written, or u64::MAX on denial, timeout, or error.
        SYS_INFER => {
            let (Some(prompt), Some(out)) = (user_str(a0, a1), user_bytes(a2, a3)) else {
                return u64::MAX;
            };
            let out_ptr = out.as_ptr() as *mut u8;
            let out_cap = out.len();
            match crate::syscall::infer(prompt) {
                Ok(text) => {
                    let bytes = text.as_bytes();
                    let n = bytes.len().min(out_cap);
                    unsafe {
                        core::ptr::copy_nonoverlapping(bytes.as_ptr(), out_ptr, n);
                    }
                    n as u64
                }
                Err(_) => u64::MAX,
            }
        }

        // Persist the agent's progress plus the budget the kernel metered, so a
        // resumed agent continues rather than restarts. Returns bytes saved, or
        // u64::MAX on denial or a missing bridge.
        SYS_CHECKPOINT => {
            let Some(app) = user_bytes(a0, a1) else {
                return u64::MAX;
            };
            match crate::syscall::checkpoint(app) {
                Ok(()) => a1,
                Err(_) => u64::MAX,
            }
        }

        // Return the app half of a restored checkpoint into the caller's
        // buffer, or 0 bytes on a first run.
        SYS_RESTORE => {
            if user_bytes(a0, a1).is_none() {
                return u64::MAX;
            }
            match crate::syscall::restore() {
                Ok(blob) => {
                    let n = blob.len().min(a1 as usize);
                    unsafe {
                        core::ptr::copy_nonoverlapping(blob.as_ptr(), a0 as *mut u8, n);
                    }
                    n as u64
                }
                Err(_) => u64::MAX,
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

/// Does the running task hold this capability?
fn current_has(cap: &crate::capability::Capability) -> bool {
    x86_64::instructions::interrupts::without_interrupts(|| {
        crate::sched::SCHEDULER
            .lock()
            .current_task()
            .is_some_and(|t| t.caps.has(cap))
    })
}

/// Pack one agent into the observe buffer, per the layout at OBSERVE_RECORD.
fn write_observe_record(ptr: u64, view: &crate::sched::TaskView) {
    use crate::task::State;

    let mut record = [0u8; OBSERVE_RECORD];

    let name = view.name.as_bytes();
    let n = name.len().min(16);
    record[..n].copy_from_slice(&name[..n]);
    record[16] = n as u8;
    record[17] = match view.state {
        State::Ready => 0,
        State::Running => 1,
        State::Exhausted => 2,
        State::Faulted => 3,
        State::Finished => 4,
        State::Blocked => 5,
    };
    record[20..24].copy_from_slice(&(view.used_ticks as u32).to_le_bytes());
    record[24..28].copy_from_slice(&(view.budget_ticks.min(u32::MAX as u64) as u32).to_le_bytes());

    unsafe {
        core::ptr::copy_nonoverlapping(record.as_ptr(), ptr as *mut u8, OBSERVE_RECORD);
    }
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
