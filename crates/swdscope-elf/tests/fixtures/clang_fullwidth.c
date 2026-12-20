#include <stdint.h>
#include <stdio.h>
struct __attribute__((packed)) S { uint8_t a:5; uint8_t b:1; int8_t c:8; };
struct S g = { .a=1, .b=0, .c=-1 };
int main(void){ printf("g.c=%d bytes=%02x %02x\n", g.c, ((unsigned char*)&g)[0], ((unsigned char*)&g)[1]); return 0; }
