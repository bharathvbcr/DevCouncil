package com.fx.service;

import com.fx.store.DataStore;
import com.fx.util.MathUtil;

public class AppService {
    private final DataStore store;

    public AppService(DataStore store) {
        this.store = store;
    }

    public String loadItem(String key) {
        int total = MathUtil.add(1, 2);
        return this.store.fetch(key + total);
    }

    public static void main(String[] args) {
        DataStore ds = new DataStore();
        AppService svc = new AppService(ds);
        svc.loadItem("k");
    }
}
