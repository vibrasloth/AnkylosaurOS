//! Multiboot v1 header and 32-bit entry point.
//!
//! The loader (QEMU `-kernel`, iPXE, or SYSLINUX mboot.c32) drops us in 32-bit
//! protected mode, paging off, with EAX = 0x2BADB002 and EBX = &multiboot_info.

use core::arch::global_asm;

global_asm!(
    r#"
    .set MB_MAGIC, 0x1BADB002
    .set MB_FLAGS, 0x00000003          /* page-align modules | provide memory map */

    .section .multiboot, "a"
    .p2align 2
    .long MB_MAGIC
    .long MB_FLAGS
    .long -(MB_MAGIC + MB_FLAGS)

    .section .text._start, "ax"
    .global _start
_start:
    cli
    mov esp, offset __stack_top
    xor ebp, ebp
    push ebx                            /* multiboot info pointer */
    push eax                            /* multiboot magic */
    call kmain
.Lhang:
    cli
    hlt
    jmp .Lhang

    .section .bss.stack, "aw", @nobits
    .p2align 4
__stack_bottom:
    .skip 64 * 1024
__stack_top:
"#
);
