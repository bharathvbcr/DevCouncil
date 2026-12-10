#include "math_ops.h"

static int internal_scale(int x) {
    return x * 2;
}

static int unused_static_helper(int x) {
    return x - 1;
}

int double_value(int x) {
    return internal_scale(x);
}

int add_offset(int x, int y) {
    return x + y;
}
