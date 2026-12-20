#include <stdint.h>
struct __attribute__((packed)) P4 { uint8_t a; uint32_t b:5; };
struct __attribute__((packed)) P5 { uint16_t a; uint32_t b:8; };
struct P4 g_p4; struct P5 g_p5;
int main(void){ return (int)(g_p4.b + g_p5.b); }
