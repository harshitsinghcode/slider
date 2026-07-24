//! Slider — an agent-native operating system.
//!
//! M0: boots.
//! M1: serial logging, GDT/TSS, IDT, panic handler.
//!
//! Next: M2 paging + heap, then M3 the scheduler — which is where Slider stops
//! being a toy kernel, because the scheduler is where budget enforcement and
//! the kill switch live. See DESIGN.md.

#![no_std]
#![no_main]
// Interrupt handlers use a special calling convention the CPU requires. Still
// unstable, so the kernel opts into it explicitly.
#![feature(abi_x86_interrupt)]

mod gdt;
mod interrupts;
mod serial;

use bootloader_api::config::{BootloaderConfig, Mapping};
use bootloader_api::{entry_point, BootInfo};
use core::panic::PanicInfo;

/// Ask the bootloader to map all physical memory at a fixed offset. M2 needs
/// this to build page tables — the frame allocator has to be able to touch
/// arbitrary physical frames.
const BOOT_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.mappings.physical_memory = Some(Mapping::Dynamic);
    config
};

entry_point!(kernel_main, config = &BOOT_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    serial_println!("");
    serial_println!("   ▄▄▄  SLIDER");
    serial_println!("         an agent-native operating system");
    serial_println!("         v{}  ·  M1", env!("CARGO_PKG_VERSION"));
    serial_println!("");

    gdt::init();
    serial_println!("[boot] gdt + tss          ok");

    interrupts::init();
    serial_println!("[boot] idt                ok");

    // Prove the IDT is actually installed: this traps, the handler prints, and
    // execution returns here. If the machine reboots instead, the IDT is wrong.
    x86_64::instructions::interrupts::int3();
    serial_println!("[boot] trap roundtrip     ok");

    report_memory(boot_info);
    report_framebuffer(boot_info);

    serial_println!("");
    serial_println!("[boot] M1 complete — idle");
    serial_println!("       next: M2 paging + heap");
    serial_println!("");

    hlt_loop()
}

/// The regions M2's frame allocator will draw from.
fn report_memory(boot_info: &BootInfo) {
    use bootloader_api::info::MemoryRegionKind;

    let mut usable_bytes = 0u64;
    let mut usable_regions = 0usize;

    for region in boot_info.memory_regions.iter() {
        if region.kind == MemoryRegionKind::Usable {
            usable_bytes += region.end - region.start;
            usable_regions += 1;
        }
    }

    serial_println!(
        "[boot] memory             {} MiB usable in {} regions",
        usable_bytes / (1024 * 1024),
        usable_regions
    );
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
