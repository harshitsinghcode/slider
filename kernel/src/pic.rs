//! Programmable Interrupt Controller and timer.
//!
//! Everything so far has been *exceptions* — the CPU interrupting itself
//! because something went wrong. This is the first **hardware** interrupt: a
//! device interrupting the CPU because time passed.
//!
//! That distinction is the whole basis of preemption. Without a timer the
//! kernel only regains control when a task voluntarily hands it back, and a
//! task that refuses to yield runs forever. Slider cannot allow that — an
//! agent must not be able to outlast its own kill switch — so the timer is a
//! correctness requirement here, not a scheduling nicety.

use pic8259::ChainedPics;
use spin::Mutex;

/// The 8259 defaults to vectors 0-15, which collide with CPU exceptions
/// (vector 8 is double fault). Remap above the 32 reserved vectors.
pub const PIC_1_OFFSET: u8 = 32;
pub const PIC_2_OFFSET: u8 = PIC_1_OFFSET + 8;

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
pub enum Irq {
    Timer = PIC_1_OFFSET,
    Keyboard,
}

impl Irq {
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn as_usize(self) -> usize {
        usize::from(self.as_u8())
    }
}

pub static PICS: Mutex<ChainedPics> =
    Mutex::new(unsafe { ChainedPics::new(PIC_1_OFFSET, PIC_2_OFFSET) });

/// Timer ticks per second. 100 Hz gives a 10 ms scheduling quantum — coarse
/// enough to stay cheap, fine enough that budget accounting means something.
pub const TICK_HZ: u32 = 100;

/// The PIT counts down from a divisor at a fixed 1.193182 MHz.
const PIT_BASE_FREQUENCY: u32 = 1_193_182;
const PIT_CHANNEL_0: u16 = 0x40;
const PIT_COMMAND: u16 = 0x43;

pub fn init() {
    unsafe {
        PICS.lock().initialize();
    }
    set_timer_frequency(TICK_HZ);
}

/// Program channel 0 in "rate generator" mode so it fires repeatedly.
fn set_timer_frequency(hz: u32) {
    use x86_64::instructions::port::Port;

    let divisor = PIT_BASE_FREQUENCY / hz;

    let mut command: Port<u8> = Port::new(PIT_COMMAND);
    let mut channel: Port<u8> = Port::new(PIT_CHANNEL_0);

    unsafe {
        // 0b00_11_010_0: channel 0, lo+hi byte, mode 2, binary.
        command.write(0b0011_0100u8);
        channel.write((divisor & 0xFF) as u8);
        channel.write((divisor >> 8) as u8);
    }
}

/// Tell the PIC the interrupt was handled. Skip this and it never delivers
/// that line again — the system silently stops ticking.
pub fn end_of_interrupt(irq: Irq) {
    unsafe {
        PICS.lock().notify_end_of_interrupt(irq.as_u8());
    }
}
