//! Transport to the host bridge, over COM2.
//!
//! Slider carries no model. `infer()` writes one line to the host and reads one
//! back — request and response, framed as tab-separated fields on a second
//! serial port. The bridge on the other end turns that into a call to Ollama,
//! Bedrock, or a mock, and returns the completion with a token count.
//!
//! This is the bridge-first strategy made concrete (DESIGN.md §5.1): a real
//! virtio-serial driver would replace the port below and change nothing above
//! it. A plain 16550 UART is enough to prove the path.
//!
//! The read is bounded. If no bridge is connected — the common case for anyone
//! who just wants to watch the OS boot — infer times out and the agent is told
//! so, rather than the machine hanging forever waiting for an answer that is
//! not coming.

use alloc::string::String;
use alloc::vec::Vec;
use spin::Mutex;
use x86_64::instructions::port::Port;

const COM2: u16 = 0x2F8;

/// Spins before falling back to idling. A mock or cached answer arrives in
/// microseconds, and paying a full timer tick for it would be silly.
const FAST_SPINS: u64 = 200_000;

/// Idle wake-ups to wait after that. Each is one interrupt — at 100 Hz, about
/// 10 ms — so this is roughly two minutes. Generous, because a local model on a
/// cold cache genuinely takes that long, and the system stays responsive
/// throughout.
const IDLE_WAKEUPS: u64 = 12_000;

/// Cap on a single reply.
///
/// Not just tidiness. On a machine with no COM2 at all — a browser emulator, or
/// real hardware without a second UART — reads of an unmapped port return 0xFF.
/// The status register then always looks "data ready" and the data register
/// always yields 0xFF, which is not a newline, so an uncapped loop would append
/// forever and exhaust the heap. The bound turns absent hardware into an
/// ordinary timeout.
const MAX_LINE: usize = 8192;

/// One infer in flight on the wire at a time. Two agents' requests interleaved
/// on the same byte stream would corrupt both.
static WIRE: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy)]
pub enum InferError {
    /// No response within the timeout — most likely no bridge is connected.
    Timeout,
    /// The bridge answered, but with an error (backend down, quota, …).
    Bridge,
    /// The response did not parse.
    Malformed,
}

pub struct Completion {
    pub text: String,
    pub tokens: u64,
}

/// Set up COM2. Standard 16550 init: 38400 8N1, FIFO on, interrupts off (this
/// path polls).
pub fn init() {
    unsafe {
        let mut line_ctrl: Port<u8> = Port::new(COM2 + 3);
        let mut int_enable: Port<u8> = Port::new(COM2 + 1);
        let mut divisor_lo: Port<u8> = Port::new(COM2);
        let mut divisor_hi: Port<u8> = Port::new(COM2 + 1);
        let mut fifo_ctrl: Port<u8> = Port::new(COM2 + 2);
        let mut modem_ctrl: Port<u8> = Port::new(COM2 + 4);

        int_enable.write(0x00);
        line_ctrl.write(0x80); // DLAB: divisor next
        divisor_lo.write(0x03); // 115200 / 3 = 38400 baud
        divisor_hi.write(0x00);
        line_ctrl.write(0x03); // 8 bits, no parity, one stop
        fifo_ctrl.write(0xC7); // enable + clear FIFOs, 14-byte threshold
        modem_ctrl.write(0x0B); // DTR, RTS, OUT2
    }
}

/// Send a prompt, wait for the completion.
pub fn infer(agent: &str, prompt: &str, token_budget: u64) -> Result<Completion, InferError> {
    // Request: I \t agent \t budget \t prompt, one line.
    let mut line = String::from("I\t");
    line.push_str(agent);
    line.push('\t');
    push_u64(&mut line, token_budget);
    line.push('\t');
    escape_into(&mut line, prompt);

    let response = transact(&line).ok_or(InferError::Timeout)?;
    parse_response(&response)
}

/// Persist an agent's checkpoint value on the host. The value is opaque here —
/// the kernel decides its shape (progress plus budget); the bridge is a dumb
/// blob store keyed by agent name.
///
/// Returns false on any failure. A missed checkpoint is not fatal: the agent
/// re-does a little work, which is the whole point of checkpointing often.
pub fn save(agent: &str, value: &str) -> bool {
    let mut line = String::from("S\t");
    line.push_str(agent);
    line.push('\t');
    escape_into(&mut line, value);

    matches!(transact(&line).as_deref(), Some(r) if r.starts_with("O"))
}

