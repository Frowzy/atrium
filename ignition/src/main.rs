//! Ignition: Atrium's UEFI loader.
//!
//! Paints the first frame, loads Keel (and the boot bundle) from the EFI
//! System Partition, builds the boot page tables, captures the memory map,
//! leaves boot services and jumps into the kernel with a [`BootInfo`].
#![no_std]
#![no_main]

extern crate alloc;

mod paging;
mod uefi;

use bootinfo::{
    BootInfo, DIRECT_MAP_BASE, Framebuffer, KERNEL_VIRT_BASE, MAGIC, MAX_REGIONS, MemoryRegion, PAGE_SIZE,
    VERSION, efi_type, pixel_format, region,
};
use core::arch::asm;
use core::ffi::c_void;
use core::fmt::Write;
use core::ptr;
use paging::{PageTables, TableAllocator};
use uefi::*;

macro_rules! log {
    ($($arg:tt)*) => {{
        let _ = write!(x86::serial::SerialWriter, "[ignition] ");
        let _ = writeln!(x86::serial::SerialWriter, $($arg)*);
    }};
}

const KERNEL_PATH: [u16; 32] = ucs2("\\atrium\\keel.elf");
const BUNDLE_PATH: [u16; 32] = ucs2("\\atrium\\bundle.bin");
const BOOT_STACK_PAGES: u64 = 32;
const GIB: u64 = 1 << 30;

// First-frame palette (matches the Atrium theme Keel draws next).
const PAPER: u32 = 0xF3EEE6;
const SEAL: u32 = 0x221E1B;
const ACCENT: u32 = 0xC4673F;

type BootResult<T> = Result<T, &'static str>;

mod ab;

/// A heap on the firmware's pool, for the few allocations libraries make
/// before boot services end (verification itself allocates nothing).
struct PoolAlloc;
static mut BOOT_SERVICES: *const BootServices = ptr::null();

unsafe impl core::alloc::GlobalAlloc for PoolAlloc {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        let bs = unsafe { BOOT_SERVICES };
        if bs.is_null() {
            return ptr::null_mut();
        }
        // Over-allocate so the block can be aligned; keep the pool pointer before it.
        let mut raw: *mut u8 = ptr::null_mut();
        let size = layout.size() + layout.align() + 8;
        if is_error(unsafe { ((*bs).allocate_pool)(LOADER_DATA, size, &mut raw) }) {
            return ptr::null_mut();
        }
        let aligned = ((raw as usize + 8).div_ceil(layout.align()) * layout.align()) as *mut u8;
        unsafe { (aligned as *mut usize).sub(1).write(raw as usize) };
        aligned
    }
    unsafe fn dealloc(&self, p: *mut u8, _: core::alloc::Layout) {
        let bs = unsafe { BOOT_SERVICES };
        if !bs.is_null() {
            let raw = unsafe { (p as *mut usize).sub(1).read() } as *mut u8;
            unsafe { ((*bs).free_pool)(raw) };
        }
    }
}

#[global_allocator]
static HEAP: PoolAlloc = PoolAlloc;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let _ = writeln!(x86::serial::SerialWriter, "[ignition] panic: {info}");
    x86::halt_forever()
}

#[unsafe(no_mangle)]
pub extern "efiapi" fn efi_main(image: Handle, st: *mut SystemTable) -> Status {
    let start_tsc = x86::rdtsc();
    unsafe { x86::serial::init() };
    match option_env!("ATRIUM_IGNITION_TAG") {
        Some(tag) => log!("Atrium Ignition starting ({tag})"),
        None => log!("Atrium Ignition starting"),
    }
    let err = match unsafe { boot(image, st, start_tsc) } {
        Ok(never) => match never {},
        Err(e) => e,
    };
    log!("fatal: {err}");
    unsafe { console_print(st, "Atrium Ignition: ") };
    unsafe { console_print(st, err) };
    x86::halt_forever()
}

unsafe fn console_print(st: *mut SystemTable, msg: &str) {
    let out = unsafe { (*st).con_out };
    if out.is_null() {
        return;
    }
    let mut buf = [0u16; 128];
    let mut n = 0;
    for b in msg.bytes().chain(b"\r\n".iter().copied()) {
        buf[n] = b as u16;
        n += 1;
        if n == buf.len() - 1 {
            buf[n] = 0;
            unsafe { ((*out).output_string)(out, buf.as_ptr()) };
            n = 0;
        }
    }
    buf[n] = 0;
    unsafe { ((*out).output_string)(out, buf.as_ptr()) };
}

