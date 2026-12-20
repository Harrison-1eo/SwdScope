typedef unsigned char uint8_t; typedef signed char int8_t; typedef unsigned short uint16_t; typedef short int16_t; typedef unsigned int uint32_t; typedef int int32_t; typedef unsigned long long uint64_t; typedef long long int64_t;
typedef uint32_t u32;
typedef volatile float vf32;

enum Mode { MODE_NEG = -3, MODE_ZERO = 0, MODE_BIG = 100000 };
typedef enum { A = 1, B = 2 } TinyEnum;

struct Inner { uint16_t lo; int8_t hi; };
union Choice { uint32_t word; float flt; uint8_t bytes[4]; };

struct Weird {
    uint8_t a;
    uint32_t b:5;
    uint32_t c:11;
    uint16_t d:7;
    int16_t e:9;
    uint64_t f:33;
    uint8_t tail;
};


struct Anon {
    uint8_t kind;
    union {
        uint32_t raw;
        struct { uint16_t low; uint16_t high; };
    };
    struct { uint8_t x; uint8_t y; };
};

struct Flex { uint32_t len; uint8_t data[]; };
struct ZeroArr { uint32_t len; uint16_t items[0]; };

typedef struct { const uint16_t max; volatile int32_t gain; } Tuned;

struct Outer {
    struct Inner inner;
    union Choice ch;
    struct Inner arr[2][3];
    uint32_t matrix[2][3];
    int8_t lut[5];
    Tuned tuned;
    enum Mode mode;
    TinyEnum tiny;
    struct Inner *ptr;
    uint32_t bits2:3;
    _Bool flag:1;
    const uint32_t ro_bits:4;
    uint32_t :0;
    uint32_t after_zero:2;
    char tail[3];
    int32_t last;
};

u32 g_u32 = 1;
static u32 s_file = 2;
const u32 g_const = 3;
volatile float g_vfloat = 1.0f;
struct Weird g_weird;
struct Anon g_anon;
struct Flex g_flex;
struct ZeroArr g_zero;
struct Outer g_outer;
struct Inner g_inner_arr[4];
uint64_t g_u64;
int64_t g_i64;
double g_f64;
float g_f32;
uint16_t g_u16;
int16_t g_i16;
int8_t g_i8;
uint8_t g_u8;
_Bool g_bool;
char g_char;
int *g_ptr;
enum Mode g_mode;
TinyEnum g_tiny;
struct ZeroArr g_zero_arr[2];
struct OnlyComplex { __int128 big; };
struct OnlyComplex g_only_complex;
struct OnlyComplex g_only_complex_arr[1000000];

static u32 fn_static(void) { static u32 in_fn = 7; return in_fn; }

int main(void) {
    { static u32 blk = 9; g_u32 += blk; }
    { static u32 blk = 10; g_u32 += blk; }
    static u32 main_static = 11;
    return (int)(g_u32 + fn_static() + main_static);
}
