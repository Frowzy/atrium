/* Keel kernel image layout: top 2 GiB, one page-aligned segment per
   permission class so Ignition and Keel can map them W^X. */
ENTRY(keel_entry)

PHDRS {
    text   PT_LOAD FLAGS(5);   /* R X */
    rodata PT_LOAD FLAGS(4);   /* R   */
    data   PT_LOAD FLAGS(6);   /* R W */
}

SECTIONS {
    . = 0xFFFFFFFF80000000;
    __kernel_start = .;

    .text : ALIGN(4K) { *(.text.entry) *(.text .text.*) } :text
    . = ALIGN(4K);
    __text_end = .;

    .rodata : ALIGN(4K) { *(.rodata .rodata.*) *(.data.rel.ro .data.rel.ro.*) *(.got .got.*) } :rodata
    . = ALIGN(4K);
    __rodata_end = .;

    .data : ALIGN(4K) { *(.data .data.*) } :data
    .bss : ALIGN(4K) { *(.bss .bss.*) *(COMMON) } :data
    . = ALIGN(4K);
    __kernel_end = .;

    /DISCARD/ : { *(.comment) *(.eh_frame*) *(.note*) }
}
