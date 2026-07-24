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

/// Not behind a lock, and not immutable, because `rsp0` has to change on every
/// switch into a task with a different kernel stack. The GDT holds this
/// structure's *address*, so mutating its contents is fine; moving it is not.
static mut TSS: TaskStateSegment = TaskStateSegment::new();

/// Point ring 3 → ring 0 transitions at this task's kernel stack.
///
/// Get this wrong and two agents share a kernel stack: the second to be
/// interrupted lands on top of the first's saved state.
pub fn set_kernel_stack(top: VirtAddr) {
    unsafe {
        (*&raw mut TSS).privilege_stack_table[0] = top;
    }
}

fn init_tss() {
    unsafe {
        let tss = &mut *&raw mut TSS;

        tss.privilege_stack_table[0] = kernel_stack_top();

        tss.interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = {
            // Static rather than heap-allocated: the double fault stack has to
            // exist before there is an allocator, and has to stay valid after
            // one has failed. `mut` so the linker places it in .bss.
            static mut STACK: [u8; DOUBLE_FAULT_STACK_SIZE] = [0; DOUBLE_FAULT_STACK_SIZE];

            let start = VirtAddr::from_ptr(&raw const STACK);
            // Stacks grow downward on x86-64, so hand over the top address.
            start + DOUBLE_FAULT_STACK_SIZE as u64
        };
    }
}

pub struct Selectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_code: SegmentSelector,
    pub user_data: SegmentSelector,
    tss: SegmentSelector,
}

lazy_static! {
    static ref GDT: (GlobalDescriptorTable, Selectors) = {
        let mut gdt = GlobalDescriptorTable::new();

        // The order here is not stylistic — `syscall` and `sysret` derive
        // selectors arithmetically from the STAR MSR rather than reading them:
        //
        //   syscall  CS = STAR[47:32]      SS = STAR[47:32] + 8
        //   sysret   CS = STAR[63:48] + 16 SS = STAR[63:48] + 8
        //
        // So kernel data must sit immediately after kernel code, and user data
        // immediately before user code. Reordering these silently lands ring 3
        // on the wrong descriptors.
        let kernel_code = gdt.append(Descriptor::kernel_code_segment()); // 0x08
        // Also: the bootloader leaves SS pointing at *its* GDT index 2. If the
        // TSS landed there, every stack access would fault with #GP(0x10).
        let kernel_data = gdt.append(Descriptor::kernel_data_segment()); // 0x10
        let user_data = gdt.append(Descriptor::user_data_segment()); // 0x18
        let user_code = gdt.append(Descriptor::user_code_segment()); // 0x20
        let tss = gdt.append(Descriptor::tss_segment(unsafe { &*&raw const TSS })); // 0x28

        (
            gdt,
            Selectors {
                kernel_code,
                kernel_data,
                user_code,
                user_data,
                tss,
            },
        )
    };
}

pub fn selectors() -> &'static Selectors {
    &GDT.1
}

/// Stack the CPU switches to when an interrupt arrives while in ring 3.
/// Without it, a ring 3 interrupt would push its frame onto the *user* stack —
/// which the user controls.
const KERNEL_STACK_SIZE: usize = 4096 * 8;
static mut KERNEL_STACK: [u8; KERNEL_STACK_SIZE] = [0; KERNEL_STACK_SIZE];

pub fn kernel_stack_top() -> VirtAddr {
    VirtAddr::from_ptr(&raw const KERNEL_STACK) + KERNEL_STACK_SIZE as u64
}

pub fn init() {
    // Before the GDT: building the TSS descriptor reads the structure.
    init_tss();

    GDT.0.load();

    unsafe {
        // The bootloader left us pointing into *its* GDT. Every segment
        // register has to be moved over, not just CS — a stale SS is fatal.
        CS::set_reg(GDT.1.kernel_code);
        SS::set_reg(GDT.1.kernel_data);
        DS::set_reg(GDT.1.kernel_data);
        ES::set_reg(GDT.1.kernel_data);
        load_tss(GDT.1.tss);
    }
}
