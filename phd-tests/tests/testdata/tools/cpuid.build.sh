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
# `-static -nostdlib` because we don't even want all of crt1.o.
# `-ffreestanding` because we define replacement strlen and bzero.
gcc -Os -flto \
	-fno-asynchronous-unwind-tables -fno-unwind-tables \
	-Wl,-z,noseparate-code -fcf-protection=none -Wl,--build-id=none \
	-nostdlib -static -ffreestanding \
	-Wall -Wpedantic \
	-s -o cpuid.linux.bin cpuid.linux.c
