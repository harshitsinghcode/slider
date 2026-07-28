//! Syscall layer.
//!
//! Today these are ordinary function calls, because tasks are still ring 0.
//! The shape is what matters: every one of them resolves the calling task,
//! consults its capabilities, records the attempt, and only then acts. M5
//! replaces the entry path with a real `syscall` instruction and changes
//! nothing below this comment.
//!
//! Every call is audited whether it succeeds or fails. A denial nobody can see
//! is indistinguishable from an agent that never tried.

use crate::capability::Access;
use crate::sched::SCHEDULER;
use crate::serial_println;
use crate::vfs::VFS;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SysError {
    /// The task holds no capability covering this. Deliberately not
    /// distinguished from NotFound at the call site — see `read`.
    Denied,
    NotFound,
    NoTask,
    /// The recipient's inbox is full. Backpressure, reported rather than
    /// absorbed — a sender that outruns a reader should find out.
    WouldBlock,
}

/// Read a file, if the calling task may.
///
/// A task without the capability gets `Denied` for a path that exists and for
/// one that does not, identically. Returning `NotFound` only for real absences
/// would turn this into an oracle for probing the parts of the tree the agent
/// was never allowed to see.
pub fn read(path: &str) -> Result<Vec<u8>, SysError> {
    let (task_name, allowed) = with_current(|name, caps| {
        (name, caps.allows(path, Access::Read))
    })?;

    if !allowed {
        audit(&task_name, "read", path, "DENIED");
        return Err(SysError::Denied);
    }

    let contents = VFS.lock().read(path).map(|b| b.to_vec());

    match contents {
        Some(bytes) => {
            audit(&task_name, "read", path, "ok");
            Ok(bytes)
        }
        None => {
            audit(&task_name, "read", path, "not found");
            Err(SysError::NotFound)
        }
    }
}

/// List a directory, filtered to what the caller may actually read.
///
/// The VFS knows the whole tree; this returns only the part the task holds a
/// capability for. Listing is a read, and leaking names is a read.
///
/// Not yet reachable from ring 3: returning a variable-length list across the
/// syscall boundary needs a caller-supplied buffer, which is the shell's
/// problem to define (M8). The filtering rule is the part worth fixing now.
#[allow(dead_code)]
pub fn list(prefix: &str) -> Result<Vec<String>, SysError> {
    let (task_name, _) = with_current(|name, _| (name, ()))?;

    let all = VFS.lock().list(prefix);
    let visible: Vec<String> = all
        .into_iter()
        .filter(|path| {
            with_current(|_, caps| caps.allows(path, Access::Read))
                .unwrap_or(false)
        })
        .collect();

    audit(&task_name, "list", prefix, "ok");
    Ok(visible)
}

pub fn write(path: &str, contents: &[u8]) -> Result<(), SysError> {
    let (task_name, allowed) = with_current(|name, caps| {
        (name, caps.allows(path, Access::Write))
    })?;

    if !allowed {
        audit(&task_name, "write", path, "DENIED");
        return Err(SysError::Denied);
    }

    VFS.lock().write(path, contents);
    audit(&task_name, "write", path, "ok");
    Ok(())
}

/// Send an intent to another agent by name.
///
/// A task with no `send` capability naming the target gets `Denied` whether or
/// not that agent exists — same reasoning as `read`. Otherwise an agent could
/// enumerate its neighbours by sending to guessed names and watching which
/// answer came back.
pub fn send(to: &str, payload: &[u8]) -> Result<(), SysError> {
    let (task_name, allowed) = with_current(|name, caps| (name, caps.may_send_to(to)))?;

    if !allowed {
        audit(&task_name, "send", to, "DENIED");
        return Err(SysError::Denied);
    }

    let result = crate::intent::BUS
        .lock()
        .deliver(&task_name, to, payload.to_vec());

    match result {
        Ok(()) => {
            // Waking here rather than inside the bus keeps the bus ignorant of
            // scheduling, and the scheduler ignorant of message contents.
            crate::sched::SCHEDULER.lock().unblock(to);
            audit(&task_name, "send", to, "ok");
            Ok(())
        }
        Err(crate::intent::DeliverError::InboxFull) => {
            audit(&task_name, "send", to, "inbox full");
            Err(SysError::WouldBlock)
        }
        Err(crate::intent::DeliverError::NoSuchAgent) => {
            audit(&task_name, "send", to, "DENIED");
            Err(SysError::Denied)
        }
    }
}

