//! The handoff contract between Ignition (the UEFI loader) and Keel (the kernel).
//!
//! Both sides are compiled from this one definition, so the layout can never
//! drift. Everything is `#[repr(C)]` with plain integer fields: the kernel must
//! never read an invalid enum discriminant out of memory the loader wrote.
#![no_std]

/// "ATRIUMBI" in little-endian.
pub const MAGIC: u64 = u64::from_le_bytes(*b"ATRIUMBI");
pub const VERSION: u32 = 2;

/// Keel is linked here: the top 2 GiB of the address space (kernel code model).
pub const KERNEL_VIRT_BASE: u64 = 0xFFFF_FFFF_8000_0000;
/// During early boot all physical memory is also mapped at this offset.
pub const DIRECT_MAP_BASE: u64 = 0xFFFF_8000_0000_0000;

pub const PAGE_SIZE: u64 = 4096;
pub const MAX_REGIONS: usize = 512;

/// UEFI memory types in the OS-loader range (0x8000_0000..) that Ignition
/// uses for its allocations, so they are recognisable in the memory map.
pub mod efi_type {
    pub const KERNEL_IMAGE: u32 = 0x8000_0001;
    pub const PAGE_TABLES: u32 = 0x8000_0002;
    pub const BOOT_DATA: u32 = 0x8000_0003;
}

/// Kinds of physical memory region handed to the kernel.
pub mod region {
    /// Free RAM.
    pub const USABLE: u32 = 1;
    /// Never touch.
    pub const RESERVED: u32 = 2;
    /// ACPI tables; reclaimable once parsed.
    pub const ACPI_RECLAIMABLE: u32 = 3;
    /// ACPI non-volatile storage; never touch.
    pub const ACPI_NVS: u32 = 4;
    pub const MMIO: u32 = 5;
    /// The loaded Keel image.
    pub const KERNEL_IMAGE: u32 = 6;
    /// Ignition's page tables; reclaimable once Keel installs its own.
    pub const BOOT_PAGE_TABLES: u32 = 7;
    /// Boot info, boot stack, boot bundle; reclaimable when Keel says so.
    pub const BOOT_DATA: u32 = 8;
    /// Loader and firmware boot-services memory; reclaimable after early boot.
    pub const LOADER_RECLAIMABLE: u32 = 9;
    pub const UNUSABLE: u32 = 10;
    pub const PERSISTENT: u32 = 11;

    pub fn name(kind: u32) -> &'static str {
        match kind {
            USABLE => "usable",
            RESERVED => "reserved",
            ACPI_RECLAIMABLE => "acpi-reclaim",
            ACPI_NVS => "acpi-nvs",
            MMIO => "mmio",
            KERNEL_IMAGE => "kernel",
            BOOT_PAGE_TABLES => "boot-pagetables",
            BOOT_DATA => "boot-data",
            LOADER_RECLAIMABLE => "loader-reclaim",
            UNUSABLE => "unusable",
            PERSISTENT => "persistent",
            _ => "?",
        }
    }
}

pub mod pixel_format {
    /// Memory order B, G, R, x: a little-endian u32 reads as 0x00RRGGBB.
    pub const BGRX: u32 = 0;
    /// Memory order R, G, B, x: a little-endian u32 reads as 0x00BBGGRR.
    pub const RGBX: u32 = 1;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryRegion {
    pub base: u64,
    pub pages: u64,
    pub kind: u32,
    pub _reserved: u32,
}

impl MemoryRegion {
    pub fn end(&self) -> u64 {
        self.base + self.pages * PAGE_SIZE
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Framebuffer {
    pub phys_base: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    /// Pixels (not bytes) per scanline.
    pub stride: u32,
    pub format: u32,
}

#[repr(C)]
pub struct BootInfo {
    pub magic: u64,
    pub version: u32,
    pub region_count: u32,
    pub regions: [MemoryRegion; MAX_REGIONS],
    pub framebuffer: Framebuffer,
    pub has_framebuffer: u32,
    pub _pad0: u32,
    /// Physical address of the ACPI RSDP (0 if none was found).
    pub rsdp_phys: u64,
    pub direct_map_base: u64,
    /// Highest physical address covered by the boot direct map.
    pub direct_map_limit: u64,
    pub kernel_phys: u64,
    pub kernel_virt: u64,
    pub kernel_size: u64,
    /// Boot bundle (user-space servers); zero size if absent.
    pub bundle_phys: u64,
    pub bundle_size: u64,
    pub boot_stack_phys: u64,
    pub boot_stack_size: u64,
    /// TSC when Ignition started and right before it jumped into Keel.
    pub loader_start_tsc: u64,
    pub handoff_tsc: u64,
    pub firmware_vendor: [u8; 64],
    pub firmware_vendor_len: u32,
    pub _pad1: u32,
    /// Which system image is running: 0 = slot A, 1 = slot B, 2 = unsigned
    /// dev files from the ESP.
    pub boot_slot: u32,
    /// 1 if the other slot was tried first and failed its checks.
    pub fell_back: u32,
    /// The image's version label (NUL-padded) and its payload's SHA-256.
    pub image_version: [u8; 32],
    pub image_hash: [u8; 32],
    /// The Ed25519 key system images must be signed with (Ignition's).
    pub signing_key: [u8; 32],
}

impl BootInfo {
    pub fn regions(&self) -> &[MemoryRegion] {
        let n = (self.region_count as usize).min(MAX_REGIONS);
        &self.regions[..n]
    }

    pub fn firmware_vendor(&self) -> &str {
        let n = (self.firmware_vendor_len as usize).min(self.firmware_vendor.len());
        core::str::from_utf8(&self.firmware_vendor[..n]).unwrap_or("?")
    }
}
