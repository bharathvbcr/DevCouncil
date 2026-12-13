static int used_helper(void) {
    return 1;
}

static int dead_helper(void) {
    return 2;
}

int main(void) {
    return used_helper();
}
