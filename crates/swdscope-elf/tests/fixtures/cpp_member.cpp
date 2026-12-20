struct S {
  int f() { static int c = 1; c++; return c; }
  static int g() { static int d = 5; d++; return d; }
};
S g_s;
int main() { return g_s.f() + S::g(); }
