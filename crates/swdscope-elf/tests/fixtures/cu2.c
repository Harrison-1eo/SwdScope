extern int use1(void);
static int k = 9;
int g_used = 1;
int main(void) { return use1() + k + g_used; }
