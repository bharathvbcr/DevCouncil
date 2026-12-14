#include "math_util.h"

static int math_scale(int n) {
    return n * 2;
}

static int unused_c_helper(int x) {
    return x - 1;
}

int math_add(int a, int b) {
    return math_scale(a + b);
}
