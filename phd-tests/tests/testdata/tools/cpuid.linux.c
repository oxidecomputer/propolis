#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>
#include <sys/syscall.h>

// Start with some glue to the syscall instruction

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

// Stand-ins for -nostdlib

void
bzero(void *s, size_t n) {
	char *buf = s;
	for (; n > 0; n--) {
		buf[n] = 0x00;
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
__attribute((noreturn))
exit(int code) {
	(void) syscall1(SYS_exit, code);
	for (;;);
}

ssize_t
write(int fd, const void *buf, size_t count) {
	return (syscall3(SYS_write, fd, (uint64_t)buf, count));
}

// Some libc-ish definitions.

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

// Almost done with the "libc" parts..

int
main(int argc, char** argv);

__attribute__((naked)) void
_start() {
	int argc;
	char **argv;
	__asm__ volatile (
	    "mov (%%rsp), %0\n"
	    "lea 8(%%rsp), %1\n"
	    : "=r"(argc), "=r"(argv)
	);

	int res = main(argc, &argv);
	exit(res);
}

// _I can't believe it's not glibc!_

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
			break;
		}

		res *= 16;

		if (digit >= '0' && digit <= '9') {
			res += digit - '0';
		} else {
			// Could be a character.
			// Normalize to uppercase for simplicity.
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
	// Reverse order for simplicity..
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
_cpuid(uint32_t *eax, uint32_t *ebx, uint32_t *ecx, uint32_t *edx) {
	__asm__ volatile (
	    "cpuid\n"
	    : "=a"(*eax), "=b"(*ebx), "=c"(*ecx), "=d"(*edx)
	    : "0"(*eax), "2"(*ecx)
	);
}

int main(int argc, char** argv) {
	uint32_t eax, ebx, ecx, edx;

	if (argc < 2) {
		panic("usage: cpuid <leaf> [subleaf]\n");
	}

	eax = parse_hex_uint(argv[1]);

	puts("cpuid(");
	char buf[11];
	format_hex_uint(buf, eax);
	puts(buf);

	if (argc == 3) {
		ecx = parse_hex_uint(argv[2]);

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
