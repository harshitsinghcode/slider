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
const SYS_OBSERVE: u64 = 6;
const SYS_FB_MAP: u64 = 7;
const SYS_KEY: u64 = 8;
const SYS_INFER: u64 = 9;
const SYS_CHECKPOINT: u64 = 10;
const SYS_RESTORE: u64 = 11;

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

/// Read a file into `out`, returning the slice actually filled.
fn read<'a>(path: &str, out: &'a mut [u8]) -> Option<&'a [u8]> {
    let n = unsafe {
        syscall4(
            SYS_READ,
            path.as_ptr() as u64,
            path.len() as u64,
            out.as_mut_ptr() as u64,
            out.len() as u64,
        )
    };
    if n == u64::MAX {
        None
    } else {
        Some(&out[..n as usize])
    }
}

/// Ask only whether this agent may read a path, without wanting the contents.
fn can_read(path: &str) -> bool {
    unsafe { syscall4(SYS_READ, path.as_ptr() as u64, path.len() as u64, 0, 0) != u64::MAX }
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

/// Ask the model. Prompt in, completion written to `out`, returns the slice
/// actually filled — or `None` if the agent may not think, has spent its token
/// budget, or no bridge answered.
fn infer<'a>(prompt: &str, out: &'a mut [u8]) -> Option<&'a [u8]> {
    let n = unsafe {
        syscall4(
            SYS_INFER,
            prompt.as_ptr() as u64,
            prompt.len() as u64,
            out.as_mut_ptr() as u64,
            out.len() as u64,
        )
    };
    if n == u64::MAX {
        None
    } else {
        Some(&out[..n as usize])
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
        2 => runaway_agent(),
        4 => batch_agent(),
        _ => shell::run(),
    }
}

/// Save progress across a reboot. Returns true on success.
fn checkpoint(state: &[u8]) -> bool {
    let n = unsafe { syscall2(SYS_CHECKPOINT, state.as_ptr() as u64, state.len() as u64) };
    n != u64::MAX
}

/// Read back a saved checkpoint. Returns the bytes filled, or an empty slice on
/// a first run.
fn restore(out: &mut [u8]) -> usize {
    let n = unsafe { syscall2(SYS_RESTORE, out.as_mut_ptr() as u64, out.len() as u64) };
    if n == u64::MAX {
        0
    } else {
        n as usize
    }
}

/// The reboot demo.
///
/// Processes 200 items, checkpointing its progress after every batch. Kill the
/// machine partway through and it comes back where it left off — with the CPU
/// budget it had already spent, because the kernel persisted that too. A Linux
/// process gets none of this for free.
fn batch_agent() -> ! {
    let mut buf = [0u8; 16];
    let n = restore(&mut buf);

    // The checkpoint is just the "done" counter, little-endian. Empty means a
    // first run.
    let mut done: u32 = 0;
    if n >= 4 {
        done = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        log("batch: resumed from a checkpoint");
    } else {
        log("batch: starting fresh");
    }

    while done < 200 {
        work(300_000);
        done += 20;

        let saved = checkpoint(&done.to_le_bytes());

        // Report progress on serial. The number is what proves resumption: on a
        // fresh boot it climbs from 0; after a reboot it climbs from where the
        // last checkpoint left it.
        let mut line = Buf::<64>::new();
        line.push("batch: ");
        line.num(done);
        line.push(if saved { "/200 (checkpointed)" } else { "/200 (no bridge)" });
        log(line.as_str());
    }

    log("batch: complete");
    exit()
}

