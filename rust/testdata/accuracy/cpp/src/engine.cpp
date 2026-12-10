#include "engine.hpp"

namespace acme {

static int internalScale(int x) {
    return x * 2;
}

static int unusedStaticHelper(int x) {
    return x - 1;
}

int doubleValue(int x) {
    return internalScale(x);
}

int Engine::compute(int n) {
    int base = doubleValue(n);
    return refine(base);
}

int Engine::refine(int x) {
    return x + 2;
}

int Engine::unusedPrivateMethod() {
    return 0;
}

} // namespace acme
