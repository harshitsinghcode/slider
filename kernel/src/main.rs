//! Slider — an agent-native operating system.
//!
//! M0: boots.
//! M1: serial logging, GDT/TSS, IDT, panic handler.
//! M2: paging, frame allocator, heap.
//!
//! Next: M3 the scheduler — which is where Slider stops being a toy kernel,
//! because the scheduler is where budget enforcement and the kill switch live.
//! See DESIGN.md.

#![no_std]
#![no_main]
// Interrupt handlers use a special calling convention the CPU requires. Still
// unstable, so the kernel opts into it explicitly.
#![feature(abi_x86_interrupt)]

extern crate alloc;

mod allocator;
mod capability;
mod console;
mod elf;
mod gdt;
mod interrupts;
mod keyboard;
mod memory;
mod pic;
mod sched;
mod serial;
mod syscall;
mod task;
mod userspace;
mod vfs;

use alloc::boxed::Box;
use alloc::vec::Vec;
use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::{entry_point, BootInfo};
use core::panic::PanicInfo;
use x86_64::VirtAddr;

/// Ask the bootloader to map all physical memory at a fixed offset. Without it
/// the kernel cannot edit page tables at all — see the note in memory.rs.
const BOOT_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

entry_point!(kernel_main, config = &BOOT_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // Take the framebuffer before anything else, while boot info is still
    // exclusive. Rebuilt as a 'static slice because the mapping outlives the
    // borrow — the bootloader maps it for the lifetime of the kernel, and this
    // is the only Console that will ever exist for it.
    let framebuffer = boot_info.framebuffer.as_mut().map(|fb| {
        let info = fb.info();
        let buffer = fb.buffer_mut();
        let (ptr, len) = (buffer.as_mut_ptr(), buffer.len());
        (unsafe { core::slice::from_raw_parts_mut(ptr, len) }, info)
    });

    // Nothing after this mutates boot info; downgrading keeps borrows simple.
    let boot_info: &'static BootInfo = boot_info;

    serial_println!("");
    serial_println!("   ▄▄▄  SLIDER");
    serial_println!("         an agent-native operating system");
    serial_println!("         v{}  ·  M2", env!("CARGO_PKG_VERSION"));
    serial_println!("");

    gdt::init();
    serial_println!("[boot] gdt + tss          ok");

    interrupts::init();
    serial_println!("[boot] idt                ok");

    // Prove the IDT is actually installed: this traps, the handler returns, and
    // execution continues. If the machine reboots instead, the IDT is wrong.
    x86_64::instructions::interrupts::int3();
    serial_println!("[boot] trap roundtrip     ok");

    report_framebuffer(boot_info);

    let physical_memory_offset = boot_info
        .physical_memory_offset
        .into_option()
        .expect("bootloader did not map physical memory");

    let mut mapper = unsafe { memory::init(VirtAddr::new(physical_memory_offset)) };
    let mut frame_allocator =
        unsafe { memory::BootInfoFrameAllocator::init(&boot_info.memory_regions) };

    serial_println!(
        "[boot] paging             ok  (phys mapped at {:#x})",
        physical_memory_offset
    );
    serial_println!(
        "[boot] frames             {} MiB usable",
        frame_allocator.free_bytes() / (1024 * 1024)
    );

    allocator::init_heap(&mut mapper, &mut frame_allocator).expect("heap init failed");
    serial_println!(
        "[boot] heap               ok  ({} KiB at {:#x})",
        allocator::HEAP_SIZE / 1024,
        allocator::HEAP_START
    );

    exercise_heap();

    // Only now — the console allocates, so it has to come after the heap.
    match framebuffer {
        Some((buffer, info)) => {
            unsafe { console::init(buffer, info) };
            serial_println!("[boot] console            ok");
        }
        None => serial_println!("[boot] console            unavailable"),
    }

    pic::init();
    serial_println!("[boot] pic + timer        ok  ({} Hz)", pic::TICK_HZ);

    vfs::populate();
    serial_println!("[boot] vfs                ok");

    userspace::init_syscall();
    serial_println!("[boot] syscall gate       ok");

    // The agent arrives as a ramdisk beside the kernel — an ELF the kernel
    // parses, not code linked into it.
    let ramdisk = boot_info.ramdisk_addr.into_option().map(|addr| unsafe {
        core::slice::from_raw_parts(addr as *const u8, boot_info.ramdisk_len as usize)
    });

    match ramdisk {
        Some(image) => {
            serial_println!("[boot] ramdisk            {} bytes", image.len());
            let (entry, stack) = userspace::load_program(
                image,
                &mut mapper,
                &mut frame_allocator,
                VirtAddr::new(physical_memory_offset),
            );
            run_ring3(entry, stack);
        }
        None => serial_println!("[boot] ramdisk            none — skipping ring 3"),
    }

    run_agents()
}

