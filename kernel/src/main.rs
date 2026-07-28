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
mod bridge;
mod capability;
mod elf;
mod gdt;
mod intent;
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
    // Record where the pixels are and how to read them. The kernel does not
    // draw at all anymore — the shell owns the screen from ring 3 (M8) — so all
    // that is needed here is enough to hand the shell the same physical frames.
    if let Some(fb) = boot_info.framebuffer.as_ref() {
        use bootloader_api::info::PixelFormat;
        let info = fb.info();
        userspace::set_fb_meta(userspace::FbMeta {
            kernel_virt: fb.buffer().as_ptr() as u64,
            len: info.byte_len,
            width: info.width as u32,
            height: info.height as u32,
            stride: info.stride as u32,
            bytes_per_pixel: info.bytes_per_pixel as u32,
            format: match info.pixel_format {
                PixelFormat::Rgb => 0,
                PixelFormat::Bgr => 1,
                _ => 2,
            },
        });
    }

    // Nothing after this mutates boot info; downgrading keeps borrows simple.
    let boot_info: &'static BootInfo = boot_info;

    serial_println!("");
    serial_println!("   ▄▄▄  SLIDER");
    serial_println!("         an agent-native operating system");
    serial_println!("         v{}  ·  M10", env!("CARGO_PKG_VERSION"));
    serial_println!("");

    gdt::init();
    serial_println!("[boot] gdt + tss          ok");

    interrupts::init();
    serial_println!("[boot] idt                ok");

    // Prove the IDT is actually installed: this traps, the handler returns, and
    // execution continues. If the machine reboots instead, the IDT is wrong.
    x86_64::instructions::interrupts::int3();
    serial_println!("[boot] trap roundtrip     ok");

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

    vfs::populate();
    serial_println!("[boot] vfs                ok");

    userspace::init_syscall();
    serial_println!("[boot] syscall gate       ok");

    bridge::init();
    serial_println!("[boot] bridge (com2)      ok");

    // The agent arrives as a ramdisk beside the kernel — an ELF the kernel
    // parses, not code linked into it.
    let ramdisk = boot_info.ramdisk_addr.into_option().map(|addr| unsafe {
        core::slice::from_raw_parts(addr as *const u8, boot_info.ramdisk_len as usize)
    });

    let Some(image) = ramdisk else {
        serial_println!("[boot] ramdisk            none — nothing to run");
        hlt_loop()
    };
    serial_println!("[boot] ramdisk            {} bytes", image.len());

    run_agents(
        image,
        &mut mapper,
        &mut frame_allocator,
        VirtAddr::new(physical_memory_offset),
    )
}