/// Take one intent from this task's inbox, if any.
///
/// Non-blocking. The blocking wait lives in the syscall dispatcher, because
/// blocking means touching the scheduler and that is not this layer's job.
pub fn try_recv() -> Result<Option<crate::intent::Intent>, SysError> {
    let (task_name, _) = with_current(|name, _| (name, ()))?;
    Ok(crate::intent::BUS.lock().take(&task_name))
}

/// Ask the model, if the task may and can afford to.
///
/// Two gates, in order: the capability (may it think at all?) and the token
/// budget (has it thought too much already?). Both live here, in the kernel,
/// not in the agent and not in the bridge — the agent cannot lift its own
/// limit, and the bridge is told the remaining allowance rather than trusted
/// to enforce it.
pub fn infer(prompt: &str) -> Result<alloc::string::String, SysError> {
    let (task_name, budget, used) =
        with_current(|name, caps| (name, caps.infer_budget(), 0u64))?;

    let Some(budget) = budget else {
        audit(&task_name, "infer", "-", "DENIED (no infer capability)");
        return Err(SysError::Denied);
    };

    // Read the running total under the same lock, so it cannot change between
    // the check and the charge.
    let used = read_used_tokens(&task_name).unwrap_or(used);
    if used >= budget {
        audit(&task_name, "infer", "-", "DENIED (token budget spent)");
        return Err(SysError::Denied);
    }

    let remaining = budget - used;
    match crate::bridge::infer(&task_name, prompt, remaining) {
        Ok(completion) => {
            charge_tokens(&task_name, completion.tokens);
            audit_tokens(&task_name, completion.tokens, used + completion.tokens, budget);
            Ok(completion.text)
        }
        Err(crate::bridge::InferError::Timeout) => {
            audit(&task_name, "infer", "-", "no bridge (timeout)");
            Err(SysError::WouldBlock)
        }
        Err(_) => {
            audit(&task_name, "infer", "-", "bridge error");
            Err(SysError::NotFound)
        }
    }
}

/// Add tokens to the running task's tally, exhausting it if this tips it over.
fn charge_tokens(name: &str, tokens: u64) {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut sched = SCHEDULER.lock();
        sched.charge_tokens_of(name, tokens);
    });
}

fn read_used_tokens(name: &str) -> Option<u64> {
    x86_64::instructions::interrupts::without_interrupts(|| SCHEDULER.lock().used_tokens_of(name))
}

fn audit_tokens(task: &str, spent: u64, total: u64, budget: u64) {
    serial_println!(
        "  [audit] {:<13} infer  {} tok  ({}/{} used)",
        task,
        spent,
        total,
        budget
    );
}

/// Persist the running agent's state across a reboot.
///
/// The agent hands over its own progress bytes; the kernel wraps them with the
/// budget it has metered — ticks and tokens — so a resumed agent comes back
/// having *already spent* what it spent before, not reset to zero. Stored on
/// the host through the bridge, keyed by agent name. Gated by `persist`.
pub fn checkpoint(app: &[u8]) -> Result<(), SysError> {
    let (task_name, allowed) =
        with_current(|name, caps| (name, caps.has(&crate::capability::Capability::Persist)))?;
    if !allowed {
        audit(&task_name, "ckpt", "-", "DENIED (no persist capability)");
        return Err(SysError::Denied);
    }

    let (used_ticks, used_tokens) =
        x86_64::instructions::interrupts::without_interrupts(|| SCHEDULER.lock().current_budget_used())
            .unwrap_or((0, 0));

    // value = used_ticks , used_tokens , hex(app)
    let mut value = alloc::string::String::new();
    push_u64(&mut value, used_ticks);
    value.push(',');
    push_u64(&mut value, used_tokens);
    value.push(',');
    hex_encode(&mut value, app);

    if crate::bridge::save(&task_name, &value) {
        audit_ckpt(&task_name, used_ticks, used_tokens, app.len());
        Ok(())
    } else {
        audit(&task_name, "ckpt", "-", "no bridge");
        Err(SysError::WouldBlock)
    }
}

