#pragma once

class DataStore {
public:
    int fetch(int id) {
        return normalize(id);
    }
private:
    int normalize(int id) {
        return id > 0 ? id : 0;
    }
    int dead_cleanup() {
        return 0;
    }
};
