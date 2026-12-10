namespace other {

static int internalScale(int x) {
    return x * 3;
}

int decoyEntry(int x) {
    return internalScale(x);
}

} // namespace other