unsafe fn boot(image: Handle, st_ptr: *mut SystemTable, start_tsc: u64) -> BootResult<core::convert::Infallible> {
    let st = unsafe { &*st_ptr };
    let bs = unsafe { &*st.boot_services };
    unsafe { BOOT_SERVICES = st.boot_services };
    unsafe { (bs.set_watchdog_timer)(0, 0, 0, ptr::null()) };

    // 1. Graphics first: something warm on screen within ~100 ms.
    let fb = unsafe { setup_graphics(bs) };
    match &fb {
        Some(fb) => {
            paint_first_frame(fb);
            log!("framebuffer {}x{} stride {} at {:#x}", fb.width, fb.height, fb.stride, fb.phys_base);
        }
        None => log!("no linear framebuffer; continuing headless"),
    }

    // 2. The system image: from an A/B slot on Atrium's disk (signed), or,
    //    in dev runs without one, Keel and the bundle as files on the ESP.
    let (kernel_file, bundle, slot) = match unsafe { ab::find_disk(bs) } {
        Some(disk) => {
            let img = unsafe { ab::boot_image(bs, &disk)? };
            if unsafe { ab::measure(bs, &img.header) } {
                log!("measured the image into PCR 9 (TPM event log)");
            }
            let (k0, kn) = img.header.kernel;
            let (b0, bn) = img.header.bundle;
            let kernel = &img.payload[k0 as usize..(k0 + kn) as usize];
            let bundle = &img.payload[b0 as usize..(b0 + bn) as usize];
            (kernel, Some(bundle), Some(img))
        }
        None => {
            log!("no A/B system disk; dev boot from unsigned files on the ESP");
            let root = unsafe { open_boot_volume(bs, image)? };
            let kernel = unsafe { read_file(bs, root, &KERNEL_PATH, LOADER_DATA) }
                .map_err(|_| "cannot read \\atrium\\keel.elf from the boot partition")?;
            let bundle = unsafe { read_file(bs, root, &BUNDLE_PATH, efi_type::BOOT_DATA) }.ok();
            (kernel, bundle, None)
        }
    };
    let elf = elf::Elf::parse(kernel_file).map_err(|_| "keel.elf is not a valid x86-64 ELF executable")?;
    let (span_lo, span_hi) = elf.load_span().ok_or("keel.elf has no loadable segments")?;
    if span_lo < KERNEL_VIRT_BASE || span_lo % PAGE_SIZE != 0 {
        return Err("keel.elf is not linked at the kernel base");
    }
    let kernel_size = (span_hi - span_lo).div_ceil(PAGE_SIZE) * PAGE_SIZE;
    let kernel_phys = alloc_pages(bs, efi_type::KERNEL_IMAGE, kernel_size / PAGE_SIZE)?;
    unsafe { ptr::write_bytes(kernel_phys as *mut u8, 0, kernel_size as usize) };
    for seg in elf.load_segments() {
        if seg.vaddr % PAGE_SIZE != 0 {
            return Err("keel.elf segments must be page aligned");
        }
        let data = elf.segment_data(&seg).map_err(|_| "keel.elf segment out of bounds")?;
        let dst = (kernel_phys + (seg.vaddr - span_lo)) as *mut u8;
        unsafe { ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
    }
    log!("keel.elf: {} KiB loaded at phys {:#x}, entry {:#x}", kernel_size / 1024, kernel_phys, elf.entry());

    // 3. The boot bundle with the user-space servers.
    let (bundle_phys, bundle_size) = match bundle {
        Some(b) => {
            log!("bundle: {} KiB", b.len() / 1024);
            (b.as_ptr() as u64, b.len() as u64)
        }
        None => (0, 0),
    };

    // 4. Boot info and boot stack.
    let info_pages = (core::mem::size_of::<BootInfo>() as u64).div_ceil(PAGE_SIZE);
    let info_phys = alloc_pages(bs, efi_type::BOOT_DATA, info_pages)?;
    unsafe { ptr::write_bytes(info_phys as *mut u8, 0, (info_pages * PAGE_SIZE) as usize) };
    let stack_phys = alloc_pages(bs, efi_type::BOOT_DATA, BOOT_STACK_PAGES)?;

    // 5. ACPI root pointer.
    let rsdp_phys = find_rsdp(st);
    log!("ACPI RSDP at {:#x}", rsdp_phys);

    // 6. Page tables: identity + direct map up to the highest address in the
    //    memory map (at least 4 GiB, to cover low MMIO), plus the kernel.
    let mut limit = unsafe { highest_physical_address(bs)? }.max(4 * GIB);
    if let Some(fb) = &fb {
        limit = limit.max(fb.phys_base + fb.size);
    }
    let max_phys = 1u64 << x86::physical_address_bits().min(52);
    limit = limit.min(max_phys).div_ceil(GIB) * GIB;
    if x86::read_cr4() & x86::cr4::LA57 != 0 {
        return Err("firmware enabled 5-level paging; not supported yet");
    }
    let nx = x86::has_nx();
    let huge = x86::has_1gib_pages();
    let mut table_alloc = UefiTableAlloc { bs };
    let mut tables = PageTables::new(&mut table_alloc, nx).ok_or("out of memory for page tables")?;
    tables.map_physical(0, limit, huge).ok_or("cannot build identity map")?;
    tables.map_physical(DIRECT_MAP_BASE, limit, huge).ok_or("cannot build direct map")?;
    for seg in elf.load_segments() {
        let pages = seg.memsz.div_ceil(PAGE_SIZE);
        for i in 0..pages {
            let virt = seg.vaddr + i * PAGE_SIZE;
            let phys = kernel_phys + (virt - span_lo);
            tables.map_4k(virt, phys, seg.writable(), seg.executable()).ok_or("cannot map kernel")?;
        }
    }
    let pml4 = tables.pml4;
    log!("page tables ready: direct map {} GiB, 1 GiB pages: {}, NX: {}", limit / GIB, huge, nx);

    // 7. Everything except the memory map goes into BootInfo now.
    let info = unsafe { &mut *(info_phys as *mut BootInfo) };
    info.magic = MAGIC;
    info.version = VERSION;
    if let Some(fb) = fb {
        info.framebuffer = fb;
        info.has_framebuffer = 1;
    }
    info.rsdp_phys = rsdp_phys;
    info.direct_map_base = DIRECT_MAP_BASE;
    info.direct_map_limit = limit;
    info.kernel_phys = kernel_phys;
    info.kernel_virt = span_lo;
    info.kernel_size = kernel_size;
    info.bundle_phys = bundle_phys;
    info.bundle_size = bundle_size;
    info.boot_stack_phys = stack_phys;
    info.boot_stack_size = BOOT_STACK_PAGES * PAGE_SIZE;
    info.loader_start_tsc = start_tsc;
    info.firmware_vendor_len = unsafe { copy_vendor(st.firmware_vendor, &mut info.firmware_vendor) };
    info.signing_key = ab::SIGNING_KEY;
    match &slot {
        Some(img) => {
            info.boot_slot = img.slot as u32;
            info.fell_back = img.fell_back as u32;
            info.image_version = img.header.version;
            info.image_hash = img.header.payload_hash;
        }
        None => info.boot_slot = 2,
    }

    // 8. Final memory map, then leave boot services. No allocation may happen
    //    between GetMemoryMap and ExitBootServices.
    let map = unsafe { exit_boot_services(bs, image)? };
    convert_memory_map(map, info);
    log!("boot services exited; {} memory regions; entering Keel", info.region_count);

    info.handoff_tsc = x86::rdtsc();
    let stack_top = DIRECT_MAP_BASE + stack_phys + BOOT_STACK_PAGES * PAGE_SIZE;
    let info_virt = DIRECT_MAP_BASE + info_phys;
    unsafe { enter_kernel(pml4, stack_top, elf.entry(), info_virt, nx) }
}

fn alloc_pages(bs: &BootServices, mem_type: u32, pages: u64) -> BootResult<u64> {
    let mut addr = 0u64;
    let status = unsafe { (bs.allocate_pages)(ALLOCATE_ANY_PAGES, mem_type, pages as usize, &mut addr) };
    if is_error(status) { Err("out of memory") } else { Ok(addr) }
}

struct UefiTableAlloc<'a> {
    bs: &'a BootServices,
}