/// Bring up the shell and the demo agents, all in ring 3, then idle.
///
/// The shell is spawned first and never exits: it is an ordinary agent that
/// happens to hold `ui.framebuffer` and `observe`. It draws the board the
/// kernel used to draw — the UI has left the kernel entirely. If it panics it
/// takes the screen with it and nothing else; the agents keep running.
///
/// `runaway` never stops on its own — the agent stuck retrying a malformed
/// input at 2am. It is stopped anyway, because the decision is not its to make.
fn run_agents(
    image: &[u8],
    kernel_mapper: &mut memory::KernelMapper,
    frame_allocator: &mut memory::BootInfoFrameAllocator,
    physical_memory_offset: VirtAddr,
) -> ! {
    use capability::{CapSet, Capability};
    use x86_64::instructions::interrupts;

    serial_println!("");

    // Task 0 is the kernel itself, adopted so the scheduler has somewhere to
    // switch from and somewhere to fall back to.
    interrupts::without_interrupts(|| sched::SCHEDULER.lock().bootstrap("kernel"));

    // The shell. u64::MAX ticks because it is meant to outlive every agent, and
    // ui.framebuffer + observe and nothing else — it cannot touch a file, spawn
    // anything, or reach the network.
    spawn_shell(
        image,
        kernel_mapper,
        frame_allocator,
        physical_memory_offset,
    );

    // Note what each agent is *not* given. invoice-sum can read its invoices
    // and write its output, and that is the whole of its authority — /secrets
    // is not denied to it, it is unreachable. runaway is granted nothing.
    let specs: [(&str, u64, u64, CapSet); 4] = [
        (
            "invoice-sum",
            0,
            400,
            CapSet::new()
                .with(Capability::fs_read("/work/invoices"))
                .with(Capability::fs_write("/work/out"))
                .with(Capability::send("mail-triage"))
                .with(Capability::infer(2000)),
        ),
        (
            "mail-triage",
            1,
            400,
            CapSet::new().with(Capability::fs_read("/mail")),
        ),
        ("runaway", 2, 40, CapSet::new()),
        // The reboot demo. A long tick budget, because it is meant to be stopped
        // by the machine going down, not by running out of CPU. `persist` lets
        // it checkpoint and come back.
        ("batch", 4, 100_000, CapSet::new().with(Capability::persist())),
    ];

    for (name, role, budget, caps) in specs {
        let mut space = memory::AddressSpace::new(frame_allocator, physical_memory_offset);
        let (entry, stack) = {
            let mut mapper = space.mapper();
            userspace::load_program(image, &mut mapper, frame_allocator, physical_memory_offset)
        };
        let persistent = caps.has(&Capability::Persist);
        interrupts::without_interrupts(move || {
            sched::SCHEDULER
                .lock()
                .spawn_user(name, space, entry, stack, role, budget, caps)
        });

        // Restore before the scheduler starts, so a resumed agent is already
        // carrying its old budget the first time it runs. Only persist-capable
        // agents touch the bridge here, so a normal boot without one pays no
        // per-agent timeout.
        if persistent {
            if let Some((ticks, tokens, blob)) = syscall::load_checkpoint(name) {
                serial_println!(
                    "[boot] restored {}       {} ticks, {} tokens, {} app bytes",
                    name,
                    ticks,
                    tokens,
                    blob.len()
                );
                interrupts::without_interrupts(|| {
                    sched::SCHEDULER.lock().restore_into(name, ticks, tokens, blob)
                });
            }
        }
    }

    interrupts::without_interrupts(|| sched::SCHEDULER.lock().start());

    serial_println!("");
    serial_println!("[boot] M10 complete — agents resume across reboot, budget and all");
    serial_println!("       the roadmap in DESIGN.md is done");
    serial_println!("");
    serial_println!("[sched] shell + agents running — preemption on");
    serial_println!("");

    // Nothing runs until this line: the timer is the only thing that can take
    // the CPU away from a task.
    interrupts::enable();

    // The shell runs forever, so this never returns. The kernel is now just the
    // idle task, woken only to switch between ring 3 tasks.
    hlt_loop()
}

/// Spawn the shell: its own address space, the framebuffer mapped into it, and
/// role 3 so the agent binary runs its shell path.
fn spawn_shell(
    image: &[u8],
    kernel_mapper: &mut memory::KernelMapper,
    frame_allocator: &mut memory::BootInfoFrameAllocator,
    physical_memory_offset: VirtAddr,
) {
    use capability::{CapSet, Capability};
    use x86_64::instructions::interrupts;

    let mut space = memory::AddressSpace::new(frame_allocator, physical_memory_offset);

    let (entry, stack) = {
        let mut mapper = space.mapper();
        let program =
            userspace::load_program(image, &mut mapper, frame_allocator, physical_memory_offset);

        // Give this address space a second view of the framebuffer, in the
        // user half, USER_ACCESSIBLE. The kernel mapper translates its pages to
        // physical frames; the shell mapper points at the same ones.
        if let Some(meta) = userspace::fb_meta() {
            userspace::map_framebuffer_into(&mut mapper, &*kernel_mapper, frame_allocator, &meta);
        }

        program
    };

    let caps = CapSet::new()
        .with(Capability::Framebuffer)
        .with(Capability::Observe);

    interrupts::without_interrupts(move || {
        sched::SCHEDULER
            .lock()
            .spawn_user("shell", space, entry, stack, 3, u64::MAX, caps)
    });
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
