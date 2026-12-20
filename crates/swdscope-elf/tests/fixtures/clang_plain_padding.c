#ifdef SWDSCOPE_NO_LIBC
typedef unsigned char uint8_t;
typedef unsigned int uint32_t;
typedef __SIZE_TYPE__ size_t;
#else
#include <stdint.h>
#include <stdio.h>
#endif

/* Clang 10 omits the unnamed :2 DIE and emits x as an attribute-less uint8_t
 * at byte 1 even though x physically lives at bits 10..17.  A natural-layout
 * fast path wrongly considered this ordinary; the strict proof must skip a/x
 * and keep only the forced aligned z member. */
struct __attribute__((packed)) P {
    uint8_t a;
    uint8_t :2;
    uint8_t x:8;
    uint32_t z __attribute__((aligned(4)));
};
struct P g_p = { .a = 0x11, .x = 0x22, .z = 0x11223344u };

/* Variant with packed on x:8 itself; no DW_AT_alignment is emitted. */
struct __attribute__((packed)) P2 {
    uint8_t a;
    uint8_t :2;
    uint8_t x:8 __attribute__((packed));
    uint32_t z __attribute__((aligned(4)));
};
struct P2 g_p2 = { .a = 0x33, .x = 0x44, .z = 0x55667788u };

#ifndef SWDSCOPE_NO_LIBC
int main(void) {
    const unsigned char *p = (const unsigned char *)&g_p;
    const unsigned char *p2 = (const unsigned char *)&g_p2;
    printf("p: a=%u x=%u z=%08x size=%zu bytes=%02x %02x %02x %02x %02x %02x %02x %02x\n",
           g_p.a, g_p.x, g_p.z, sizeof(g_p), p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
    printf("p2: a=%u x=%u z=%08x size=%zu bytes=%02x %02x %02x %02x %02x %02x %02x %02x\n",
           g_p2.a, g_p2.x, g_p2.z, sizeof(g_p2), p2[0], p2[1], p2[2], p2[3], p2[4], p2[5], p2[6], p2[7]);
    return 0;
}
#endif
