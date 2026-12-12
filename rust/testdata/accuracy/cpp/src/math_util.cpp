#include "../include/math_util.hpp"

namespace fx {

static int math_scale(int n) {
    return n * 2;
}

static int unused_cpp_helper(int x) {
    return x - 1;
}

int math_add(int a, int b) {
    return math_scale(a + b);
}

}