/// Read back an agent's checkpoint, or `None` if there is none — a first run,
/// or a fresh agent with no history.
pub fn load(agent: &str) -> Option<String> {
    let mut line = String::from("L\t");
    line.push_str(agent);

    let response = transact(&line)?;
    // Reply: D \t value  (found), or  D  (nothing stored).
    let mut fields = response.splitn(2, '\t');
    match fields.next() {
        Some("D") => fields.next().filter(|v| !v.is_empty()).map(unescape),
        _ => None,
    }
}

/// One request, one reply, with the wire held for the round trip. Two agents'
/// traffic interleaved on the same byte stream would corrupt both.
///
/// The task is flagged as host-waiting for the duration, which stops the timer
/// charging it for the host's latency and — more importantly — stops the
/// scheduler killing it mid-round-trip while it holds this lock.
fn transact(request: &str) -> Option<String> {
    let _guard = WIRE.lock();

    set_host_wait(true);
    let mut line = String::from(request);
    line.push('\n');
    write_line(&line);
    let response = read_line();
    set_host_wait(false);

    response
}

/// The scheduler lock must be released before `read_line` re-enables
/// interrupts, or the timer handler deadlocks against us on it.
fn set_host_wait(waiting: bool) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        crate::sched::SCHEDULER.lock().set_host_wait(waiting);
    });
}

fn write_line(line: &str) {
    let mut data: Port<u8> = Port::new(COM2);
    let mut status: Port<u8> = Port::new(COM2 + 5);

    for byte in line.bytes() {
        unsafe {
            // Wait for the transmit holding register to empty (LSR bit 5).
            while status.read() & 0x20 == 0 {
                core::hint::spin_loop();
            }
            data.write(byte);
        }
    }
}

/// Read until newline, or give up. Returns the line without the newline.
///
/// Spins briefly, then idles with interrupts enabled. That second part matters:
/// `syscall` masks IF on entry (see SFMASK in userspace.rs), so a naive spin
/// here would hold the CPU with the timer switched off for as long as the model
/// took to answer — freezing every other agent and stopping the shell
/// redrawing. Three seconds of thinking would look like three seconds of a
/// hung machine.
///
/// `sti; hlt` instead parks the CPU, lets the timer fire, and lets the
/// scheduler run everyone else while the host works.
fn read_line() -> Option<String> {
    use x86_64::instructions::interrupts;

    let mut data: Port<u8> = Port::new(COM2);
    let mut status: Port<u8> = Port::new(COM2 + 5);

    let mut bytes: Vec<u8> = Vec::new();
    let mut spins: u64 = 0;
    let mut idles: u64 = 0;

    loop {
        if unsafe { status.read() & 0x01 != 0 } {
            let byte = unsafe { data.read() };
            if byte == b'\n' {
                return String::from_utf8(bytes).ok();
            }
            if bytes.len() >= MAX_LINE {
                return None;
            }
            if byte != b'\r' {
                bytes.push(byte);
            }
            spins = 0;
            idles = 0;
            continue;
        }

        if spins < FAST_SPINS {
            spins += 1;
            core::hint::spin_loop();
            continue;
        }

        idles += 1;
        if idles > IDLE_WAKEUPS {
            return None;
        }

        // Atomic sti+hlt: enabling and halting separately would let an
        // interrupt land in between and leave the CPU halted until the next
        // one. Interrupts go back off on wake so the caller's invariant holds.
        interrupts::enable_and_hlt();
        interrupts::disable();
    }
}

/// Response: O \t tokens \t text  (ok), or  E \t message  (error).
fn parse_response(line: &str) -> Result<Completion, InferError> {
    let mut fields = line.splitn(3, '\t');
    match fields.next() {
        Some("O") => {
            let tokens = fields.next().and_then(parse_u64).ok_or(InferError::Malformed)?;
            let text = fields.next().ok_or(InferError::Malformed)?;
            Ok(Completion {
                text: unescape(text),
                tokens,
            })
        }
        Some("E") => Err(InferError::Bridge),
        _ => Err(InferError::Malformed),
    }
}

/// Escape the field separators so a prompt with newlines or tabs survives the
/// wire. Reversed by `unescape`.
fn escape_into(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn push_u64(out: &mut String, mut n: u64) {
    if n == 0 {
        out.push('0');
        return;
    }
    let mut digits = [0u8; 20];
    let mut i = 0;
    while n > 0 {
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        i += 1;
    }
    while i > 0 {
        i -= 1;
        out.push(digits[i] as char);
    }
}

fn parse_u64(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut n: u64 = 0;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(n)
}
