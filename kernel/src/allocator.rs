//! Kernel heap.
//!
//! Until this exists the kernel can only use fixed-size statics. After it,
//! `Box`, `Vec`, `String` and every other owning type works — which is what
//! M3's scheduler and M4's capability table are built out of.
//!
//! Two separate steps, easy to conflate:
//!   1. **map** a virtual address range to physical frames (paging)
//!   2. **manage** that range as a heap (the allocator)
//!
//! Step 1 makes the addresses legal to touch. Step 2 decides who gets which
//! bytes within them.

use linked_list_allocator::LockedHeap;
use x86_64::structures::paging::mapper::MapToError;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, Page, PageTableFlags, Size4KiB,
};
use x86_64::VirtAddr;

/// Arbitrary, but deliberately far from anything the bootloader mapped, so a
/// stray pointer into the heap range is obviously a heap pointer.
pub const HEAP_START: usize = 0x_4444_4444_0000;
pub const HEAP_SIZE: usize = 1024 * 1024; // 1 MiB

/// Rust routes every `Box`/`Vec` allocation to whatever carries this attribute.
#[global_allocator]
static ALLOCATOR: LockedHeap = LockedHeap::empty();

pub fn init_heap(
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), MapToError<Size4KiB>> {
    let page_range = {
        let heap_start = VirtAddr::new(HEAP_START as u64);
        // -1 so the range ends inside the last byte rather than one past it.
        let heap_end = heap_start + HEAP_SIZE as u64 - 1u64;
        Page::range_inclusive(
            Page::containing_address(heap_start),
            Page::containing_address(heap_end),
        )
    };

    for page in page_range {
        let frame = frame_allocator
            .allocate_frame()
            .ok_or(MapToError::FrameAllocationFailed)?;

        // No USER_ACCESSIBLE: this is kernel memory, invisible from ring 3.
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;

        // map_to may need frames for new page tables, hence the allocator.
        // flush() invalidates the TLB entry — the CPU caches translations and
        // will happily keep using a stale one otherwise.
        unsafe { mapper.map_to(page, frame, flags, frame_allocator)?.flush() };
    }

    // Only now, with the pages backed, hand the range to the allocator.
    unsafe {
        ALLOCATOR.lock().init(HEAP_START as *mut u8, HEAP_SIZE);
    }

    Ok(())
}

/// Bytes currently handed out by the heap.
pub fn used() -> usize {
    ALLOCATOR.lock().used()
}

/// Bytes still available in the heap.
pub fn free() -> usize {
    ALLOCATOR.lock().free()
}
