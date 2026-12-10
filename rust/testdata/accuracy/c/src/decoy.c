static int internal_scale(int x) {
    return x * 3;
}

int decoy_entry(int x) {
    return internal_scale(x);
}