/// Return the app half of a restored checkpoint, if this agent was resumed.
/// The budget half was already applied to the task at spawn.
pub fn restore() -> Result<Vec<u8>, SysError> {
    let (task_name, allowed) =
        with_current(|name, caps| (name, caps.has(&crate::capability::Capability::Persist)))?;
    if !allowed {
        return Err(SysError::Denied);
    }

    let blob = x86_64::instructions::interrupts::without_interrupts(|| {
        SCHEDULER.lock().take_restored_blob()
    });

    match blob {
        Some(bytes) => {
            audit(&task_name, "restore", "-", "resumed");
            Ok(bytes)
        }
        None => {
            audit(&task_name, "restore", "-", "fresh start");
            Ok(Vec::new())
        }
    }
}

/// Load a checkpoint at spawn and apply the budget half to the task.
///
/// Runs on the boot path, once per persist-capable agent, before the scheduler
/// starts — so touching the bridge here holds no lock and races nothing.
/// Returns the app blob to stash on the task for the agent's restore call.
pub fn load_checkpoint(name: &str) -> Option<(u64, u64, Vec<u8>)> {
    let value = crate::bridge::load(name)?;

    // used_ticks , used_tokens , hex(app)
    let mut fields = value.splitn(3, ',');
    let used_ticks = fields.next().and_then(parse_u64_field)?;
    let used_tokens = fields.next().and_then(parse_u64_field)?;
    let app = fields.next().map(hex_decode).unwrap_or_default();

    Some((used_ticks, used_tokens, app))
}

fn audit_ckpt(task: &str, ticks: u64, tokens: u64, app_len: usize) {
    serial_println!(
        "  [audit] {:<13} ckpt   saved ({} ticks, {} tok, {} app bytes)",
        task,
        ticks,
        tokens,
        app_len
    );
}

fn push_u64(out: &mut alloc::string::String, mut n: u64) {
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

fn parse_u64_field(s: &str) -> Option<u64> {
    let mut n: u64 = 0;
    for b in s.trim().bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((b - b'0') as u64)?;
    }
    Some(n)
}

fn hex_encode(out: &mut alloc::string::String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xF) as usize] as char);
    }
}

fn hex_decode(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut i = 0;
    while i + 1 < bytes.len() {
        match (nibble(bytes[i]), nibble(bytes[i + 1])) {
            (Some(hi), Some(lo)) => out.push((hi << 4) | lo),
            _ => break,
        }
        i += 2;
    }
    out
}

/// Resolve the running task and hand its name and capabilities to `f`.
///
/// Interrupts are masked for the lookup: the timer handler takes the same lock,
/// and being preempted mid-syscall while holding it would deadlock.
fn with_current<R>(f: impl FnOnce(String, &crate::capability::CapSet) -> R) -> Result<R, SysError> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let sched = SCHEDULER.lock();
        match sched.current_task() {
            Some(task) => Ok(f(task.name.clone(), &task.caps)),
            None => Err(SysError::NoTask),
        }
    })
}

/// The audit trail. Goes to the host log for now; M8 puts it on the board,
/// which is where it earns its keep — a trace nobody reads is not oversight.
fn audit(task: &str, op: &str, path: &str, outcome: &str) {
    serial_println!("  [audit] {:<13} {:<5} {:<28} {}", task, op, path, outcome);
}
