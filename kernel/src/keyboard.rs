//! PS/2 keyboard.
//!
//! The first input device, and the second hardware interrupt after the timer.
//! Slider's UI is keyboard-driven by design (DESIGN.md §6) — a mouse would pull
//! the interface toward a half-built window manager.
//!
//! The interrupt only *decodes* keys and drops them in a queue. Drawing the
//! prompt used to happen here, but once the shell moved to ring 3 (M8) that
//! became its job: the kernel has no business touching pixels the shell owns.
//! An agent reads keys with SYS_KEY.

use alloc::collections::VecDeque;
use lazy_static::lazy_static;
use pc_keyboard::layouts::Us104Key;
use pc_keyboard::{DecodedKey, HandleControl, Keyboard, ScancodeSet1};
use spin::Mutex;

lazy_static! {
    static ref KEYBOARD: Mutex<Keyboard<Us104Key, ScancodeSet1>> = Mutex::new(Keyboard::new(
        ScancodeSet1::new(),
        Us104Key,
        HandleControl::Ignore,
    ));
}

/// Bounded: a burst of typing while nothing reads should drop the oldest keys,
/// not grow without limit.
const QUEUE_LIMIT: usize = 64;

static KEYS: Mutex<VecDeque<char>> = Mutex::new(VecDeque::new());

/// Called from the IRQ1 handler with one byte from the controller.
pub fn handle_scancode(scancode: u8) {
    let mut keyboard = KEYBOARD.lock();

    let Ok(Some(event)) = keyboard.add_byte(scancode) else {
        return;
    };
    let Some(DecodedKey::Unicode(c)) = keyboard.process_keyevent(event) else {
        return;
    };
    drop(keyboard);

    let mut keys = KEYS.lock();
    if keys.len() >= QUEUE_LIMIT {
        keys.pop_front();
    }
    keys.push_back(c);
}

/// Next key, or `None`. The `char` is returned as its `u32` scalar by SYS_KEY.
pub fn pop_key() -> Option<u32> {
    KEYS.lock().pop_front().map(u32::from)
}
