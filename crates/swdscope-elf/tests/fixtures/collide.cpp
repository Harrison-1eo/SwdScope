#include <stdint.h>
uint32_t pre[PADSIZE];
namespace A { uint32_t x; }
namespace B { uint32_t x; }
struct S1 { static uint32_t count; }; uint32_t S1::count;
struct S2 { static uint32_t count; }; uint32_t S2::count;
int main() { return (int)(A::x + B::x + S1::count + S2::count + pre[0]); }
