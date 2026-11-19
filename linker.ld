/* Kernel is loaded by a Multiboot v1 loader at 1 MiB, identity mapped. */
ENTRY(_start)

SECTIONS
{
    . = 1M;
    __kernel_start = .;

    .text : ALIGN(4K)
    {
        KEEP(*(.multiboot))     /* must be within the first 8 KiB of the file */
        *(.text._start)
        *(.text .text.*)
    }

    .rodata : ALIGN(4K)
    {
        *(.rodata .rodata.*)
    }

    /* [__kernel_start, __ro_end) is mapped read-only by mm::paging. */
    . = ALIGN(4K);
    __ro_end = .;

    .data : ALIGN(4K)
    {
        *(.data .data.*)
    }

    .bss : ALIGN(4K)
    {
        __bss_start = .;
        *(COMMON)
        *(.bss .bss.*)
        __bss_end = .;
    }

    . = ALIGN(4K);
    __kernel_end = .;

    /DISCARD/ : { *(.eh_frame) *(.comment) }
}
