#ifdef SWDSCOPE_NO_LIBC
typedef unsigned int uint32_t;
typedef __SIZE_TYPE__ size_t;
#else
#include <cstdint>
#include <cstdio>
using std::size_t;
using std::uint32_t;
#endif

/* char16_t/char32_t use DW_ATE_UTF.  They are integer storage for layout
 * purposes, never fixed byte anchors and never emitted by the core. */
struct __attribute__((packed)) XUtf16 {
    unsigned char a:3;
    unsigned short :16;
    unsigned char y:8;
    char16_t x;
};
struct XUtf16 g_xutf16 = { 5, 0x5A, u'A' };

struct __attribute__((packed)) XUtf32 {
    unsigned char a:3;
    unsigned short :16;
    unsigned char y:8;
    char32_t x;
};
struct XUtf32 g_xutf32 = { 5, 0x5A, U'B' };

struct __attribute__((packed)) XUtf16Bf {
    unsigned char a:3;
    unsigned short :16;
    unsigned char y:8;
    char16_t x:16;
};
struct XUtf16Bf g_xutf16bf = { 5, 0x5A, u'C' };

/* bool:8 and enum :8 are integer-class storage candidates. */
struct __attribute__((packed)) XBool8 {
    unsigned char a:3;
    unsigned short :16;
    unsigned char y:8;
    bool x:8;
};
struct XBool8 g_xbool8 = { 5, 0x5A, true };

enum class EBool : bool { Zero = false, One = true };
struct __attribute__((packed)) XEnumBool {
    unsigned char a:3;
    unsigned short :16;
    unsigned char y:8;
    EBool x:8;
};
struct XEnumBool g_xenumbool = { 5, 0x5A, EBool::One };

enum class EU32 : uint32_t { One = 1 };
struct __attribute__((packed)) XEnum32 {
    unsigned char a:3;
    unsigned short :16;
    unsigned char y:8;
    EU32 x;
};
struct XEnum32 g_xenum32 = { 5, 0x5A, EU32::One };

#ifndef SWDSCOPE_NO_LIBC
static void dump(const char *name, const void *ptr, std::size_t n) {
    const unsigned char *p = static_cast<const unsigned char *>(ptr);
    std::printf("%s size=%zu bytes=", name, n);
    for (std::size_t i = 0; i < n; i++) {
        std::printf("%02x", p[i]);
    }
    std::printf("\n");
}

int main() {
    std::printf("xutf16: y=%u\n", (unsigned)g_xutf16.y);
    std::printf("xutf32: y=%u\n", (unsigned)g_xutf32.y);
    std::printf("xutf16bf: y=%u\n", (unsigned)g_xutf16bf.y);
    std::printf("xbool8: y=%u x=%d\n", (unsigned)g_xbool8.y, (int)g_xbool8.x);
    std::printf("xenumbool: y=%u x=%d\n", (unsigned)g_xenumbool.y, (int)g_xenumbool.x);
    std::printf("xenum32: y=%u\n", (unsigned)g_xenum32.y);
    dump("xutf16", &g_xutf16, sizeof(g_xutf16));
    dump("xutf32", &g_xutf32, sizeof(g_xutf32));
    dump("xutf16bf", &g_xutf16bf, sizeof(g_xutf16bf));
    dump("xbool8", &g_xbool8, sizeof(g_xbool8));
    dump("xenumbool", &g_xenumbool, sizeof(g_xenumbool));
    dump("xenum32", &g_xenum32, sizeof(g_xenum32));
    return 0;
}
#endif
