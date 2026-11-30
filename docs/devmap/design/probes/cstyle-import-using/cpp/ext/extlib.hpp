// OUTSIDE the scanned root (reached only through -I ext).
// Owner tag: every ext:: function returns `long`; repo mylib:: returns `int`; repo global returns `char`.
// clang prints the DeclRefExpr's function type but not its namespace, so the return type is the tag.
namespace ext {
inline long trimx(int v) { return v; }
inline long adl(int v) { return v; }
}
