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

/// The kernel's own mapper over the address space it booted in.
pub type KernelMapper = OffsetPageTable<'static>;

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

/// Everything below this virtual address is per-task; everything above is the
/// kernel and shared by all of them.
///
/// One L4 entry covers 512 GiB, so entry 0 spans 0..512 GiB. User code sits at
/// 1 GiB and user stacks just above, both inside entry 0 — which makes "give
/// each task its own entry 0" the entire isolation mechanism. The kernel's own
/// mappings (physical memory at 2 TiB, the image at 128 TiB, the heap at
/// 74 TiB) live in other entries and are copied into every address space, so
/// the kernel stays addressable after CR3 changes underneath it.
const USER_L4_INDEX: usize = 0;

/// A task's private view of memory.
///
/// Two agents in the same address space can read each other by guessing
/// addresses. Neither is privileged, so no capability check ever runs — which
/// is exactly the ambient authority this OS exists to remove. Hence one L4
/// table each.
pub struct AddressSpace {
    level_4_frame: PhysFrame,
    physical_memory_offset: VirtAddr,
}

impl AddressSpace {
    /// Fork the kernel's address space: same kernel mappings, empty user half.
    pub fn new(
        frame_allocator: &mut impl FrameAllocator<Size4KiB>,
        physical_memory_offset: VirtAddr,
    ) -> AddressSpace {
        let frame = frame_allocator
            .allocate_frame()
            .expect("no frame for a page table");

        unsafe {
            let table = &mut *(physical_memory_offset + frame.start_address().as_u64())
                .as_mut_ptr::<PageTable>();

            let current = active_level_4_table(physical_memory_offset);

            // Shallow copy: the entries are shared, not the tables they point
            // to. Kernel mappings are identical everywhere by construction, so
            // a change to one is correctly visible in all.
            for (i, entry) in current.iter().enumerate() {
                table[i] = entry.clone();
            }

            // ... except the user half, which starts empty.
            table[USER_L4_INDEX].set_unused();
        }

        AddressSpace {
            level_4_frame: frame,
            physical_memory_offset,
        }
    }

    /// A mapper for this address space, usable while a different one is live.
    ///
    /// Editing a table that is not in CR3 is fine — the CPU only walks the
    /// active one. This is how a task's pages get set up before it ever runs.
    pub fn mapper(&mut self) -> OffsetPageTable<'_> {
        unsafe {
            let table = &mut *(self.physical_memory_offset
                + self.level_4_frame.start_address().as_u64())
                .as_mut_ptr::<PageTable>();
            OffsetPageTable::new(table, self.physical_memory_offset)
        }
    }

    /// The frame the scheduler writes into CR3 when this task runs.
    pub fn frame(&self) -> PhysFrame {
        self.level_4_frame
    }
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
