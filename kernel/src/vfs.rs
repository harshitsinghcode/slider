//! A minimal in-memory file tree.
//!
//! Exists so capabilities have something real to guard. There is no disk driver
//! yet and no filesystem on disk — those arrive in the native storage phase
//! (DESIGN.md §7). Until then this stands in, and the syscall layer above it
//! will not change when a real one lands.
//!
//! Deliberately flat: a `BTreeMap` from absolute path to contents. Directories
//! are implied by path prefixes, which is all the capability checks need.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use spin::Mutex;

pub static VFS: Mutex<Vfs> = Mutex::new(Vfs::new());

pub struct Vfs {
    files: BTreeMap<String, Vec<u8>>,
}

impl Vfs {
    pub const fn new() -> Vfs {
        Vfs {
            files: BTreeMap::new(),
        }
    }

    pub fn write(&mut self, path: &str, contents: &[u8]) {
        self.files.insert(path.to_string(), contents.to_vec());
    }

    pub fn read(&self, path: &str) -> Option<&[u8]> {
        self.files.get(path).map(|v| v.as_slice())
    }

    /// Paths under `prefix`. Note this returns everything present, not
    /// everything the caller may see — filtering by capability is the
    /// syscall layer's job, and keeping that separation honest matters.
    pub fn list(&self, prefix: &str) -> Vec<String> {
        self.files
            .keys()
            .filter(|p| p.starts_with(prefix))
            .cloned()
            .collect()
    }
}

/// Seed a tree that makes the capability model visible: work the agents are
/// meant to touch, and secrets they are not.
pub fn populate() {
    let mut vfs = VFS.lock();

    vfs.write(
        "/work/invoices/inv-001.txt",
        b"client: Acme Pvt Ltd\namount: 42000\n",
    );
    vfs.write(
        "/work/invoices/inv-002.txt",
        b"client: Blueline\namount: 18500\n",
    );
    vfs.write("/mail/inbox/001.txt", b"subject: Invoice overdue\n");

    // Never granted to any agent. Present precisely so a denial can be shown
    // rather than asserted.
    vfs.write("/secrets/.env", b"AWS_SECRET_ACCESS_KEY=hunter2\n");
    vfs.write("/secrets/id_rsa", b"-----BEGIN OPENSSH PRIVATE KEY-----\n");
}
