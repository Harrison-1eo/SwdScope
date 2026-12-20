#ifdef SWDSCOPE_NO_LIBC
typedef __SIZE_TYPE__ size_t;
#else
#include <stdint.h>
#include <stdio.h>
#endif

/* Hidden unnamed padding shifts the attribute-less full-width y and the
 * attribute-less full-width __int128 x.  x has no representable core scalar
 * and must never act as a fixed byte anchor; y must be safely skipped. */
struct __attribute__((packed)) X1 {
    unsigned char a:3;
    unsigned int :16;
    unsigned char y:8;
    unsigned __int128 x:128;
};
struct X1 g_x1 = {
    .a = 5,
    .y = 0x5A,
    .x = (((unsigned __int128)0x0123456789ABCDEFULL) << 64) | 0x1122334455667788ULL,
};

#ifndef SWDSCOPE_NO_LIBC
int main(void) {
    const unsigned char *p = (const unsigned char *)&g_x1;
    printf("x1: a=%u y=%u size=%zu bytes=", g_x1.a, g_x1.y, sizeof(g_x1));
    for (size_t i = 0; i < sizeof(g_x1); i++) {
        printf("%02x", p[i]);
    }
    printf("\n");
    return 0;
}
#endif
