//! A/B system images: find Atrium's GPT disk through the firmware's block
//! I/O, choose a slot by the boot control block, check the image's
//! signature and hash, and fall back to the other slot if it fails. The
//! block is written before booting, so a slot that never comes up runs out
//! of tries and is abandoned on its own.

use crate::uefi::*;
use crate::{BootResult, alloc_pages};
use bootinfo::PAGE_SIZE;
use core::ffi::c_void;
use core::fmt::Write;
use core::ptr;
use sysimage::bcb::Bcb;
use sysimage::gpt::{self, Partition};
use sysimage::image::{self, Header};

include!(concat!(env!("OUT_DIR"), "/signing_key.rs"));

pub struct Disk {
    bio: *mut BlockIo,
    media_id: u32,
    pub boot: Partition,
    pub slots: [Partition; 2],
}

/// A loaded, verified image.
pub struct Loaded {
    pub slot: u8,
    pub header: Header,
    /// The payload (kernel then bundle) in pages that stay ours.
    pub payload: &'static [u8],
    pub fell_back: bool,
}

impl Disk {
    unsafe fn read(&self, bs: &BootServices, lba: u64, sectors: u64) -> BootResult<&'static mut [u8]> {
        unsafe { self.read_as(bs, lba, sectors, LOADER_DATA) }
    }

    /// Reads into pages of `mem_type` (the payload stays, as BOOT_DATA).
    unsafe fn read_as(&self, bs: &BootServices, lba: u64, sectors: u64, mem_type: u32) -> BootResult<&'static mut [u8]> {
        let bytes = sectors * 512;
        let phys = alloc_pages(bs, mem_type, bytes.div_ceil(PAGE_SIZE))?;
        let status = unsafe { ((*self.bio).read_blocks)(self.bio, self.media_id, lba, bytes as usize, phys as *mut c_void) };
        if is_error(status) {
            return Err("disk read failed");
        }
        Ok(unsafe { core::slice::from_raw_parts_mut(phys as *mut u8, bytes as usize) })
    }

    unsafe fn write_bcb(&self, bs: &BootServices, b: &Bcb) -> BootResult<()> {
        let buf = unsafe { self.read(bs, self.boot.first, 1)? };
        buf.copy_from_slice(&b.encode());
        let status = unsafe { ((*self.bio).write_blocks)(self.bio, self.media_id, self.boot.first, 512, buf.as_mut_ptr() as *mut c_void) };
        if is_error(status) {
            return Err("cannot write the boot control block");
        }
        unsafe { ((*self.bio).flush_blocks)(self.bio) };
        Ok(())
    }
}

/// Looks for a whole disk whose GPT has atrium-boot, atrium-a and atrium-b.
pub unsafe fn find_disk(bs: &BootServices) -> Option<Disk> {
    let mut count = 0usize;
    let mut handles: *mut Handle = ptr::null_mut();
    if is_error(unsafe { (bs.locate_handle_buffer)(BY_PROTOCOL, &BLOCK_IO_PROTOCOL_GUID, ptr::null_mut(), &mut count, &mut handles) }) {
        return None;
    }
    for i in 0..count {
        let h = unsafe { *handles.add(i) };
        let mut bio: *mut c_void = ptr::null_mut();
        if is_error(unsafe { (bs.handle_protocol)(h, &BLOCK_IO_PROTOCOL_GUID, &mut bio) }) {
            continue;
        }
        let bio = bio as *mut BlockIo;
        let media = unsafe { &*(*bio).media };
        if media.logical_partition != 0 || media.present == 0 || media.block_size != 512 {
            continue;
        }
        let probe = Disk { bio, media_id: media.media_id, boot: Partition { type_guid: [0; 16], first: 0, last: 0 }, slots: [Partition { type_guid: [0; 16], first: 0, last: 0 }; 2] };
        let Ok(lba1) = (unsafe { probe.read(bs, 1, 1) }) else { continue };
        let Some(t) = gpt::header(lba1) else { continue };
        let sectors = (t.count as u64 * t.entry_size as u64).div_ceil(512);
        let Ok(entries) = (unsafe { probe.read(bs, t.entries_lba, sectors) }) else { continue };
        if let (Some(boot), Some(a), Some(b)) = (gpt::find(entries, &t, "atrium-boot"), gpt::find(entries, &t, "atrium-a"), gpt::find(entries, &t, "atrium-b")) {
            return Some(Disk { bio, media_id: media.media_id, boot, slots: [a, b] });
        }
    }
    None
}

