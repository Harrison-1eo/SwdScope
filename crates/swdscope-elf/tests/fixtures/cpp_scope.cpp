#include <stdint.h>
namespace ns { struct C { static uint32_t count; inline static uint32_t inline_count = 77; uint32_t v; }; uint32_t C::count = 44; }
struct S { inline static uint32_t inl = 33; static uint32_t out; }; uint32_t S::out = 55;
template<typename T> struct Tpl { static T tv; }; template<typename T> T Tpl<T>::tv;
template<> uint32_t Tpl<uint32_t>::tv = 66;
int main(){ ns::C c{}; return (int)(ns::C::count + ns::C::inline_count + S::inl + S::out + Tpl<uint32_t>::tv + c.v); }
