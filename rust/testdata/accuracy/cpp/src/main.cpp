#include "engine.hpp"

static int runWorkflow(int n) {
    acme::Engine eng;
    return eng.compute(n);
}

int main() {
    return runWorkflow(5);
}
