struct Empty {};
Empty g_big[1UL<<32];
int main() { return (int)(long)&g_big; }
