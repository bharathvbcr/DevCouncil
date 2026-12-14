#include "store.h"

static int normalize_id(int id) {
    return id > 0 ? id : 0;
}

static int dead_store_reset(void) {
    return 0;
}

int store_fetch(int id) {
    return normalize_id(id);
}
