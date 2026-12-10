package com.fx.store;

public class DataStore {
    public String fetch(String key) {
        return normalize(key);
    }

    private String normalize(String key) {
        return key.trim();
    }

    private String deadCleanup() {
        return "";
    }
}
