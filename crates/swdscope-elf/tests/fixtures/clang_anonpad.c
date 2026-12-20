#include <stdint.h>

/* The high-risk case: Clang 10 completely omits the unnamed `:2` padding DIE
 * and also emits the full-width x:16 and y:8 bitfields without bit_size or
 * bit_offset. */
struct __attribute__((packed)) P {
    uint8_t a:3;
    uint8_t :2;
    uint16_t x:16;
    int8_t y:8;
};
struct P g_pad = { .a = 5, .x = 43981, .y = -9 };

/* A trailing ordinary member after the ambiguous full-width fields: its own
 * byte offset is forced by the parent end and may be recovered safely. */
struct __attribute__((packed)) T {
    uint8_t a:3;
    uint8_t :2;
    uint16_t x:16;
    int8_t y:8;
    int8_t z;
};
struct T g_tail = { .a = 5, .x = 43981, .y = -9, .z = 0x5A };

/* Two leading bitfields followed by an attribute-less full-width field whose
 * start depends on omitted unnamed padding if the parent has spare tail bits. */
struct __attribute__((packed)) TailSlack {
    uint8_t a:5;
    uint8_t b:1;
    int8_t c:8;
};
struct TailSlack g_slack = { .a = 1, .b = 0, .c = -1 };

/* Hidden unnamed padding and an invisible full-width bitfield without any
 * explicit named bitfield DIE at all. */
struct __attribute__((packed)) NoExplicit {
    uint8_t a;
    uint16_t :2;
    uint16_t x:16;
    int8_t y;
};
struct NoExplicit g_noexp = { .a = 0x11, .x = 0xABCD, .y = 0x55 };

struct __attribute__((packed)) NoExplicit2 {
    uint8_t a;
    uint8_t :2;
    uint16_t x:16;
};
struct NoExplicit2 g_noexp2 = { .a = 0x22, .x = 0xABCD };

/* Hidden padding large enough to push the invisible full-width bitfield into
 * the next byte. */
struct __attribute__((packed)) PadSpan {
    uint8_t a:3;
    uint16_t :10;
    uint16_t x:16;
};
struct PadSpan g_span = { .a = 5, .x = 0xABCD };

/* A union's bitfield alternatives all start at bit 0, so a plain uint16 read
 * at byte 0 is still exact even though the DIE omits bit_size. */
union U {
    uint8_t a:3;
    uint8_t :2;
    uint16_t x:16;
};
union U g_union = { .x = 0xABCD };

/* Nested packed aggregate: the inner aggregate uses the same layout proof while
 * the outer aggregate's ordinary byte-addressed members stay intact. */
struct __attribute__((packed)) Inner {
    uint8_t a:3;
    uint8_t :2;
    uint16_t x:16;
};
struct __attribute__((packed)) Outer {
    uint8_t tag;
    struct Inner in;
    int8_t tail;
};
struct Outer g_nest = { .tag = 0x33, .in = { .a = 5, .x = 43981 }, .tail = 0x66 };

/* Attribute-less uint64_t x:64 whose physical start is shifted by omitted
 * padding and crosses an 8-byte boundary. */
struct __attribute__((packed)) Cross {
    uint64_t a:60;
    uint8_t :1;
    uint64_t x:64;
};
struct Cross g_cross = { .a = 0x0123456789ABCDEULL, .x = 0x0123456789ABCDEFULL };

int main(void) {
    return (int)(g_pad.a + g_tail.z + g_slack.c + g_noexp.y + g_noexp2.a +
                 g_span.a + g_union.x + g_nest.tail + (int)g_cross.a);
}
