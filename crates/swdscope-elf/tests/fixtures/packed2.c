#include <stdint.h>
struct __attribute__((packed)) P1 { uint64_t b:33; };
struct __attribute__((packed)) P2 { uint8_t a; uint64_t b:33; };
struct __attribute__((packed)) P3 { uint8_t a; uint32_t b:24; };
struct P1 g_p1; struct P2 g_p2; struct P3 g_p3;
int main(void){ return (int)(g_p1.b + g_p2.b + g_p3.b); }