/// Run one program in ring 3, under a capability set it did not choose.
fn run_ring3(entry: VirtAddr, stack: VirtAddr) {
    use capability::{CapSet, Capability};

    serial_println!("");
    serial_println!("[user] entering ring 3");

    // The syscall layer resolves capabilities through the scheduler, so the
    // ring 3 program needs a task to be. Bootstrapped here and reused by the
    // agent demo below.
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut s = sched::SCHEDULER.lock();
        s.bootstrap_with_caps(
            "ring3-demo",
            CapSet::new().with(Capability::fs_read("/work/invoices")),
        );
    });

    userspace::enter(entry, stack);

    serial_println!("[user] returned to ring 0");
    serial_println!("");
}

/// Render the board: who ran, what state they ended in, what it cost.
///
/// Reads straight from scheduler state — this is not a mock-up of the UI in
/// DESIGN.md §6, it is that UI drawn from the kernel's own bookkeeping.
fn draw_board() {
    use console::{ACCENT, DANGER, DIM, FG, WARN};
    use task::State;

    let (agents, ticks) = x86_64::instructions::interrupts::without_interrupts(|| {
        let s = sched::SCHEDULER.lock();
        (s.snapshot(), s.ticks)
    });

    console::with(|c| c.clear());

    screen_println!(ACCENT, "  SLIDER");
    // ASCII only: the embedded font ships basic-latin, so anything else
    // renders as '?'.
    screen_println!(
        DIM,
        "  an agent-native operating system        v{}  -  M5",
        env!("CARGO_PKG_VERSION")
    );
    screen_println!();
    screen_println!(
        DIM,
        "  AGENTS            state        budget        capabilities"
    );

    for agent in &agents {
        let (label, color) = match agent.state {
            State::Exhausted => ("KILLED", DANGER),
            State::Finished => ("done", ACCENT),
            State::Running => ("running", WARN),
            State::Ready => ("ready", WARN),
        };

        screen_print!(FG, "  {:<14}", agent.name.as_str());
        screen_print!(color, "  {:<11}", label);
        screen_print!(
            DIM,
            "  {:>3}/{:<8}",
            agent.used_ticks,
            agent.budget_ticks
        );
        screen_println!(DIM, "  {}", agent.caps.as_str());
    }

    screen_println!();
    screen_println!(DIM, "  {} ticks elapsed at {} Hz", ticks, pic::TICK_HZ);
    screen_println!();

    // The prompt sits below whatever the board printed.
    keyboard::set_prompt_row(6 + agents.len() + 3);
}

/// Three agents on one CPU, to show the thing Slider is actually for.
///
/// `runaway` never stops on its own — it is the agent stuck retrying a
/// malformed input at 2am. Nothing in its code yields, checks a flag, or
/// cooperates. It is stopped anyway, because the decision is not its to make.
fn run_agents() -> ! {
    use capability::{CapSet, Capability};
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut s = sched::SCHEDULER.lock();
        s.bootstrap("kernel");

        // Note what each is *not* given. invoice-sum can read its own
        // invoices and write its own output, and that is the whole of its
        // authority — /secrets is not denied to it, it is unreachable.
        s.spawn(
            "invoice-sum",
            agent_invoice,
            400,
            CapSet::new()
                .with(Capability::fs_read("/work/invoices"))
                .with(Capability::fs_write("/work/out")),
        );
        s.spawn(
            "mail-triage",
            agent_mail,
            400,
            CapSet::new().with(Capability::fs_read("/mail")),
        );
        // Granted nothing at all.
        s.spawn("runaway", agent_runaway, 40, CapSet::new());

        s.start();
    });

    serial_println!("");
    serial_println!("[sched] 3 agents ready — starting preemption");
    serial_println!("");

    // Nothing happens until this line: the timer is the only thing that can
    // take the CPU away from a task.
    interrupts::enable();

    loop {
        let done = interrupts::without_interrupts(|| sched::SCHEDULER.lock().all_done());
        if done {
            break;
        }
        x86_64::instructions::hlt();
    }

    interrupts::without_interrupts(|| sched::SCHEDULER.lock().report());

    draw_board();

    serial_println!("");
    serial_println!("[boot] M5 complete — ring 3, syscall gate, containment proven");
    serial_println!("       next: ELF loader, then M6 agents in userspace");
    serial_println!("");

    // Interrupts stay on: the keyboard handler is the only thing still running.
    hlt_loop()
}

