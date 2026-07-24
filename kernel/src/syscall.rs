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
