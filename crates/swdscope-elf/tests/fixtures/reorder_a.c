#include <stdint.h>
static int helper(int x) { static uint32_t blk = 111; blk += x; return (int)blk; }
int use_a(void) { return helper(1); }