impl TableAllocator for UefiTableAlloc<'_> {
    fn alloc_table(&mut self) -> Option<u64> {
        let page = alloc_pages(self.bs, efi_type::PAGE_TABLES, 1).ok()?;
        unsafe { ptr::write_bytes(page as *mut u8, 0, PAGE_SIZE as usize) };
        Some(page)
    }
}

unsafe fn setup_graphics(bs: &BootServices) -> Option<Framebuffer> {
    let mut iface: *mut c_void = ptr::null_mut();
    let status = unsafe { (bs.locate_protocol)(&GRAPHICS_OUTPUT_PROTOCOL_GUID, ptr::null_mut(), &mut iface) };
    if is_error(status) || iface.is_null() {
        return None;
    }
    let gop = iface as *mut GraphicsOutput;
    let usable = |info: &ModeInfo| info.pixel_format == PIXEL_BGRX || info.pixel_format == PIXEL_RGBX;

    // Keep the firmware's mode when it is large enough (usually the panel's
    // native mode); otherwise pick the largest mode up to 1920x1200.
    let mode = unsafe { &*(*gop).mode };
    let current = unsafe { &*mode.info };
    if !(usable(current) && current.horizontal_resolution >= 1024) {
        let mut best: Option<(u32, u64)> = None;
        for m in 0..mode.max_mode {
            let mut size = 0usize;
            let mut info: *mut ModeInfo = ptr::null_mut();
            if is_error(unsafe { ((*gop).query_mode)(gop, m, &mut size, &mut info) }) || info.is_null() {
                continue;
            }
            let i = unsafe { &*info };
            let (w, h) = (i.horizontal_resolution, i.vertical_resolution);
            if usable(i) && w <= 1920 && h <= 1200 {
                let area = w as u64 * h as u64;
                if best.is_none_or(|(_, a)| area > a) {
                    best = Some((m, area));
                }
            }
        }
        if let Some((m, _)) = best {
            unsafe { ((*gop).set_mode)(gop, m) };
        }
    }

    let mode = unsafe { &*(*gop).mode };
    let info = unsafe { &*mode.info };
    if !usable(info) || mode.frame_buffer_base == 0 {
        return None;
    }
    Some(Framebuffer {
        phys_base: mode.frame_buffer_base,
        size: mode.frame_buffer_size as u64,
        width: info.horizontal_resolution,
        height: info.vertical_resolution,
        stride: info.pixels_per_scan_line,
        format: if info.pixel_format == PIXEL_BGRX { pixel_format::BGRX } else { pixel_format::RGBX },
    })
}

