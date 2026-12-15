package com.fx.store;

public class DataStore extends BaseStore {
    public String fetch(String key) {
        return normalize(key);
    }

    private String normalize(String key) {
        return super.formatKey(key);
    }

    private String deadCleanup() {
        return "";
    }
}
