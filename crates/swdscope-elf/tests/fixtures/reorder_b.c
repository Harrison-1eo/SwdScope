#include <stdint.h>
static int helper(int x) { static uint32_t blk = 222; blk += x; return (int)blk; }
int use_b(void) { return helper(2); }
