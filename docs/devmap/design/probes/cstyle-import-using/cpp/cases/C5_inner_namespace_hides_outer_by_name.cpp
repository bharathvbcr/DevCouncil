inline int f(int v) { return v; }
namespace n {
inline int f(double v) { return 0; }
inline int app() { return f(1); }
}
