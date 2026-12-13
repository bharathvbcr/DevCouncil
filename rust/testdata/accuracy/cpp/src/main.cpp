static int used_helper() {
    return 1;
}

static int dead_helper() {
    return 2;
}

int main() {
    return used_helper();
}
