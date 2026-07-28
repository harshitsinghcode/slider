//! ISO 9660 + El Torito image builder.
//!
//! Written by hand rather than shelling out to xorriso, because a build step
//! that needs WSL and a package install is a build step most people will not
//! run. Everything here is plain byte layout; the format is old and stable.
//!
//! Layout:
//!
//! ```text
//!   LBA 0-15   system area (32 KiB, zeroed)
//!   LBA 16     primary volume descriptor
//!   LBA 17     boot record volume descriptor  -> boot catalog
//!   LBA 18     volume descriptor set terminator
//!   LBA 19     El Torito boot catalog
//!   LBA 20     type-L path table
//!   LBA 21     type-M path table
//!   LBA 22     root directory
//!   LBA 23+    boot images
//! ```
//!
//! Two El Torito entries are emitted: a BIOS one using hard-disk emulation, and
//! a UEFI one pointing at the FAT EFI system partition lifted out of the GPT
//! image. Firmware picks whichever matches how the machine booted.

use std::fs;
use std::io;
use std::path::Path;

const SECTOR: usize = 2048;

const LBA_PVD: u32 = 16;
const LBA_BOOT_RECORD: u32 = 17;
const LBA_TERMINATOR: u32 = 18;
const LBA_BOOT_CATALOG: u32 = 19;
const LBA_PATH_TABLE_L: u32 = 20;
const LBA_PATH_TABLE_M: u32 = 21;
const LBA_ROOT_DIR: u32 = 22;
const LBA_FIRST_FILE: u32 = 23;

/// Build `out` from a BIOS disk image and a UEFI disk image.
pub fn build(out: &Path, bios_img: &Path, uefi_img: &Path) -> io::Result<()> {
    let bios = fs::read(bios_img)?;
    let uefi_disk = fs::read(uefi_img)?;

    // Firmware booting an El Torito EFI entry expects a FAT filesystem, not a
    // partitioned disk, so the ESP has to come out of the GPT wrapper.
    let efi = extract_esp(&uefi_disk).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "no EFI system partition found in the UEFI image",
        )
    })?;

    let bios_sectors = sectors(bios.len());
    let efi_sectors = sectors(efi.len());

    let bios_lba = LBA_FIRST_FILE;
    let efi_lba = bios_lba + bios_sectors;
    // Room at the end for the backup GPT (33 sectors of 512 = 9 of 2048).
    let total_sectors = efi_lba + efi_sectors + 16;

    let mut iso = vec![0u8; total_sectors as usize * SECTOR];

    write_primary_volume_descriptor(&mut iso, total_sectors);
    write_boot_record(&mut iso);
    write_terminator(&mut iso);
    write_boot_catalog(&mut iso, bios_lba, bios_sectors, efi_lba, efi_sectors);
    write_path_tables(&mut iso);
    write_root_directory(&mut iso, bios_lba, bios.len(), efi_lba, efi.len());

    place(&mut iso, bios_lba, &bios);
    place(&mut iso, efi_lba, &efi);

    write_hybrid_gpt(&mut iso, efi_lba, efi.len());

    fs::write(out, &iso)?;
    Ok(())
}

