#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>
#include <sys/syscall.h>

// This file is almost twice as large as the resulting binary, but it sure is
// more legible.
//
// Start with some glue to the syscall instruction.

uint64_t
syscall1(uint64_t nr, uint64_t arg) {
	uint64_t ret;
	__asm__ volatile (
		  "syscall"
		  : "=a"(ret)
		  : "a"(nr), "D"(arg)
		  : "rcx", "r11", "memory", "cc");

	return (ret);
}

uint64_t
syscall3(uint64_t nr, uint64_t arg1, uint64_t arg2, uint64_t arg3) {
	uint64_t ret;
	__asm__ volatile (
		  "syscall"
		  : "=a"(ret)
		  : "a"(nr), "D"(arg1), "S"(arg2), "d"(arg3)
		  : "rcx", "r11", "memory", "cc");

	return (ret);
}

// Stand-ins for -ffreestanding's no stdlib.

void
bzero(void *s, size_t n) {
	char *buf = s;
	for (size_t i = 0; i < n; i++) {
		buf[i] = 0x00;
	}
}

size_t
strlen(const char* s) {
	size_t len = 0;
	while (s[len] != '\x00') {
		len += 1;
	}
	return (len);
}

// This test only uses two syscalls.

void
__attribute__((used, noreturn))
exit(int code) {
	(void) syscall1(SYS_exit, code);
	for (;;);
}

ssize_t
write(int fd, const void *buf, size_t count) {
	return (syscall3(SYS_write, fd, (uint64_t)buf, count));
}

int
sched_setaffinity(pid_t pid, size_t cpusetsize, const uint64_t *mask) {
	uint64_t mask_u64 = (uint64_t)mask;
	return (syscall3(SYS_sched_setaffinity, pid, cpusetsize, mask_u64));
}

// Some more C standard-ish definitions.

#define stdout 1
#define stderr 2

int
fputs(const char *buf, int fd) {
	(void) write(fd, buf, strlen(buf));
	return (0);
}

int
puts(const char *buf) {
	return (fputs(buf, stdout));
}

void
panic(char* message) {
	fputs(message, stderr);
	exit(1);
}

// Almost done with the "libc" parts...

__attribute__((used)) int
main(int argc, char** argv);

__attribute__((naked)) void
_start() {
	__asm__ volatile (
	    "mov (%rsp), %edi\n"
	    "lea 8(%rsp), %rsi\n"
	    "call main\n"
	    "mov %eax, %edi\n"
	    "call exit\n"
	);
}

// Prelude done: _I can't believe it's not glibc!_

uint32_t
parse_hex_uint(char *ptr) {
	uint32_t res = 0;

	// An `0x` prefix is optional
	if (ptr[0] == '0' && ptr[1] == 'x') {
		ptr += 2;
	}

	for (int i = 0; i < 8; i++) {
		char digit = *ptr;
		if (digit == 0x00) {
			return (res);
		}

		res *= 16;

		if (digit >= '0' && digit <= '9') {
			res += digit - '0';
		} else {
			// Maybe a character? Normalize to uppercase for
			// simplicity.
			digit &= ~0x20;
			if (digit >= 'A' && digit <= 'F') {
				res += digit - 'A' + 10;
			} else {
				panic("invalid digit\n");
			}
		}

		ptr += 1;
	}

	return (res);
}

void
format_hex_uint(char *out, uint32_t v) {
	out[0] = '0';
	out[1] = 'x';
	out += 2;
	// We'll print all eight digits no matter what, so go in reverse for
	// simplicity.
	for (int i = 0; i < 8; i++) {
		int idx = 7 - i;
		char nibble = v & 0xf;
		if (nibble >= 10) {
			out[idx] = 'a' + (nibble - 10);
		} else {
			out[idx] = '0' + nibble;
		}
		v = v >> 4;
	}
	out += 8;
	*out = '\x00';
}

void
print_reg(char* name, uint32_t value) {
	puts(name);
	puts("=");
	char buf[11];
	format_hex_uint(buf, value);
	puts(buf);
	puts("\n");
}

void
bind_cpu(uint32_t cpuid) {
	// Following in the footsteps of glibc, 128 bytes of mask should do.
	uint64_t mask[16] = {0};

	if (cpuid >= 1024) {
		panic("bad CPU number\n");
	}
	mask[cpuid / 64] |= (uint64_t)1 << (cpuid % 64);

	// If pid is zero, then the calling thread is used.
	int res = sched_setaffinity(0, sizeof(mask), mask);
	if (res != 0) {
		panic("couldn't sched_setaffinity\n");
	}
}

void
_cpuid(uint32_t *eax, uint32_t *ebx, uint32_t *ecx, uint32_t *edx) {
	__asm__ volatile (
	   "cpuid\n"
	   : "=a"(*eax), "=b"(*ebx), "=c"(*ecx), "=d"(*edx)
	   : "0"(*eax), "2"(*ecx)
	);
}

int main(int argc, char** argv) {
	uint32_t eax, ebx, ecx, edx;

	if (argc < 3) {
		panic("usage: cpuid <caller_cpuid> <leaf> [subleaf]\n");
	}

	uint32_t cpuid = parse_hex_uint(argv[1]);
	bind_cpu(cpuid);

	eax = parse_hex_uint(argv[2]);

	puts("cpuid(");
	char buf[11];
	format_hex_uint(buf, eax);
	puts(buf);

	if (argc == 4) {
		ecx = parse_hex_uint(argv[3]);

		puts(".");
		bzero(buf, sizeof(buf));
		format_hex_uint(buf, ecx);
		puts(buf);
	} else {
		ecx = 0;
	}

	puts(")\n");

	_cpuid(&eax, &ebx, &ecx, &edx);

	print_reg("eax", eax);
	print_reg("ebx", ebx);
	print_reg("ecx", ecx);
	print_reg("edx", edx);

	exit(0);
}
