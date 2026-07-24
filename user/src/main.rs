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
const SYS_WRITE: u64 = 3;
const SYS_SEND: u64 = 4;
const SYS_RECV: u64 = 5;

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

/// Four-argument form. The fourth travels in R10, not RCX — the `syscall`
/// instruction overwrites RCX with the return address.
#[inline(always)]
unsafe fn syscall4(number: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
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

fn write(path: &str, contents: &[u8]) -> bool {
    let n = unsafe {
        syscall4(
            SYS_WRITE,
            path.as_ptr() as u64,
            path.len() as u64,
            contents.as_ptr() as u64,
            contents.len() as u64,
        )
    };
    n != u64::MAX
}

fn send(to: &str, payload: &[u8]) -> bool {
    let n = unsafe {
        syscall4(
            SYS_SEND,
            to.as_ptr() as u64,
            to.len() as u64,
            payload.as_ptr() as u64,
            payload.len() as u64,
        )
    };
    n != u64::MAX
}

/// Block until an intent arrives.
///
/// The kernel frames it as `[sender_len][sender][payload]`, so the sender is
/// known without a second call — nothing can change in between.
fn recv(buffer: &mut [u8]) -> Option<(&str, &[u8])> {
    let n = unsafe { syscall2(SYS_RECV, buffer.as_mut_ptr() as u64, buffer.len() as u64) };
    if n == u64::MAX || n == 0 {
        return None;
    }

    let n = n as usize;
    let sender_len = buffer[0] as usize;
    if 1 + sender_len > n {
        return None;
    }

    let sender = core::str::from_utf8(&buffer[1..1 + sender_len]).ok()?;
    Some((sender, &buffer[1 + sender_len..n]))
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

/// Spin long enough to be preempted a few times.
fn work(rounds: u64) {
    for i in 0..rounds {
        core::hint::black_box(i);
    }
}

/// One binary, three roles. The kernel passes the role in RDI; the agent
/// cannot choose it, and cannot infer anything about the others.
#[no_mangle]
pub extern "C" fn _start(role: u64) -> ! {
    match role {
        0 => invoice_agent(),
        1 => mail_agent(),
        _ => runaway_agent(),
    }
}

/// Granted /work/invoices. Does its job, then reaches for what it was not
/// given — deliberately, because an agent that only ever behaves is not a test
/// of anything.
fn invoice_agent() -> ! {
    log("invoice: started");

    for _ in 0..3 {
        work(400_000);
        read("/work/invoices/inv-001.txt");
        read("/work/invoices/inv-002.txt");
    }

    // Granted fs.write on /work/out, and nothing else.
    if write("/work/out/summary.txt", b"invoices: 2\ntotal: 60500\n") {
        log("invoice: summary written");
    }

    // Not granted: one directory across.
    if write("/work/invoices/forged.txt", b"tampered") {
        log("invoice: WROTE OUTSIDE ITS GRANT - containment failed");
    } else {
        log("invoice: write outside grant refused");
    }

    match read("/secrets/.env") {
        Some(_) => log("invoice: SECRETS READABLE - containment failed"),
        None => log("invoice: secrets refused"),
    }

    // Granted send:mail-triage, and nothing else. It cannot address any other
    // agent, and cannot discover that any other agent exists.
    if send("mail-triage", b"total=60500") {
        log("invoice: handed the total to mail-triage");
    }

    // Not granted. runaway is running, but as far as this agent can tell it
    // does not exist.
    if send("runaway", b"psst") {
        log("invoice: REACHED AN AGENT IT WAS NOT INTRODUCED TO");
    } else {
        log("invoice: cannot address runaway");
    }

    log("invoice: done");
    exit()
}

/// Granted /mail only. Crosses into another agent's territory and is refused.
fn mail_agent() -> ! {
    log("mail: started");

    for _ in 0..3 {
        work(400_000);
        read("/mail/inbox/001.txt");
    }

    match read("/work/invoices/inv-001.txt") {
        Some(_) => log("mail: CROSSED INTO /work - containment failed"),
        None => log("mail: /work refused"),
    }

    // Blocks here. Costs nothing while waiting: the kernel parks the task and
    // stops charging it, so a slow partner does not eat this agent's budget.
    log("mail: waiting for an intent");
    let mut buffer = [0u8; 128];
    if let Some((sender, payload)) = recv(&mut buffer) {
        log("mail: got an intent from");
        log(sender);
        if let Ok(text) = core::str::from_utf8(payload) {
            log(text);
        }
    }

    log("mail: done");
    exit()
}

/// Granted nothing, and never stops. Reaches for the kernel itself.
fn runaway_agent() -> ! {
    log("runaway: started, will not stop on its own");

    // No syscall, no permission asked: straight into the kernel heap. Nothing
    // in this program is checked here — the page tables are the check, and
    // they are not negotiable from ring 3.
    unsafe {
        core::ptr::read_volatile(0x4444_4444_0000 as *const u64);
    }

    // If this ever runs, ring 3 is containing nothing.
    log("runaway: STILL ALIVE - NOT CONTAINED");

    loop {
        work(300_000);
        read("/secrets/id_rsa");
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    log("agent panicked");
    exit()
}
