enum Small { S_A = 0, S_B = 1, S_C = 200 };
enum Neg { N_A = -1, N_B = 5 };
struct WithEnumBits { enum Small s: 4; enum Neg n: 3; unsigned char c; };
enum Small g_small; enum Neg g_neg; struct WithEnumBits g_web;
int main(void){ return (int)(g_small + g_neg + g_web.s + g_web.n + g_web.c); }
