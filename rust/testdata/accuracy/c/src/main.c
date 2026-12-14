#include "../include/math_util.h"
#include "../include/store.h"

static int run_service(int seed) {
    int sum = math_add(seed, 2);
    return store_fetch(sum);
}

int main(void) {
    return run_service(3);
}
