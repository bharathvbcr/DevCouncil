#include "../include/math_util.hpp"
#include "../include/store.hpp"

static int run_service(int seed, DataStore& store) {
    int sum = fx::math_add(seed, 2);
    return store.fetch(sum);
}

int main() {
    DataStore store;
    return run_service(3, store);
}
