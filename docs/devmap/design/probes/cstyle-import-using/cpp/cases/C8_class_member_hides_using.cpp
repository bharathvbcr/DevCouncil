#include "extlib.hpp"
using ext::trimx;
struct C {
  int trimx(int a, int b) { return a + b; }
  int app(int v) { return trimx(v); }
};
