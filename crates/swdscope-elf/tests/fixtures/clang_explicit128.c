#ifdef SWDSCOPE_NO_LIBC
typedef __SIZE_TYPE__ size_t;
#else
#include <stdint.h>
#include <stdio.h>
#endif

/* Explicit 127-bit __int128 bitfield: unsupported by the core.  The parser may
 * keep fail-closed (error) or skip only this member, but must never misread
 * it or nearby y. */
struct __attribute__((packed)) E128 {
    unsigned char a:3;
    unsigned short :16;
    unsigned char y:8;
    unsigned __int128 x:127;
};
struct E128 g_e128 = {
    .a = 5,
    .y = 0x5A,
    .x = ((unsigned __int128)1 << 126) | 1,
};

#ifndef SWDSCOPE_NO_LIBC
int main(void) {
    printf("e128: a=%u y=%u size=%zu\n", g_e128.a, g_e128.y, sizeof(g_e128));
    return 0;
}
#endif