/// Warm paper, the dark Seal strip, and a small accent diamond: the same
/// palette Keel uses, so the hand-off is seamless.
fn paint_first_frame(fb: &Framebuffer) {
    let px = |rgb: u32| -> u32 {
        if fb.format == pixel_format::BGRX {
            rgb
        } else {
            (rgb & 0xff) << 16 | (rgb & 0xff00) | (rgb >> 16) & 0xff
        }
    };
    let base = fb.phys_base as *mut u32;
    let (w, h, stride) = (fb.width as usize, fb.height as usize, fb.stride as usize);
    let seal_h = (h / 18).max(24);
    let (cx, cy, r) = (w / 2, (h - seal_h) / 2, (h / 40).max(6) as isize);
    for y in 0..h {
        let row = unsafe { base.add(y * stride) };
        for x in 0..w {
            let dx = (x as isize - cx as isize).abs();
            let dy = (y as isize - cy as isize).abs();
            let color = if y >= h - seal_h {
                SEAL
            } else if dx + dy <= r {
                ACCENT
            } else {
                PAPER
            };
            unsafe { row.add(x).write_volatile(px(color)) };
        }
    }
}

unsafe fn open_boot_volume(bs: &BootServices, image: Handle) -> BootResult<*mut File> {
    let mut li: *mut c_void = ptr::null_mut();
    if is_error(unsafe { (bs.handle_protocol)(image, &LOADED_IMAGE_PROTOCOL_GUID, &mut li) }) {
        return Err("no loaded-image protocol");
    }
    let device = unsafe { (*(li as *mut LoadedImage)).device_handle };
    let mut fs: *mut c_void = ptr::null_mut();
    if is_error(unsafe { (bs.handle_protocol)(device, &SIMPLE_FILE_SYSTEM_PROTOCOL_GUID, &mut fs) }) {
        return Err("boot device has no file system protocol");
    }
    let fs = fs as *mut SimpleFileSystem;
    let mut root: *mut File = ptr::null_mut();
    if is_error(unsafe { ((*fs).open_volume)(fs, &mut root) }) {
        return Err("cannot open boot volume");
    }
    Ok(root)
}

