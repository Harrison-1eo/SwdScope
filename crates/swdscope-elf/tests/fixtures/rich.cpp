#include <stdint.h>
namespace ns {
  uint32_t ns_var;
  namespace inner { int32_t deep; }
  struct C { static uint32_t count; uint32_t v; };
  uint32_t C::count;
  uint32_t fn(uint32_t a) { static uint32_t local = 1; local += a; return local; }
}
struct Base { uint32_t b; };
struct Derived : Base { uint32_t d; };
class Cls { public: uint32_t x; public: uint32_t y; public: static uint32_t s; public: static uint32_t sd; };
uint32_t Cls::s; uint32_t Cls::sd;
template<typename T> struct Box { T val; };
enum class Color : uint8_t { Red = 1, Green = 2 };
struct Bits { uint32_t a:3; bool b:1; int64_t c:40; };
extern "C" uint32_t g_c;
uint32_t g_c;
extern "C" uint32_t g_same_addr __attribute__((alias("g_c")));
Box<uint16_t> g_box;
Box<uint32_t> g_box32;
Color g_color;
Derived g_der;
Cls g_cls;
extern "C" uint32_t g_asm;
uint32_t g_asm;
int main() { return (int)(ns::ns_var + ns::inner::deep + ns::C::count + Cls::s + Cls::sd + g_c + g_same_addr + g_asm + g_box.val + g_box32.val + (int)g_color + g_der.b + g_der.d + g_cls.x + g_cls.y + ns::fn(1)); }