/// Overlay a GPT describing the EFI system partition, in place, on the ISO.
///
/// ISO 9660 reserves the first 32 KiB — the "system area" — and never looks at
/// it, so a partition table can live there without disturbing the filesystem.
/// The result is one file that is two things at once:
///
///   * burned or attached as a CD, firmware follows El Torito
///   * written to a USB stick or attached as a disk, firmware finds this GPT,
///     sees an EFI system partition, and boots it
///
/// The second path is the one that matters for real hardware, and it is the
/// same mechanism already proven by booting `slider-uefi.img` directly. Every
/// modern distro image is hybrid for exactly this reason.
///
/// All offsets here are in 512-byte units, because that is what a disk is;
/// the ISO's own 2048-byte sectors are four of these.
fn write_hybrid_gpt(iso: &mut [u8], efi_lba: u32, efi_len: usize) {
    const ESP_TYPE: [u8; 16] = [
        0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9,
        0x3B,
    ];
    // Arbitrary but fixed, so an image built twice is byte-identical.
    const DISK_GUID: [u8; 16] = *b"SLIDER-OS-DISK01";
    const PART_GUID: [u8; 16] = *b"SLIDER-OS-ESP001";

    let disk_sectors = (iso.len() / 512) as u64;
    let backup_lba = disk_sectors - 1;

    let esp_first = (efi_lba as u64) * 4;
    let esp_last = esp_first + (efi_len.div_ceil(512) as u64) - 1;

    // Protective MBR: one 0xEE partition spanning the disk, so tools that only
    // understand MBR see the space as claimed rather than free.
    iso[446] = 0x00; // not bootable
    iso[447..450].copy_from_slice(&[0x00, 0x02, 0x00]);
    iso[450] = 0xEE; // GPT protective
    iso[451..454].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    iso[454..458].copy_from_slice(&1u32.to_le_bytes());
    iso[458..462].copy_from_slice(&(disk_sectors.min(u32::MAX as u64) as u32 - 1).to_le_bytes());
    iso[510] = 0x55;
    iso[511] = 0xAA;

    // Partition entry array: 128 entries of 128 bytes = 32 sectors, at LBA 2.
    let mut entries = vec![0u8; 128 * 128];
    entries[0..16].copy_from_slice(&ESP_TYPE);
    entries[16..32].copy_from_slice(&PART_GUID);
    entries[32..40].copy_from_slice(&esp_first.to_le_bytes());
    entries[40..48].copy_from_slice(&esp_last.to_le_bytes());
    for (i, unit) in "SLIDER".encode_utf16().enumerate() {
        entries[56 + i * 2..58 + i * 2].copy_from_slice(&unit.to_le_bytes());
    }
    let entries_crc = crc32(&entries);

    let header = |current: u64, other: u64, entries_lba: u64| -> Vec<u8> {
        let mut h = vec![0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes()); // revision 1.0
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        // 16..20 is the header CRC, filled in below once the rest is set.
        h[24..32].copy_from_slice(&current.to_le_bytes());
        h[32..40].copy_from_slice(&other.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes()); // first usable
        h[48..56].copy_from_slice(&(backup_lba - 33).to_le_bytes()); // last usable
        h[56..72].copy_from_slice(&DISK_GUID);
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };

    // Primary: header at LBA 1, entries at LBA 2.
    let backup_entries_lba = backup_lba - 32;
    let primary = header(1, backup_lba, 2);
    iso[512..512 + 92].copy_from_slice(&primary);
    iso[2 * 512..2 * 512 + entries.len()].copy_from_slice(&entries);

    // Backup: entries just before the last sector, header in it. Firmware
    // falls back to this if the primary is damaged, and some refuse a disk
    // whose backup is missing.
    let backup = header(backup_lba, 1, backup_entries_lba);
    let entries_off = backup_entries_lba as usize * 512;
    iso[entries_off..entries_off + entries.len()].copy_from_slice(&entries);
    let header_off = backup_lba as usize * 512;
    iso[header_off..header_off + 92].copy_from_slice(&backup);
}

/// CRC-32 (IEEE), which GPT requires for both the header and the entry array.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn sectors(bytes: usize) -> u32 {
    bytes.div_ceil(SECTOR) as u32
}

fn place(iso: &mut [u8], lba: u32, data: &[u8]) {
    let start = lba as usize * SECTOR;
    iso[start..start + data.len()].copy_from_slice(data);
}

/// Pull the EFI system partition out of a GPT-partitioned image.
fn extract_esp(disk: &[u8]) -> Option<Vec<u8>> {
    // ESP type GUID C12A7328-F81F-11D2-BA4B-00A0C93EC93B, in the mixed-endian
    // form GPT stores: first three fields little-endian, last two as written.
    const ESP_TYPE: [u8; 16] = [
        0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9,
        0x3B,
    ];

    let header = disk.get(512..512 + 92)?;
    if &header[0..8] != b"EFI PART" {
        return None;
    }

    let entries_lba = u64::from_le_bytes(header[72..80].try_into().ok()?);
    let entry_count = u32::from_le_bytes(header[80..84].try_into().ok()?);
    let entry_size = u32::from_le_bytes(header[84..88].try_into().ok()?) as usize;

    for i in 0..entry_count as usize {
        let offset = entries_lba as usize * 512 + i * entry_size;
        let entry = disk.get(offset..offset + 56)?;

        if entry[0..16] != ESP_TYPE {
            continue;
        }

        let first = u64::from_le_bytes(entry[32..40].try_into().ok()?) as usize;
        let last = u64::from_le_bytes(entry[40..48].try_into().ok()?) as usize;
        // GPT's last LBA is inclusive.
        return disk.get(first * 512..(last + 1) * 512).map(<[u8]>::to_vec);
    }

    None
}

// --- numeric helpers -------------------------------------------------------
//
// ISO 9660 stores most numbers twice, little-endian then big-endian, so a
// reader of either byte order can pick the half it understands.

fn both_u16(out: &mut [u8], value: u16) {
    out[0..2].copy_from_slice(&value.to_le_bytes());
    out[2..4].copy_from_slice(&value.to_be_bytes());
}

fn both_u32(out: &mut [u8], value: u32) {
    out[0..4].copy_from_slice(&value.to_le_bytes());
    out[4..8].copy_from_slice(&value.to_be_bytes());
}

