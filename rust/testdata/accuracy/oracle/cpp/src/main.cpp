namespace {
int helper(int x) {
    return x + 1;
}

int dead_helper() {
    return 0;
}
}

int main() {
    return helper(41);
}
