static int helper(int x) {
    return x + 1;
}

static int dead_helper(void) {
    return 0;
}

int main(void) {
    return helper(41);
}