unsafe fn read_file(bs: &BootServices, root: *mut File, path: &[u16], mem_type: u32) -> BootResult<&'static [u8]> {
    let mut file: *mut File = ptr::null_mut();
    if is_error(unsafe { ((*root).open)(root, &mut file, path.as_ptr(), FILE_MODE_READ, 0) }) {
        return Err("file not found");
    }
    let mut size = 0u64;
    unsafe {
        ((*file).set_position)(file, u64::MAX);
        ((*file).get_position)(file, &mut size);
        ((*file).set_position)(file, 0);
    }
    let result = (|| {
        if size == 0 {
            return Err("empty file");
        }
        let phys = alloc_pages(bs, mem_type, size.div_ceil(PAGE_SIZE))?;
        let mut read = size as usize;
        let status = unsafe { ((*file).read)(file, &mut read, phys as *mut u8) };
        if is_error(status) || read as u64 != size {
            return Err("short read");
        }
        Ok(unsafe { core::slice::from_raw_parts(phys as *const u8, size as usize) })
    })();
    unsafe { ((*file).close)(file) };
    result
}

fn find_rsdp(st: &SystemTable) -> u64 {
    let tables = unsafe { core::slice::from_raw_parts(st.configuration_table, st.number_of_table_entries) };
    let find = |guid: &Guid| tables.iter().find(|t| t.vendor_guid == *guid).map(|t| t.vendor_table as u64);
    find(&ACPI_20_TABLE_GUID).or_else(|| find(&ACPI_10_TABLE_GUID)).unwrap_or(0)
}

unsafe fn copy_vendor(src: *const u16, dst: &mut [u8; 64]) -> u32 {
    if src.is_null() {
        return 0;
    }
    let mut n = 0;
    while n < dst.len() {
        let c = unsafe { *src.add(n) };
        if c == 0 {
            break;
        }
        dst[n] = if c < 0x80 { c as u8 } else { b'?' };
        n += 1;
    }
    n as u32
}

struct RawMap {
    buf: *const u8,
    size: usize,
    desc_size: usize,
}

unsafe fn highest_physical_address(bs: &BootServices) -> BootResult<u64> {
    let map = unsafe { snapshot_memory_map(bs)? };
    let mut top = 0u64;
    for d in descriptors(&map) {
        top = top.max(d.physical_start + d.number_of_pages * PAGE_SIZE);
    }
    unsafe { (bs.free_pool)(map.buf as *mut u8) };
    Ok(top)
}

unsafe fn snapshot_memory_map(bs: &BootServices) -> BootResult<RawMap> {
    let (mut size, mut key, mut desc_size, mut version) = (0usize, 0usize, 0usize, 0u32);
    unsafe { (bs.get_memory_map)(&mut size, ptr::null_mut(), &mut key, &mut desc_size, &mut version) };
    if desc_size == 0 {
        return Err("GetMemoryMap returned no descriptor size");
    }
    // Slack for descriptors created by this very allocation.
    let capacity = size + 16 * desc_size;
    let mut buf: *mut u8 = ptr::null_mut();
    if is_error(unsafe { (bs.allocate_pool)(LOADER_DATA, capacity, &mut buf) }) {
        return Err("cannot allocate memory map buffer");
    }
    size = capacity;
    if is_error(unsafe { (bs.get_memory_map)(&mut size, buf, &mut key, &mut desc_size, &mut version) }) {
        return Err("GetMemoryMap failed");
    }
    Ok(RawMap { buf, size, desc_size })
}