fn ascii(out: &mut [u8], text: &str) {
    let bytes = text.as_bytes();
    let n = bytes.len().min(out.len());
    out[..n].copy_from_slice(&bytes[..n]);
    for byte in &mut out[n..] {
        *byte = b' ';
    }
}

fn sector_mut(iso: &mut [u8], lba: u32) -> &mut [u8] {
    let start = lba as usize * SECTOR;
    &mut iso[start..start + SECTOR]
}

fn write_primary_volume_descriptor(iso: &mut [u8], total_sectors: u32) {
    let pvd = sector_mut(iso, LBA_PVD);

    pvd[0] = 1; // primary volume descriptor
    pvd[1..6].copy_from_slice(b"CD001");
    pvd[6] = 1; // version

    ascii(&mut pvd[8..40], "SLIDER");
    ascii(&mut pvd[40..72], "SLIDER");

    both_u32(&mut pvd[80..88], total_sectors);
    both_u16(&mut pvd[120..124], 1); // volume set size
    both_u16(&mut pvd[124..128], 1); // volume sequence number
    both_u16(&mut pvd[128..132], SECTOR as u16);

    both_u32(&mut pvd[132..140], 10); // path table size: one root record
    pvd[140..144].copy_from_slice(&LBA_PATH_TABLE_L.to_le_bytes());
    pvd[148..152].copy_from_slice(&LBA_PATH_TABLE_M.to_be_bytes());

    // Root directory record, inline in the descriptor.
    let root = &mut pvd[156..190];
    root[0] = 34; // record length
    both_u32(&mut root[2..10], LBA_ROOT_DIR);
    both_u32(&mut root[10..18], SECTOR as u32);
    write_date7(&mut root[18..25]);
    root[25] = 0x02; // directory
    both_u16(&mut root[28..32], 1);
    root[32] = 1; // identifier length
    root[33] = 0; // 0x00 means "this directory"

    ascii(&mut pvd[190..318], "SLIDER");
    ascii(&mut pvd[318..446], "");
    ascii(&mut pvd[446..574], "");
    ascii(&mut pvd[574..702], "SLIDER");
    ascii(&mut pvd[702..739], "");
    ascii(&mut pvd[739..776], "");
    ascii(&mut pvd[776..813], "");

    for range in [813..830, 830..847, 847..864, 864..881] {
        write_date17(&mut pvd[range]);
    }

    pvd[881] = 1; // file structure version
}

fn write_boot_record(iso: &mut [u8]) {
    let br = sector_mut(iso, LBA_BOOT_RECORD);

    br[0] = 0; // boot record
    br[1..6].copy_from_slice(b"CD001");
    br[6] = 1;

    // Zero-padded, not space-padded: El Torito is matched byte for byte.
    br[7..7 + 23].copy_from_slice(b"EL TORITO SPECIFICATION");
    br[71..75].copy_from_slice(&LBA_BOOT_CATALOG.to_le_bytes());
}

fn write_terminator(iso: &mut [u8]) {
    let term = sector_mut(iso, LBA_TERMINATOR);
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;
}

fn write_boot_catalog(
    iso: &mut [u8],
    bios_lba: u32,
    bios_sectors: u32,
    efi_lba: u32,
    efi_sectors: u32,
) {
    let cat = sector_mut(iso, LBA_BOOT_CATALOG);

    // Validation entry.
    cat[0] = 0x01; // header id
    cat[1] = 0x00; // platform: 80x86
    ascii(&mut cat[4..28], "SLIDER");
    cat[30] = 0x55;
    cat[31] = 0xAA;

    // The first 16 words of this entry must sum to zero mod 2^16.
    let mut sum: u16 = 0;
    for i in (0..32).step_by(2) {
        sum = sum.wrapping_add(u16::from_le_bytes([cat[i], cat[i + 1]]));
    }
    let checksum = (0u16).wrapping_sub(sum);
    cat[28..30].copy_from_slice(&checksum.to_le_bytes());

    // Default entry: present but not bootable.
    //
    // The ISO is UEFI-only, on purpose. Legacy BIOS cannot boot this kernel
    // from optical media: the bootloader's stage 1 issues INT 13h reads
    // assuming a 512-byte-sector hard disk, and a CD hands it 2048-byte
    // sectors. Hard-disk emulation was tried and SeaBIOS jumped into garbage —
    // it read the catalog and transferred control, the stage 1 then read
    // nonsense. Making it work needs an isolinux-style shim that speaks CD
    // sectors and synthesises a disk: a second bootloader, not a tweak.
    //
    // Little is lost. UEFI covers essentially every machine since ~2012 and
    // every current VM, and BIOS users have slider-bios.img, which boots from
    // USB where the sectors really are 512 bytes.
    //
    // El Torito still requires this entry to exist, so it is a well-formed
    // non-bootable placeholder rather than an omission.
    let entry = &mut cat[32..64];
    entry[0] = 0x00; // not bootable
    entry[1] = 0x00; // no emulation
    let _ = (bios_lba, bios_sectors);

    // Section header for the UEFI entry.
    let header = &mut cat[64..96];
    header[0] = 0x91; // final section header
    header[1] = 0xEF; // platform: EFI
    header[2..4].copy_from_slice(&1u16.to_le_bytes());
    ascii(&mut header[4..32], "UEFI");

    // UEFI entry: no emulation. Firmware mounts the image as a FAT ESP and
    // looks for EFI/BOOT/BOOTX64.EFI inside it.
    //
    // Sector count in 2048-byte units, matching how EDK2 sizes a no-emulation
    // child device (`SectorCount * Media->BlockSize`, and a CD's block is
    // 2048). The spec nominally says 512-byte units; firmware reads the real
    // geometry from the FAT BPB either way, so both values are seen in the
    // wild. This one keeps the computed extent inside the image.
    let uefi = &mut cat[96..128];
    uefi[0] = 0x88;
    uefi[1] = 0x00; // no emulation
    uefi[6..8].copy_from_slice(&(efi_sectors.min(u16::MAX as u32) as u16).to_le_bytes());
    uefi[8..12].copy_from_slice(&efi_lba.to_le_bytes());
}

