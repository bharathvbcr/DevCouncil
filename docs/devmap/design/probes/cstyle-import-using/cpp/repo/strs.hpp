// IN the repo: a named-namespace function (owner tag `int`).
namespace mylib {
inline int trimx(int v) { return v + 1; }
inline int trimx(int v, char c) { return v + c; }
struct T {};
inline int adl(T) { return 1; }
}
