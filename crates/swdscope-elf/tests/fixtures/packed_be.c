typedef unsigned char uint8_t;
typedef unsigned short uint16_t;
typedef unsigned int uint32_t;
typedef unsigned long long uint64_t;

struct __attribute__((packed)) P {
    uint8_t a;
    uint32_t b : 5;
    uint32_t c : 12;
    uint64_t d : 40;
    uint16_t e;
};

struct P g_packed_be;

int main(void) { return (int)g_packed_be.d; }
