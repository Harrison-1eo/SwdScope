#include <stdint.h>
uint32_t pre[PADSIZE] = {1};
int main(void) { { static uint32_t blk = 1; pre[0] += blk; } { static uint32_t blk = 2; pre[0] += blk; } return (int)pre[0]; }
