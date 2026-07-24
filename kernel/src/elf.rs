//! Minimal ELF64 loader.
//!
//! Handles exactly what Slider ships: static `ET_EXEC` binaries linked at a
//! fixed address, with `PT_LOAD` segments and nothing else. No dynamic
//! linking, no relocations, no interpreter — a program that needs any of those
//! is a program the kernel would have to run code on behalf of before the
//! sandbox exists, which is the wrong order.
//!
//! Every field is read out of a byte slice by offset rather than by casting a
//! struct over it. The ramdisk is input the kernel did not produce, and a
//! misaligned or truncated one must fail a bounds check, not fault.

use crate::memory::BootInfoFrameAllocator;
use crate::serial_println;
use x86_64::structures::paging::{FrameAllocator, Mapper, Page, PageTableFlags, Size4KiB};
use x86_64::VirtAddr;

const ELF_MAGIC: [u8; 4] = [0x7F, b'E', b'L', b'F'];
const ET_EXEC: u16 = 2;
const PT_LOAD: u32 = 1;

const PF_X: u32 = 1;
const PF_W: u32 = 2;

#[derive(Debug)]
pub enum ElfError {
    TooSmall,
    BadMagic,
    Not64Bit,
    NotExecutable,
    SegmentOutOfBounds,
    NoLoadableSegments,
}

pub struct LoadedProgram {
    pub entry: VirtAddr,
}

/// Parse `image` and map its segments into the current address space.
pub fn load(
    image: &[u8],
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut BootInfoFrameAllocator,
    physical_memory_offset: VirtAddr,
) -> Result<LoadedProgram, ElfError> {
    if image.len() < 64 {
        return Err(ElfError::TooSmall);
    }
    if image[0..4] != ELF_MAGIC {
        return Err(ElfError::BadMagic);
    }
    if image[4] != 2 {
        return Err(ElfError::Not64Bit);
    }
    if read_u16(image, 16) != ET_EXEC {
        return Err(ElfError::NotExecutable);
    }

    let entry = read_u64(image, 24);
    let ph_offset = read_u64(image, 32) as usize;
    let ph_entry_size = read_u16(image, 54) as usize;
    let ph_count = read_u16(image, 56) as usize;

    let mut loaded_any = false;

    for i in 0..ph_count {
        let base = ph_offset + i * ph_entry_size;
        if base + ph_entry_size > image.len() {
            return Err(ElfError::SegmentOutOfBounds);
        }

        if read_u32(image, base) != PT_LOAD {
            continue;
        }

        let flags = read_u32(image, base + 4);
        let file_offset = read_u64(image, base + 8) as usize;
        let virt_addr = read_u64(image, base + 16);
        let file_size = read_u64(image, base + 32) as usize;
        let mem_size = read_u64(image, base + 40);

        if file_offset + file_size > image.len() {
            return Err(ElfError::SegmentOutOfBounds);
        }
        // A segment with mem_size < file_size is malformed and would make the
        // copy below run past the mapped region.
        if (mem_size as usize) < file_size {
            return Err(ElfError::SegmentOutOfBounds);
        }

        map_segment(
            &image[file_offset..file_offset + file_size],
            VirtAddr::new(virt_addr),
            mem_size,
            flags,
            mapper,
            frame_allocator,
            physical_memory_offset,
        );

        loaded_any = true;
    }

    if !loaded_any {
        return Err(ElfError::NoLoadableSegments);
    }

    Ok(LoadedProgram {
        entry: VirtAddr::new(entry),
    })
}

/// Map one segment and fill it.
///
/// Segments do not begin on page boundaries, and two of them can share a page.
/// Rather than tracking that, each page is allocated on first use and copied
/// into at the correct offset — so a shared page ends up with both halves.
#[allow(clippy::too_many_arguments)]
fn map_segment(
    contents: &[u8],
    virt_addr: VirtAddr,
    mem_size: u64,
    elf_flags: u32,
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut BootInfoFrameAllocator,
    physical_memory_offset: VirtAddr,
) {
    let start_page: Page = Page::containing_address(virt_addr);
    let end_page: Page = Page::containing_address(virt_addr + mem_size - 1u64);

    let mut page_flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if elf_flags & PF_W != 0 {
        page_flags |= PageTableFlags::WRITABLE;
    }
    // W^X: anything not explicitly executable is marked no-execute. A .rodata
    // page that stays executable is a gadget source for free.
    if elf_flags & PF_X == 0 {
        page_flags |= PageTableFlags::NO_EXECUTE;
    }

    let parent_flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    for page in Page::range_inclusive(start_page, end_page) {
        // Already mapped by an earlier segment sharing this page.
        if mapper.translate_page(page).is_ok() {
            continue;
        }

        let frame = frame_allocator
            .allocate_frame()
            .expect("no frame for elf segment");

        // Zero first: mem_size beyond file_size is .bss and must read as zero,
        // not as whatever the previous owner of the frame left there.
        unsafe {
            let dst = (physical_memory_offset + frame.start_address().as_u64()).as_mut_ptr::<u8>();
            core::ptr::write_bytes(dst, 0, 4096);

            mapper
                .map_to_with_table_flags(page, frame, page_flags, parent_flags, frame_allocator)
                .expect("elf mapping failed")
                .flush();
        }
    }

    // Written through the user mapping only where it is writable; otherwise via
    // the physical mapping, so read-only and executable pages never need a
    // temporary writable alias.
    for (i, byte) in contents.iter().enumerate() {
        let addr = virt_addr + i as u64;
        let page: Page = Page::containing_address(addr);
        let frame = mapper
            .translate_page(page)
            .expect("segment page vanished between mapping and copy");
        let offset = addr.as_u64() - page.start_address().as_u64();
        unsafe {
            let dst = (physical_memory_offset + frame.start_address().as_u64() + offset)
                .as_mut_ptr::<u8>();
            *dst = *byte;
        }
    }

    serial_println!(
        "[elf]  segment            {:#x}..{:#x}  {}{}{}",
        virt_addr.as_u64(),
        virt_addr.as_u64() + mem_size,
        if elf_flags & 4 != 0 { "r" } else { "-" },
        if elf_flags & PF_W != 0 { "w" } else { "-" },
        if elf_flags & PF_X != 0 { "x" } else { "-" },
    );
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(buf)
}
