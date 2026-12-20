#include <stdint.h>
struct ZeroMid { uint32_t a; uint16_t z[0]; uint32_t b; };
struct ZeroMid g_zf = { .a = 0x11223344u, .b = 0x55667788u };
struct W33 { uint32_t a; uint8_t w[1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1][1]; uint32_t after; };
struct W33 g_w33 = { .a = 0x12345678u, .after = 0x9ABCDEF0u };
int main(void) { return (int)(g_zf.a + g_zf.b + g_w33.a + g_w33.after); }
