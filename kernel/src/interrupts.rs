//! Interrupt Descriptor Table.
//!
//! M1 only wires up CPU exceptions, so the machine reports faults instead of
//! silently rebooting. Hardware interrupts (timer, keyboard) arrive at M3/M3.5
//! — the timer is what makes the scheduler preemptive, which is what makes the
//! kill switch real.

use crate::pic::{self, Irq};
use crate::{gdt, sched, serial_println};
use lazy_static::lazy_static;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode};

lazy_static! {
    static ref IDT: InterruptDescriptorTable = {
        let mut idt = InterruptDescriptorTable::new();

        idt.breakpoint.set_handler_fn(breakpoint_handler);
        idt.page_fault.set_handler_fn(page_fault_handler);
        idt.general_protection_fault.set_handler_fn(gpf_handler);

        unsafe {
            idt.double_fault
                .set_handler_fn(double_fault_handler)
                .set_stack_index(gdt::DOUBLE_FAULT_IST_INDEX);
        }

        idt[Irq::Timer.as_u8()].set_handler_fn(timer_handler);
        idt[Irq::Keyboard.as_u8()].set_handler_fn(keyboard_handler);

        idt
    };
}

pub fn init() {
    IDT.load();
}

/// The heartbeat. Preemption, budget accounting and the kill switch all happen
/// inside this handler, which is exactly why a task cannot escape them: it
/// arrives without the task's cooperation and cannot be masked from ring 3.
extern "x86-interrupt" fn timer_handler(_frame: InterruptStackFrame) {
    // Acknowledge first. If the switch below never returns to this task, an
    // un-acknowledged PIC would stop delivering timer interrupts entirely.
    pic::end_of_interrupt(Irq::Timer);

    // The guard is dropped at the end of this statement, before the switch.
    // Holding the scheduler lock across a stack swap would deadlock the next
    // task to reach for it.
    let decision = sched::SCHEDULER.lock().tick();

    if let Some(switch) = decision {
        unsafe { sched::perform(switch) };
    }
}

extern "x86-interrupt" fn keyboard_handler(_frame: InterruptStackFrame) {
    use x86_64::instructions::port::Port;

    // The controller latches one byte at 0x60 and will not raise IRQ1 again
    // until it is read, so this must happen even if nothing wants the key.
    let mut port: Port<u8> = Port::new(0x60);
    let scancode: u8 = unsafe { port.read() };

    crate::keyboard::handle_scancode(scancode);

    pic::end_of_interrupt(Irq::Keyboard);
}

/// `int3`. Harmless — used at boot to prove the IDT is live, so keep it to one
/// line; the full frame dump is noise on every successful boot.
extern "x86-interrupt" fn breakpoint_handler(frame: InterruptStackFrame) {
    serial_println!("[trap] breakpoint at {:?}", frame.instruction_pointer);
}

extern "x86-interrupt" fn page_fault_handler(
    frame: InterruptStackFrame,
    code: PageFaultErrorCode,
) {
    use x86_64::registers::control::Cr2;

    serial_println!("[trap] page fault");
    // CR2 holds the address that was touched.
    serial_println!("  addr : {:?}", Cr2::read());
    serial_println!("  code : {:?}", code);
    serial_println!("{:#?}", frame);

    crate::hlt_loop();
}

extern "x86-interrupt" fn gpf_handler(frame: InterruptStackFrame, code: u64) {
    serial_println!("[trap] general protection fault (code {})\n{:#?}", code, frame);
    crate::hlt_loop();
}

/// Reached when a fault handler itself faults. Unrecoverable — the alternative
/// to halting here is a triple fault, which resets the machine.
extern "x86-interrupt" fn double_fault_handler(frame: InterruptStackFrame, _code: u64) -> ! {
    serial_println!("[trap] DOUBLE FAULT\n{:#?}", frame);
    crate::hlt_loop();
}
