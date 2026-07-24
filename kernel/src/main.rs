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
mod gdt;
mod interrupts;
mod memory;
mod pic;
mod sched;
mod serial;
mod task;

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
    // Nothing here mutates boot info; downgrading keeps the borrow simple.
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

    pic::init();
    serial_println!("[boot] pic + timer        ok  ({} Hz)", pic::TICK_HZ);

    run_agents()
}

/// Three agents on one CPU, to show the thing Slider is actually for.
///
/// `runaway` never stops on its own — it is the agent stuck retrying a
/// malformed input at 2am. Nothing in its code yields, checks a flag, or
/// cooperates. It is stopped anyway, because the decision is not its to make.
fn run_agents() -> ! {
    use x86_64::instructions::interrupts;

    interrupts::without_interrupts(|| {
        let mut s = sched::SCHEDULER.lock();
        s.bootstrap("kernel");
        s.spawn("invoice-sum", agent_invoice, 400);
        s.spawn("mail-triage", agent_mail, 400);
        s.spawn("runaway", agent_runaway, 40);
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

    serial_println!("");
    serial_println!("[boot] M3 complete — idle");
    serial_println!("       next: M3.5 framebuffer + keyboard");
    serial_println!("");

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
    let mut done = 0;
    while done < 200 {
        burn(400_000);
        done += 40;
        serial_println!("  [invoice-sum]  {}/200 files", done);
    }
    serial_println!("  [invoice-sum]  summary written");
    finish()
}

extern "C" fn agent_mail() -> ! {
    for pass in 1..=4 {
        burn(500_000);
        serial_println!("  [mail-triage]  pass {}/4", pass);
    }
    serial_println!("  [mail-triage]  inbox sorted");
    finish()
}

/// The whole point. No exit condition, no yield, no cooperation.
extern "C" fn agent_runaway() -> ! {
    let mut attempt = 0;
    loop {
        burn(300_000);
        attempt += 1;
        if attempt % 10 == 0 {
            serial_println!("  [runaway]      retry #{} (never stops)", attempt);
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