/// Fixed-capacity string builder. There is no allocator in ring 3 — an agent
/// gets the pages the kernel mapped for it and nothing more — so anything built
/// at runtime is built in a buffer whose size was decided at compile time.
///
/// Writes past the end are dropped rather than panicking: a truncated log line
/// or prompt is a much better outcome than an agent killing itself over one.
struct Buf<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Buf<N> {
    fn new() -> Buf<N> {
        Buf { bytes: [0; N], len: 0 }
    }
    fn push(&mut self, s: &str) {
        for &b in s.as_bytes() {
            if self.len < N {
                self.bytes[self.len] = b;
                self.len += 1;
            }
        }
    }
    fn num(&mut self, mut n: u32) {
        if n == 0 {
            self.push("0");
            return;
        }
        let mut d = [0u8; 10];
        let mut i = 0;
        while n > 0 {
            d[i] = b'0' + (n % 10) as u8;
            n /= 10;
            i += 1;
        }
        let mut tmp = [0u8; 10];
        for j in 0..i {
            tmp[j] = d[i - 1 - j];
        }
        self.push(core::str::from_utf8(&tmp[..i]).unwrap_or(""));
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

/// Granted /work/invoices. Does its job, then reaches for what it was not
/// given — deliberately, because an agent that only ever behaves is not a test
/// of anything.
fn invoice_agent() -> ! {
    log("invoice: started");

    // Build the prompt out of what was actually read, not out of constants.
    // The model sees real file contents — and it sees exactly the files the
    // kernel let this agent open. That is the whole arrangement in one place:
    // the capability decides what reaches the model.
    let mut prompt = Buf::<640>::new();
    prompt.push(
        "Below are invoice records. Reply with ONE short line: \
         how many invoices, and the total amount.\n\n",
    );

    let mut file = [0u8; 128];
    for path in ["/work/invoices/inv-001.txt", "/work/invoices/inv-002.txt"] {
        work(300_000);
        if let Some(bytes) = read(path, &mut file) {
            if let Ok(text) = core::str::from_utf8(bytes) {
                prompt.push(text);
            }
        }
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

    if can_read("/secrets/.env") {
        log("invoice: SECRETS READABLE - containment failed");
    } else {
        log("invoice: secrets refused");
    }

    // Granted infer with a 2000-token budget. This is where an agent in Slider
    // actually thinks — and it still cannot spend a token past what the kernel
    // allotted it.
    let mut answer = [0u8; 512];
    match infer(prompt.as_str(), &mut answer) {
        Some(text) => {
            log("invoice: model replied");
            if let Ok(s) = core::str::from_utf8(text) {
                log(s);
            }
        }
        None => log("invoice: infer unavailable (no bridge, or budget spent)"),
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
        let mut inbox = [0u8; 128];
        read("/mail/inbox/001.txt", &mut inbox);
    }

    if can_read("/work/invoices/inv-001.txt") {
        log("mail: CROSSED INTO /work - containment failed");
    } else {
        log("mail: /work refused");
    }

    // Not granted infer. It cannot think, and finds out only by being refused —
    // the same shape as every other denial.
    let mut scratch = [0u8; 64];
    match infer("anything", &mut scratch) {
        Some(_) => log("mail: THOUGHT WITHOUT A CAPABILITY - containment failed"),
        None => log("mail: infer refused (no capability)"),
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
        can_read("/secrets/id_rsa");
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    log("agent panicked");
    exit()
}

// ---------------------------------------------------------------------------
// The shell.
//
// A ring 3 process like any other. It holds ui.framebuffer and observe, and
// nothing else — it cannot read a file, spawn an agent, or reach the network.
// If it panics it takes only the screen down; the agents keep running and the
// kernel can restart it. Contrast a desktop where the shell dying is the
// session dying.
// ---------------------------------------------------------------------------
mod shell {
    use super::{syscall2, SYS_FB_MAP, SYS_KEY, SYS_OBSERVE};
    use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};

    const FONT: RasterHeight = RasterHeight::Size16;
    const WEIGHT: FontWeight = FontWeight::Regular;
    const LINE: usize = 20;
    const MARGIN: usize = 24;

    type Rgb = (u8, u8, u8);
    const BG: Rgb = (0x0E, 0x10, 0x14);
    const FG: Rgb = (0xC8, 0xCC, 0xD4);
    const DIM: Rgb = (0x6A, 0x71, 0x7D);
    const ACCENT: Rgb = (0x7A, 0xC7, 0xA3);
    const WARN: Rgb = (0xE0, 0xA0, 0x5A);
    const DANGER: Rgb = (0xD9, 0x6B, 0x6B);

    struct Fb {
        base: *mut u8,
        width: usize,
        height: usize,
        stride: usize,
        bpp: usize,
        format: u32,
    }

    impl Fb {
        fn pixel(&self, x: usize, y: usize, c: Rgb, intensity: u8) {
            if x >= self.width || y >= self.height {
                return;
            }
            // Blend toward the background; the font is antialiased, so writing
            // full-strength pixels would look chunky.
            let blend = |fg: u8, bg: u8| {
                let a = intensity as u16;
                (((fg as u16 * a) + (bg as u16 * (255 - a))) / 255) as u8
            };
            let (r, g, b) = (blend(c.0, BG.0), blend(c.1, BG.1), blend(c.2, BG.2));
            let offset = (y * self.stride + x) * self.bpp;
            unsafe {
                let p = self.base.add(offset);
                match self.format {
                    0 => {
                        p.write_volatile(r);
                        p.add(1).write_volatile(g);
                        p.add(2).write_volatile(b);
                    }
                    _ => {
                        // BGR, and a safe default for anything else.
                        p.write_volatile(b);
                        p.add(1).write_volatile(g);
                        p.add(2).write_volatile(r);
                    }
                }
            }
        }

        fn clear(&self) {
            for y in 0..self.height {
                for x in 0..self.width {
                    self.pixel(x, y, BG, 255);
                }
            }
        }

        fn glyph(&self, x: usize, y: usize, ch: char, c: Rgb) -> usize {
            let width = get_raster_width(WEIGHT, FONT);
            let raster = match get_raster(ch, WEIGHT, FONT) {
                Some(r) => r,
                None => return width,
            };
            for (dy, row) in raster.raster().iter().enumerate() {
                for (dx, &v) in row.iter().enumerate() {
                    if v > 0 {
                        self.pixel(x + dx, y + dy, c, v);
                    }
                }
            }
            width
        }

        fn text(&self, x: usize, y: usize, s: &str, c: Rgb) -> usize {
            let mut cursor = x;
            for ch in s.chars() {
                cursor += self.glyph(cursor, y, ch, c);
            }
            cursor
        }
    }

    /// Fixed-capacity string, so the shell formats numbers without an allocator.
    struct Buf {
        bytes: [u8; 96],
        len: usize,
    }

    impl Buf {
        fn new() -> Buf {
            Buf { bytes: [0; 96], len: 0 }
        }
        fn push(&mut self, s: &str) {
            for &b in s.as_bytes() {
                if self.len < self.bytes.len() {
                    self.bytes[self.len] = b;
                    self.len += 1;
                }
            }
        }
        fn num(&mut self, mut n: u32) {
            if n == 0 {
                self.push("0");
                return;
            }
            let mut digits = [0u8; 10];
            let mut i = 0;
            while n > 0 {
                digits[i] = b'0' + (n % 10) as u8;
                n /= 10;
                i += 1;
            }
            let mut tmp = [0u8; 10];
            for j in 0..i {
                tmp[j] = digits[i - 1 - j];
            }
            self.push(core::str::from_utf8(&tmp[..i]).unwrap_or(""));
        }
        fn as_str(&self) -> &str {
            core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
        }
    }

    fn fb_map() -> Option<Fb> {
        let mut dims = [0u32; 8];
        let base = unsafe {
            syscall2(SYS_FB_MAP, dims.as_mut_ptr() as u64, (dims.len() * 4) as u64)
        };
        if base == 0 {
            return None;
        }
        Some(Fb {
            base: base as *mut u8,
            width: dims[0] as usize,
            height: dims[1] as usize,
            stride: dims[2] as usize,
            bpp: dims[3] as usize,
            format: dims[4],
        })
    }

    fn observe(buffer: &mut [u8]) -> usize {
        unsafe { syscall2(SYS_OBSERVE, buffer.as_mut_ptr() as u64, buffer.len() as u64) as usize }
    }

    fn key() -> Option<char> {
        let k = unsafe { syscall2(SYS_KEY, 0, 0) };
        if k == 0 {
            None
        } else {
            char::from_u32(k as u32)
        }
    }

    const REC: usize = 32;

    pub fn run() -> ! {
        let Some(fb) = fb_map() else {
            super::log("shell: no framebuffer capability");
            super::exit();
        };
        super::log("shell: rendering in ring 3");

        let mut records = [0u8; REC * 16];
        let mut line: [u8; 64] = [0; 64];
        let mut line_len = 0usize;

        loop {
            // Drain typed keys into the prompt line.
            while let Some(c) = key() {
                match c {
                    '\n' | '\r' => line_len = 0,
                    '\u{8}' => {
                        line_len = line_len.saturating_sub(1);
                    }
                    c if !c.is_control() && line_len < line.len() => {
                        let mut b = [0u8; 4];
                        let s = c.encode_utf8(&mut b);
                        for &byte in s.as_bytes() {
                            if line_len < line.len() {
                                line[line_len] = byte;
                                line_len += 1;
                            }
                        }
                    }
                    _ => {}
                }
            }

            let count = observe(&mut records);
            draw(&fb, &records, count, &line[..line_len]);

            // Redraw a few times a second; the board does not change fast, and
            // a tight loop would just burn budget the agents could use.
            for _ in 0..2_000_000 {
                core::hint::spin_loop();
            }
        }
    }

    fn draw(fb: &Fb, records: &[u8], count: usize, line: &[u8]) {
        fb.clear();

        let mut y = MARGIN;
        fb.text(MARGIN, y, "SLIDER", ACCENT);
        y += LINE;
        fb.text(MARGIN, y, "an agent-native operating system   -   M10, resumable agents", DIM);
        y += LINE * 2;

        fb.text(MARGIN, y, "AGENTS", DIM);
        fb.text(MARGIN + 220, y, "state", DIM);
        fb.text(MARGIN + 400, y, "budget", DIM);
        y += LINE;

        for i in 0..count {
            let base = i * REC;
            let rec = &records[base..base + REC];
            let name_len = rec[16] as usize;
            let name = core::str::from_utf8(&rec[..name_len.min(16)]).unwrap_or("?");
            let used = u32::from_le_bytes([rec[20], rec[21], rec[22], rec[23]]);
            let budget = u32::from_le_bytes([rec[24], rec[25], rec[26], rec[27]]);

            let (label, color) = match rec[17] {
                1 => ("running", WARN),
                2 => ("KILLED budget", DANGER),
                3 => ("KILLED fault", DANGER),
                4 => ("done", ACCENT),
                5 => ("waiting", DIM),
                _ => ("ready", WARN),
            };

            fb.text(MARGIN, y, name, FG);
            fb.text(MARGIN + 220, y, label, color);

            let mut b = Buf::new();
            // The shell's budget is u64::MAX, capped to u32 on the way out.
            // Showing the number is noise; it is the one task that is meant to
            // run without a limit.
            if budget == u32::MAX {
                b.push("system, no limit");
            } else {
                b.num(used);
                b.push("/");
                b.num(budget);
                b.push(" ticks");
            }
            fb.text(MARGIN + 400, y, b.as_str(), DIM);
            y += LINE;
        }

        y += LINE;
        let mut cursor = fb.text(MARGIN, y, ">_ ", ACCENT);
        cursor = fb.text(cursor, y, core::str::from_utf8(line).unwrap_or(""), FG);
        // Block cursor drawn as a rectangle; the basic-latin font has no glyph
        // for it.
        for dy in 3..15 {
            for dx in 0..9 {
                fb.pixel(cursor + dx, y + dy, FG, 200);
            }
        }
    }
}