/// Reads and checks the image in `slot`.
unsafe fn load_slot(bs: &BootServices, disk: &Disk, slot: u8) -> Result<(Header, &'static [u8]), &'static str> {
    let p = disk.slots[slot as usize];
    let head = unsafe { disk.read(bs, p.first, 1)? };
    let header = image::verify_header(head, &SIGNING_KEY).map_err(|e| match e {
        image::Error::NotAnImage => "no image in this slot",
        image::Error::BadSignature => "the image's signature doesn't verify",
        _ => "the image's header is out of range",
    })?;
    let sectors = (image::HEADER as u64 + header.payload_len).div_ceil(512);
    if sectors > p.sectors() {
        return Err("the image is bigger than its slot");
    }
    let all = unsafe { disk.read_as(bs, p.first, sectors, bootinfo::efi_type::BOOT_DATA)? };
    let payload = &all[image::HEADER..image::HEADER + header.payload_len as usize];
    image::verify_payload(&header, payload).map_err(|_| "the image's contents don't match its signed hash")?;
    Ok((header, payload))
}

/// Measured boot: extends PCR 9 with what was verified (the payload's
/// hash, the version and the signing key's id), through the firmware's
/// TCG2 protocol so it is in the event log too. No TPM, no measurement.
pub unsafe fn measure(bs: &BootServices, h: &Header) -> bool {
    let mut tcg: *mut c_void = ptr::null_mut();
    if is_error(unsafe { (bs.locate_protocol)(&TCG2_PROTOCOL_GUID, ptr::null_mut(), &mut tcg) }) || tcg.is_null() {
        return false;
    }
    let mut data = [0u8; 72];
    data[..32].copy_from_slice(&h.payload_hash);
    data[32..64].copy_from_slice(&h.version);
    data[64..].copy_from_slice(&h.key_id);
    let desc = b"Atrium system image";
    let mut ev = [0u8; 4 + 14 + 19];
    let size = ev.len() as u32;
    ev[0..4].copy_from_slice(&size.to_le_bytes());
    ev[4..8].copy_from_slice(&14u32.to_le_bytes()); // header size
    ev[8..10].copy_from_slice(&1u16.to_le_bytes()); // header version
    ev[10..14].copy_from_slice(&9u32.to_le_bytes()); // PCR 9
    ev[14..18].copy_from_slice(&0x0Du32.to_le_bytes()); // EV_IPL
    ev[18..].copy_from_slice(desc);
    let t = tcg as *mut Tcg2;
    !is_error(unsafe { ((*t).hash_log_extend_event)(t, 0, data.as_ptr() as u64, data.len() as u64, ev.as_ptr()) })
}

/// Chooses, records, verifies; falls back once. Err if nothing can boot.
pub unsafe fn boot_image(bs: &BootServices, disk: &Disk) -> BootResult<Loaded> {
    let sector = unsafe { disk.read(bs, disk.boot.first, 1)? };
    let mut bcb = match Bcb::decode(sector) {
        Some(b) => b,
        None => {
            log!("boot control block missing or damaged; starting from slot A");
            Bcb::fresh()
        }
    };
    let mut fell_back = false;
    for _ in 0..2 {
        let Some((slot, next)) = bcb.choose() else { break };
        // Written before booting: a slot that never comes up loses a try.
        unsafe { disk.write_bcb(bs, &next)? };
        let name = if slot == 0 { "A" } else { "B" };
        log!("slot {name}: {} (tries left {}, generation {})", if next.good[slot as usize] { "known good" } else { "on trial" }, next.tries[slot as usize], next.generation);
        match unsafe { load_slot(bs, disk, slot) } {
            Ok((header, payload)) => {
                log!("slot {name}: image {} signed by key {:02x?}, {} KiB, signature and hash verified", header.version_str(), &header.key_id[..4], payload.len() / 1024);
                return Ok(Loaded { slot, header, payload, fell_back });
            }
            Err(why) => {
                log!("slot {name}: {why}; abandoning it");
                bcb = next.mark_bad(slot);
                unsafe { disk.write_bcb(bs, &bcb)? };
                fell_back = true;
            }
        }
    }
    Err("no slot holds a bootable, correctly signed image")
}
