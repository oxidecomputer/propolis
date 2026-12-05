#! /usr/bin/bash

# This script was used to build the neighboring `cpuid.linux` binary in this
# directory. It is written in terms of GCC 13.3 on a relatively recent Ubuntu,
# to produce the Linux-targeting `cpuid` tool.
#
# `-flto` to encourage gcc to inline and discard unused functions.
# Unwind tables flags to remove `.eh_frame`.
# `-Wl,-z,noseparate-code` to put .rodata and .text into a single segment, lest
# both each be ~4k of zeroes.
# `-fcf-protection=none` to avoid `.note.gnu.property` (for CFG)
# `-Wl,--build-id=none` to avoid `.note.gnu.build-id`
# `-ffreestanding` to not depend on any guest particulars. Any Linux will do.
gcc -Os -flto \
	-fno-asynchronous-unwind-tables -fno-unwind-tables \
	-Wl,-z,noseparate-code -fcf-protection=none -Wl,--build-id=none \
	-freestanding \
	-Wall -Wpedantic \
	-o cpuid.linux.bin cpuid.linux.c
