#include "math_ops.h"

static int local_combine(int a, int b) {
    return add_offset(a, b);
}

int main(void) {
    int v = double_value(5);
    return local_combine(v, 3);
}
