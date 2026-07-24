//! The intent bus.
//!
//! Unix IPC moves bytes between file descriptors and leaves meaning to
//! convention. Here a message is an **intent**: it names its sender, its
//! recipient, and carries a payload the kernel routes but does not interpret.
//!
//! The reason for making it a kernel object rather than a shared buffer is the
//! same reason capabilities are: an agent must not be able to reach another
//! agent it was not introduced to. Two agents with a shared page need no
//! permission to talk. Two agents on this bus need `intent.send` naming the
//! other, and the kernel is the one holding the address book.
//!
//! Delivery is by name rather than by task id. An agent never learns the id of
//! anything, which keeps it from probing for neighbours it was not told about.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

/// Bounded, so a fast sender cannot exhaust kernel memory by filling the inbox
/// of an agent that never reads. Backpressure is reported, not absorbed.
const INBOX_LIMIT: usize = 16;

pub struct Intent {
    pub from: String,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverError {
    /// No agent by that name. Deliberately indistinguishable from a refusal at
    /// the syscall layer — see the note there.
    NoSuchAgent,
    InboxFull,
}

pub static BUS: Mutex<Bus> = Mutex::new(Bus::new());

pub struct Bus {
    /// Name → inbox. The name is the address; ids never leave the kernel.
    inboxes: BTreeMap<String, VecDeque<Intent>>,
}

impl Bus {
    pub const fn new() -> Bus {
        Bus {
            inboxes: BTreeMap::new(),
        }
    }

    /// Give an agent an address. Without this it can send but never receive.
    pub fn register(&mut self, name: &str) {
        self.inboxes.insert(name.to_string(), VecDeque::new());
    }

    pub fn deliver(&mut self, from: &str, to: &str, payload: Vec<u8>) -> Result<(), DeliverError> {
        let inbox = self.inboxes.get_mut(to).ok_or(DeliverError::NoSuchAgent)?;

        if inbox.len() >= INBOX_LIMIT {
            return Err(DeliverError::InboxFull);
        }

        inbox.push_back(Intent {
            from: from.to_string(),
            payload,
        });
        Ok(())
    }

    pub fn take(&mut self, name: &str) -> Option<Intent> {
        self.inboxes.get_mut(name)?.pop_front()
    }
}
