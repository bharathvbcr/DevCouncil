#ifndef ENGINE_HPP
#define ENGINE_HPP

namespace acme {

class Engine {
public:
    int compute(int n);
private:
    int refine(int x);
    int unusedPrivateMethod();
};

int doubleValue(int x);

} // namespace acme

#endif