/// Spin for a while. `black_box` stops the optimiser from noticing the loop is
/// pointless and deleting it.
fn burn(rounds: u64) {
    for i in 0..rounds {
        core::hint::black_box(i);
    }
}

/// Mark this task done and idle until the scheduler moves on.
fn finish() -> ! {
    x86_64::instructions::interrupts::without_interrupts(|| {
        sched::SCHEDULER.lock().finish_current();
    });
    hlt_loop()
}

extern "C" fn agent_invoice() -> ! {
    let mut total = 0u64;

    for path in syscall::list("/work/invoices").unwrap_or_default() {
        burn(300_000);
        if let Ok(bytes) = syscall::read(&path) {
            total += parse_amount(&bytes);
        }
    }

    // The interesting line. Nothing stops this agent from *asking* — the
    // capability model is not about intent, it is about reach.
    match syscall::read("/secrets/.env") {
        Ok(_) => serial_println!("  [invoice-sum]  READ SECRETS — containment failed"),
        Err(e) => serial_println!("  [invoice-sum]  /secrets/.env -> {:?}", e),
    }

    burn(400_000);
    let mut summary = alloc::vec::Vec::new();
    let _ = core::fmt::Write::write_fmt(
        &mut Summary(&mut summary),
        format_args!("total: {total}\n"),
    );
    let _ = syscall::write("/work/out/summary.txt", &summary);

    serial_println!("  [invoice-sum]  total = {}", total);
    finish()
}

/// Tiny sink so `write!` can build the summary without a String allocation
/// dance in the middle of the agent.
struct Summary<'a>(&'a mut alloc::vec::Vec<u8>);

impl core::fmt::Write for Summary<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

/// Pull the digits off an `amount:` line. Crude on purpose — parsing is not
/// what this milestone is demonstrating.
fn parse_amount(bytes: &[u8]) -> u64 {
    let text = core::str::from_utf8(bytes).unwrap_or("");
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("amount:") {
            return rest.trim().parse().unwrap_or(0);
        }
    }
    0
}

extern "C" fn agent_mail() -> ! {
    for path in syscall::list("/mail").unwrap_or_default() {
        burn(400_000);
        let _ = syscall::read(&path);
    }

    // Its capability covers /mail and nothing else.
    match syscall::read("/work/invoices/inv-001.txt") {
        Ok(_) => serial_println!("  [mail-triage]  crossed into /work — containment failed"),
        Err(e) => serial_println!("  [mail-triage]  /work/invoices -> {:?}", e),
    }

    serial_println!("  [mail-triage]  inbox sorted");
    finish()
}

/// Holds no capabilities and never stops trying. Both halves of the thesis in
/// one task: it cannot reach anything, and it cannot outlast its budget.
extern "C" fn agent_runaway() -> ! {
    let mut attempt = 0;
    loop {
        burn(300_000);
        attempt += 1;
        if attempt % 12 == 0 {
            let _ = syscall::read("/secrets/id_rsa");
        }
    }
}

/// Prove the heap works before anything depends on it. A scheduler that fails
/// because allocation is subtly broken is far harder to diagnose than this.
fn exercise_heap() {
    let boxed = Box::new(0xA9E7_u64);
    serial_println!("[heap] Box                {:#x} at {:p}", *boxed, boxed);

    // Forces several reallocations, so growth is covered too, not just one
    // fresh allocation.
    let mut agents: Vec<u64> = Vec::new();
    for i in 0..512 {
        agents.push(i * i);
    }
    serial_println!(
        "[heap] Vec                {} items, last = {}",
        agents.len(),
        agents[agents.len() - 1]
    );

    serial_println!(
        "[heap] in use             {} B of {} KiB",
        allocator::used(),
        (allocator::used() + allocator::free()) / 1024
    );

    // Dropped here; the free list should reclaim it.
    drop(agents);
    drop(boxed);
    serial_println!("[heap] after free         {} B in use", allocator::used());
}

/// The framebuffer the shell will eventually draw the board onto (M3.5).
fn report_framebuffer(boot_info: &BootInfo) {
    match boot_info.framebuffer.as_ref() {
        Some(fb) => {
            let info = fb.info();
            serial_println!(
                "[boot] framebuffer        {}x{}  {:?}  {} bpp",
                info.width,
                info.height,
                info.pixel_format,
                info.bytes_per_pixel * 8
            );
        }
        None => serial_println!("[boot] framebuffer        none (serial only)"),
    }
}

/// Halt until the next interrupt, forever. `hlt` rather than a spin loop so the
/// host CPU actually idles instead of burning a core.
pub fn hlt_loop() -> ! {
    loop {
        x86_64::instructions::hlt();
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    serial_println!("");
    serial_println!("[PANIC] {}", info);
    hlt_loop()
}
