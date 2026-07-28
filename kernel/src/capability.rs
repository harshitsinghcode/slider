//! Capabilities.
//!
//! The rule is that a task has **no ambient authority**. It cannot act because
//! of who it is; it acts only by presenting a capability it was given. Anything
//! it holds no capability for does not merely fail — it is not addressable.
//!
//! Note what is absent: there is no `Net` capability meaning "the internet",
//! and no `Fs` meaning "the disk". Grants name a prefix or a host, because a
//! capability coarse enough to be convenient is not a capability at all — it is
//! a permission bit, which is what every other system already has.
//!
//! **Not yet enforceable.** Tasks still run in ring 0, so one could bypass the
//! syscall layer and touch the VFS directly. The check below is real, the
//! *containment* is not, until M5 puts agents in ring 3 where the only way out
//! is through the syscall gate.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

#[derive(Debug, Clone)]
// Infer and Net are declared ahead of their enforcement points (M9 and the
// bridge). Keeping them here fixes the vocabulary now, so the grant syntax
// does not get invented twice.
#[allow(dead_code)]
pub enum Capability {
    /// Read anything under this path prefix.
    FsRead(String),
    /// Write anything under this path prefix.
    FsWrite(String),
    /// Send intents to exactly one agent, by name.
    ///
    /// Not "may use IPC". Being able to talk to *something* is not a
    /// meaningful permission; being able to talk to `mail-triage` is.
    Send(String),
    /// Call `infer()`, bounded by tokens. Enforced from M9.
    Infer { max_tokens: u64 },
    /// Reach exactly one host. Enforced when the bridge lands.
    Net(String),
    /// Checkpoint and restore across a reboot. The agent's durable identity —
    /// progress, budget spent — lives in a store it reaches only through this.
    Persist,
    /// Read the scheduler's view of every agent. The shell needs this to draw
    /// the board; almost nothing else should have it.
    Observe,
    /// Map the framebuffer and draw. Held by the shell alone — the whole point
    /// of one screen is that only one thing owns the pixels.
    Framebuffer,
}

impl Capability {
    pub fn fs_read(prefix: &str) -> Capability {
        Capability::FsRead(prefix.to_string())
    }

    pub fn fs_write(prefix: &str) -> Capability {
        Capability::FsWrite(prefix.to_string())
    }

    pub fn send(agent: &str) -> Capability {
        Capability::Send(agent.to_string())
    }

    pub fn infer(max_tokens: u64) -> Capability {
        Capability::Infer { max_tokens }
    }

    pub const fn persist() -> Capability {
        Capability::Persist
    }

    fn authorizes(&self, path: &str, access: Access) -> bool {
        match (self, access) {
            (Capability::FsRead(prefix), Access::Read) => path.starts_with(prefix.as_str()),
            (Capability::FsWrite(prefix), Access::Write) => path.starts_with(prefix.as_str()),
            _ => false,
        }
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Capability::FsRead(p) => write!(f, "fs.read:{p}"),
            Capability::FsWrite(p) => write!(f, "fs.write:{p}"),
            Capability::Send(a) => write!(f, "send:{a}"),
            Capability::Infer { max_tokens } => write!(f, "infer:{max_tokens}tok"),
            Capability::Net(host) => write!(f, "net:{host}"),
            Capability::Persist => write!(f, "persist"),
            Capability::Observe => write!(f, "observe"),
            Capability::Framebuffer => write!(f, "ui.framebuffer"),
        }
    }
}

/// Everything one task may do. Empty by default — a task granted nothing can
/// do nothing, which is the correct starting point.
#[derive(Default)]
pub struct CapSet {
    caps: Vec<Capability>,
}

impl CapSet {
    pub fn new() -> CapSet {
        CapSet { caps: Vec::new() }
    }

    pub fn with(mut self, cap: Capability) -> CapSet {
        self.caps.push(cap);
        self
    }

    pub fn allows(&self, path: &str, access: Access) -> bool {
        self.caps.iter().any(|c| c.authorizes(path, access))
    }

    /// Exact match, not a prefix. `mail` must not reach `mail-archive`.
    pub fn may_send_to(&self, agent: &str) -> bool {
        self.caps
            .iter()
            .any(|c| matches!(c, Capability::Send(target) if target == agent))
    }

    pub fn has(&self, cap: &Capability) -> bool {
        self.caps.iter().any(|c| core::mem::discriminant(c) == core::mem::discriminant(cap))
    }

    /// The agent's inference token allowance, if it holds an `infer`
    /// capability at all. `None` means it may not think — which is a real
    /// state, not an oversight: an agent that only moves files never should.
    pub fn infer_budget(&self) -> Option<u64> {
        self.caps.iter().find_map(|c| match c {
            Capability::Infer { max_tokens } => Some(*max_tokens),
            _ => None,
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = &Capability> {
        self.caps.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.caps.is_empty()
    }
}
