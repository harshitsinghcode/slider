//! Paging and physical frame allocation.
//!
//! Textbook terms, concretely: x86-64 uses **4-level paging**. A virtual
//! address is not one number but five fields:
//!
//! ```text
//!   63    48 47   39 38   30 29   21 20   12 11    0
//!  [ unused ][ L4  ][ L3  ][ L2  ][ L1  ][ offset ]
//!               9      9      9      9       12 bits
//! ```
//!
//! Each 9-bit field indexes one 512-entry table; the CPU walks L4 → L3 → L2 →
//! L1 and the last entry gives a physical frame. 12 offset bits = 4 KiB pages.
//! CR3 holds the physical address of the L4 table.
//!
//! There is a chicken-and-egg problem in editing those tables: they are stored
//! by *physical* address, but once paging is on the kernel can only issue
//! *virtual* ones. The fix is the `Mapping::Dynamic` request in main.rs — the
//! bootloader maps all physical memory at a known offset, so physical `x` is
//! readable at virtual `x + offset`.

use bootloader_api::info::{MemoryRegionKind, MemoryRegions};
use x86_64::structures::paging::{
    FrameAllocator, OffsetPageTable, PageTable, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

/// Wrap the page tables the bootloader already built.
///
/// # Safety
/// `physical_memory_offset` must be where all physical memory is mapped, and
/// this must be called only once — two mappers would alias the same tables.
pub unsafe fn init(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    let level_4_table = unsafe { active_level_4_table(physical_memory_offset) };
    unsafe { OffsetPageTable::new(level_4_table, physical_memory_offset) }
}

/// Read CR3 and turn the physical address it holds into one we can dereference.
unsafe fn active_level_4_table(physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    use x86_64::registers::control::Cr3;

    let (level_4_frame, _flags) = Cr3::read();
    let phys = level_4_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();

    // Safe only because the bootloader promised that mapping exists.
    unsafe { &mut *virt.as_mut_ptr::<PageTable>() }
}

/// Hands out physical frames from the regions the bootloader marked usable.
///
/// Deliberately the simplest thing that works: a cursor into the usable-frame
/// sequence. It cannot free — `next` only moves forward. That is fine while the
/// heap is set up once at boot, and it gets replaced before agents start
/// allocating and releasing memory (M6).
pub struct BootInfoFrameAllocator {
    memory_regions: &'static MemoryRegions,
    next: usize,
}

impl BootInfoFrameAllocator {
    /// # Safety
    /// The caller guarantees the regions marked `Usable` really are unused.
    /// Handing out a frame that is already live corrupts whatever lives there.
    pub unsafe fn init(memory_regions: &'static MemoryRegions) -> Self {
        BootInfoFrameAllocator {
            memory_regions,
            next: 0,
        }
    }

    /// Every 4 KiB frame in usable memory, in order.
    fn usable_frames(&self) -> impl Iterator<Item = PhysFrame> + '_ {
        self.memory_regions
            .iter()
            .filter(|r| r.kind == MemoryRegionKind::Usable)
            .map(|r| r.start..r.end)
            // step_by(4096) turns a byte range into frame-aligned addresses.
            .flat_map(|range| range.step_by(4096))
            .map(|addr| PhysFrame::containing_address(PhysAddr::new(addr)))
    }

    /// How much physical memory is left to hand out, in bytes.
    pub fn free_bytes(&self) -> u64 {
        let total: u64 = self
            .memory_regions
            .iter()
            .filter(|r| r.kind == MemoryRegionKind::Usable)
            .map(|r| r.end - r.start)
            .sum();
        total.saturating_sub(self.next as u64 * 4096)
    }
}

unsafe impl FrameAllocator<Size4KiB> for BootInfoFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        // O(n) in frames handed out so far. Only tolerable because this runs a
        // few hundred times at boot and never in a hot path.
        let frame = self.usable_frames().nth(self.next);
        self.next += 1;
        frame
    }
}
