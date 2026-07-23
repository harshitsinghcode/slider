//! COM1 serial output.
//!
//! Everything the kernel says before the framebuffer exists (M3.5) goes here.
//! QEMU is launched with `-serial stdio`, so this lands in the terminal.

use core::fmt::{self, Write};
use lazy_static::lazy_static;
use spin::Mutex;
use uart_16550::SerialPort;

lazy_static! {
    static ref COM1: Mutex<SerialPort> = {
        // 0x3F8 is the first serial port on every PC-compatible machine.
        let mut port = unsafe { SerialPort::new(0x3F8) };
        port.init();
        Mutex::new(port)
    };
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use x86_64::instructions::interrupts;

    // An interrupt handler that also prints would deadlock on the lock we are
    // about to take, so keep interrupts off for the duration.
    interrupts::without_interrupts(|| {
        COM1.lock()
            .write_fmt(args)
            .expect("serial write failed");
    });
}

#[macro_export]
macro_rules! serial_print {
    ($($arg:tt)*) => {
        $crate::serial::_print(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! serial_println {
    ()                 => { $crate::serial_print!("\n") };
    ($fmt:expr)        => { $crate::serial_print!(concat!($fmt, "\n")) };
    ($fmt:expr, $($arg:tt)*) => {
        $crate::serial_print!(concat!($fmt, "\n"), $($arg)*)
    };
}
