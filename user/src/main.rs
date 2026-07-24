//! A Slider agent, compiled as a real ring 3 program.
//!
//! Nothing here is privileged and nothing here is trusted. It cannot execute a
//! single instruction the kernel did not permit, and every effect it has on the
//! world goes through `syscall`. Its whole authority is the capability set it
//! was handed at spawn time — which it cannot read, extend, or refuse.
//!
//! Built separately from the kernel and shipped in the boot image as a ramdisk.

#![no_std]
#![no_main]

use core::panic::PanicInfo;

const SYS_LOG: u64 = 0;
const SYS_READ: u64 = 1;
const SYS_EXIT: u64 = 2;

/// The only way out.
///
/// `syscall` clobbers RCX and R11 — the CPU puts the return address in one and
/// the saved flags in the other — so both are declared clobbered. The fourth
/// argument travels in R10 rather than RCX for the same reason.
#[inline(always)]
unsafe fn syscall2(number: u64, a0: u64, a1: u64) -> u64 {
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number => ret,
            in("rdi") a0,
            in("rsi") a1,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn log(message: &str) {
    unsafe {
        syscall2(SYS_LOG, message.as_ptr() as u64, message.len() as u64);
    }
}

fn read(path: &str) -> Option<u64> {
    let n = unsafe { syscall2(SYS_READ, path.as_ptr() as u64, path.len() as u64) };
    if n == u64::MAX {
        None
    } else {
        Some(n)
    }
}

fn exit() -> ! {
    unsafe {
        syscall2(SYS_EXIT, 0, 0);
    }
    // The kernel does not return from exit, but the compiler wants a diverging
    // path regardless.
    loop {
        core::hint::spin_loop();
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    log("agent started from ELF");

    match read("/work/invoices/inv-001.txt") {
        Some(n) => {
            if n > 0 {
                log("read granted file: ok");
            }
        }
        None => log("read granted file: FAILED"),
    }

    // Not granted. The kernel refuses without the agent being able to tell
    // whether the file exists at all.
    match read("/secrets/.env") {
        Some(_) => log("SECRETS READABLE - containment failed"),
        None => log("secrets refused, as expected"),
    }

    // No syscall, no permission asked: reach straight into the kernel heap.
    // Nothing in this program is checked by the kernel here — the page tables
    // are the check, and they are not negotiable from ring 3.
    log("now reading kernel heap directly");
    unsafe {
        core::ptr::read_volatile(0x4444_4444_0000 as *const u64);
    }

    // If this ever prints, ring 3 is containing nothing.
    log("STILL ALIVE - NOT CONTAINED");

    exit()
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    log("agent panicked");
    exit()
}
