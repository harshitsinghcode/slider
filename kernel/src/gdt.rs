//! Global Descriptor Table and Task State Segment.
//!
//! Two jobs right now:
//!   * a kernel code segment, because `iretq` and the CPU still want one
//!   * a dedicated stack for double faults
//!
//! The second one matters. A double fault often means the stack itself is
//! broken (guard page hit), and pushing an exception frame onto a broken stack
//! triples-faults the machine — the CPU resets and you learn nothing. The IST
//! gives that handler a known-good stack to land on.
//!
//! Ring 3 descriptors get added at M5.

use lazy_static::lazy_static;
use x86_64::instructions::segmentation::{Segment, CS, DS, ES, SS};
use x86_64::instructions::tables::load_tss;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;

const DOUBLE_FAULT_STACK_SIZE: usize = 4096 * 5;

lazy_static! {
    static ref TSS: TaskStateSegment = {
        let mut tss = TaskStateSegment::new();

        tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = {
            // Static rather than heap-allocated: there is no allocator until M2.
            // `mut` because the linker must place this in .bss, not .rodata.
            static mut STACK: [u8; DOUBLE_FAULT_STACK_SIZE] = [0; DOUBLE_FAULT_STACK_SIZE];

            let start = VirtAddr::from_ptr(&raw const STACK);
            // Stacks grow downward on x86-64, so hand over the top address.
            start + DOUBLE_FAULT_STACK_SIZE as u64
        };

        tss
    };
}

struct Selectors {
    code: SegmentSelector,
    data: SegmentSelector,
    tss: SegmentSelector,
}

lazy_static! {
    static ref GDT: (GlobalDescriptorTable, Selectors) = {
        let mut gdt = GlobalDescriptorTable::new();
        let code = gdt.append(Descriptor::kernel_code_segment());
        // Must come before the TSS. The bootloader's GDT has a data segment at
        // index 2 and leaves SS pointing at it; if the TSS lands there instead,
        // SS suddenly refers to a TSS descriptor and the next stack access
        // raises #GP with error code 0x10.
        let data = gdt.append(Descriptor::kernel_data_segment());
        let tss = gdt.append(Descriptor::tss_segment(&TSS));
        (gdt, Selectors { code, data, tss })
    };
}

pub fn init() {
    GDT.0.load();

    unsafe {
        // The bootloader left us pointing into *its* GDT. Every segment
        // register has to be moved over, not just CS — a stale SS is fatal.
        CS::set_reg(GDT.1.code);
        SS::set_reg(GDT.1.data);
        DS::set_reg(GDT.1.data);
        ES::set_reg(GDT.1.data);
        load_tss(GDT.1.tss);
    }
}
