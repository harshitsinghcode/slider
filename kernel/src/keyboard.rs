//! PS/2 keyboard.
//!
//! The first input device, and the second hardware interrupt after the timer.
//! Slider's UI is keyboard-driven by design (DESIGN.md §6) — a mouse would pull
//! the interface toward a half-built window manager.
//!
//! The prompt line lives here rather than in the shell because there is no
//! shell yet; M8 moves it to userspace, where it belongs.

use crate::console::{self, ACCENT, FG};
use alloc::string::String;
use lazy_static::lazy_static;
use pc_keyboard::layouts::Us104Key;
use pc_keyboard::{DecodedKey, HandleControl, Keyboard, ScancodeSet1};
use spin::Mutex;

lazy_static! {
    static ref KEYBOARD: Mutex<Keyboard<Us104Key, ScancodeSet1>> = Mutex::new(Keyboard::new(
        ScancodeSet1::new(),
        Us104Key,
        // Ctrl+letter should reach the kernel as a key, not be folded into a
        // control character we would have to decode again.
        HandleControl::Ignore,
    ));
}

/// What the user has typed but not yet submitted.
static LINE: Mutex<String> = Mutex::new(String::new());

/// Where on screen the prompt is drawn. Set once the board has been laid out.
static PROMPT_ROW: Mutex<usize> = Mutex::new(0);

pub fn set_prompt_row(row: usize) {
    *PROMPT_ROW.lock() = row;
    redraw_prompt();
}

/// Called from the IRQ1 handler with one byte from the controller.
pub fn handle_scancode(scancode: u8) {
    let mut keyboard = KEYBOARD.lock();

    let Ok(Some(event)) = keyboard.add_byte(scancode) else {
        return;
    };
    let Some(key) = keyboard.process_keyevent(event) else {
        return;
    };

    // Released before drawing: the redraw path takes the console lock, and
    // holding two locks in different orders elsewhere invites a deadlock.
    drop(keyboard);

    match key {
        DecodedKey::Unicode('\n') => {
            let mut line = LINE.lock();
            let submitted = line.clone();
            line.clear();
            drop(line);
            on_submit(&submitted);
        }
        DecodedKey::Unicode('\u{8}') => {
            LINE.lock().pop();
            redraw_prompt();
        }
        DecodedKey::Unicode(c) if !c.is_control() => {
            LINE.lock().push(c);
            redraw_prompt();
        }
        _ => {}
    }
}

/// Nothing to dispatch to yet. Once the intent bus exists (M7) this is where a
/// typed goal turns into a spawned agent.
fn on_submit(line: &str) {
    let row = *PROMPT_ROW.lock();

    console::with(|c| {
        c.set_cursor(0, row + 2);
        c.clear_to_end_of_line();
    });

    if line.is_empty() {
        redraw_prompt();
        return;
    }

    crate::serial_println!("[input] {}", line);
    console::with(|c| {
        c.set_cursor(2, row + 2);
        c.set_color(console::DIM);
        use core::fmt::Write;
        let _ = write!(c, "queued: \"{}\"  (no agent spawner until M7)", line);
    });

    redraw_prompt();
}

fn redraw_prompt() {
    let row = *PROMPT_ROW.lock();
    let line = LINE.lock();

    console::with(|c| {
        use core::fmt::Write;
        c.set_cursor(0, row);
        c.clear_to_end_of_line();
        c.set_color(ACCENT);
        let _ = write!(c, "  >_ ");
        c.set_color(FG);
        let _ = write!(c, "{}", line.as_str());
        // Block cursor, so it is obvious the machine is listening.
        c.draw_cursor();
    });
}