/// El Torito counts hard-disk-emulation images in 512-byte virtual sectors,
/// and the field is 16 bits. Large images overflow it; firmware reads the real
/// geometry from the MBR, so saturating is standard rather than a compromise.
fn virtual_sectors(iso_sectors: u32) -> u16 {
    (iso_sectors * 4).min(u16::MAX as u32) as u16
}

fn write_path_tables(iso: &mut [u8]) {
    for (lba, big_endian) in [(LBA_PATH_TABLE_L, false), (LBA_PATH_TABLE_M, true)] {
        let table = sector_mut(iso, lba);
        table[0] = 1; // directory identifier length
        let extent = if big_endian {
            LBA_ROOT_DIR.to_be_bytes()
        } else {
            LBA_ROOT_DIR.to_le_bytes()
        };
        table[2..6].copy_from_slice(&extent);
        let parent = if big_endian {
            1u16.to_be_bytes()
        } else {
            1u16.to_le_bytes()
        };
        table[6..8].copy_from_slice(&parent);
        table[8] = 0; // root's identifier is a single zero byte
    }
}

fn write_root_directory(
    iso: &mut [u8],
    bios_lba: u32,
    bios_len: usize,
    efi_lba: u32,
    efi_len: usize,
) {
    let dir = sector_mut(iso, LBA_ROOT_DIR);
    let mut offset = 0;

    // "." and ".." — required, and both point at the root here.
    for name in [0u8, 1u8] {
        let record = &mut dir[offset..offset + 34];
        record[0] = 34;
        both_u32(&mut record[2..10], LBA_ROOT_DIR);
        both_u32(&mut record[10..18], SECTOR as u32);
        write_date7(&mut record[18..25]);
        record[25] = 0x02;
        both_u16(&mut record[28..32], 1);
        record[32] = 1;
        record[33] = name;
        offset += 34;
    }

    // The boot images, listed as files. El Torito reaches them by LBA and does
    // not need these, but an ISO whose contents are invisible is a confusing
    // thing to hand someone.
    for (name, lba, len) in [
        ("BIOS.IMG;1", bios_lba, bios_len),
        ("EFI.IMG;1", efi_lba, efi_len),
    ] {
        let name_bytes = name.as_bytes();
        let mut record_len = 33 + name_bytes.len();
        if record_len % 2 != 0 {
            record_len += 1; // records are padded to an even length
        }

        let record = &mut dir[offset..offset + record_len];
        record[0] = record_len as u8;
        both_u32(&mut record[2..10], lba);
        both_u32(&mut record[10..18], len as u32);
        write_date7(&mut record[18..25]);
        record[25] = 0x00; // ordinary file
        both_u16(&mut record[28..32], 1);
        record[32] = name_bytes.len() as u8;
        record[33..33 + name_bytes.len()].copy_from_slice(name_bytes);

        offset += record_len;
    }
}

/// The 7-byte binary date used in directory records.
fn write_date7(out: &mut [u8]) {
    out[0] = 126; // years since 1900
    out[1] = 1; // month
    out[2] = 1; // day
    out[3] = 0;
    out[4] = 0;
    out[5] = 0;
    out[6] = 0; // timezone, 15-minute offsets from GMT
}

/// The 17-byte ASCII date used in volume descriptors. All zeroes means
/// "not specified", which is legal and honest.
fn write_date17(out: &mut [u8]) {
    for byte in out[..16].iter_mut() {
        *byte = b'0';
    }
    out[16] = 0;
}