/// Captures the final memory map and calls ExitBootServices, retrying if the
/// map changed in between (as the specification allows).
unsafe fn exit_boot_services(bs: &BootServices, image: Handle) -> BootResult<RawMap> {
    let (mut size, mut key, mut desc_size, mut version) = (0usize, 0usize, 0usize, 0u32);
    unsafe { (bs.get_memory_map)(&mut size, ptr::null_mut(), &mut key, &mut desc_size, &mut version) };
    let capacity = size + 32 * desc_size.max(48);
    let mut buf: *mut u8 = ptr::null_mut();
    if is_error(unsafe { (bs.allocate_pool)(LOADER_DATA, capacity, &mut buf) }) {
        return Err("cannot allocate final memory map buffer");
    }
    for _ in 0..8 {
        size = capacity;
        if is_error(unsafe { (bs.get_memory_map)(&mut size, buf, &mut key, &mut desc_size, &mut version) }) {
            return Err("final GetMemoryMap failed");
        }
        if unsafe { (bs.exit_boot_services)(image, key) } == SUCCESS {
            return Ok(RawMap { buf, size, desc_size });
        }
    }
    Err("ExitBootServices keeps failing")
}

fn descriptors(map: &RawMap) -> impl Iterator<Item = MemoryDescriptor> + '_ {
    (0..map.size / map.desc_size)
        .map(move |i| unsafe { ptr::read_unaligned(map.buf.add(i * map.desc_size) as *const MemoryDescriptor) })
}

fn region_kind(efi: u32) -> u32 {
    use memory_type::*;
    match efi {
        CONVENTIONAL => region::USABLE,
        LOADER_CODE | LOADER_DATA | BOOT_SERVICES_CODE | BOOT_SERVICES_DATA => region::LOADER_RECLAIMABLE,
        ACPI_RECLAIM => region::ACPI_RECLAIMABLE,
        ACPI_NVS => region::ACPI_NVS,
        MMIO | MMIO_PORT_SPACE => region::MMIO,
        UNUSABLE => region::UNUSABLE,
        PERSISTENT => region::PERSISTENT,
        efi_type::KERNEL_IMAGE => region::KERNEL_IMAGE,
        efi_type::PAGE_TABLES => region::BOOT_PAGE_TABLES,
        efi_type::BOOT_DATA => region::BOOT_DATA,
        _ => region::RESERVED,
    }
}

fn convert_memory_map(map: RawMap, info: &mut BootInfo) {
    let mut n = 0usize;
    for d in descriptors(&map) {
        if d.number_of_pages == 0 {
            continue;
        }
        if n == MAX_REGIONS {
            log!("warning: memory map truncated at {} regions", MAX_REGIONS);
            break;
        }
        info.regions[n] =
            MemoryRegion { base: d.physical_start, pages: d.number_of_pages, kind: region_kind(d.ty), _reserved: 0 };
        n += 1;
    }
    // Sort by base address (insertion sort; n is small), then merge neighbours.
    let regions = &mut info.regions[..n];
    for i in 1..regions.len() {
        let mut j = i;
        while j > 0 && regions[j - 1].base > regions[j].base {
            regions.swap(j - 1, j);
            j -= 1;
        }
    }
    let mut out = 0usize;
    for i in 0..n {
        let r = info.regions[i];
        if out > 0 {
            let prev = &mut info.regions[out - 1];
            if prev.kind == r.kind && prev.end() == r.base {
                prev.pages += r.pages;
                continue;
            }
        }
        info.regions[out] = r;
        out += 1;
    }
    info.region_count = out as u32;
}

unsafe fn enter_kernel(pml4: u64, stack_top: u64, entry: u64, info: u64, nx: bool) -> ! {
    unsafe {
        x86::cli();
        if nx {
            x86::wrmsr(x86::msr::IA32_EFER, x86::rdmsr(x86::msr::IA32_EFER) | x86::msr::EFER_NXE);
        }
        asm!(
            "mov cr3, {pml4}",
            "mov rsp, {stack}",
            "xor ebp, ebp",
            "push rbp",
            "jmp {entry}",
            pml4 = in(reg) pml4,
            stack = in(reg) stack_top,
            entry = in(reg) entry,
            in("rdi") info,
            options(noreturn),
        )
    }
}
