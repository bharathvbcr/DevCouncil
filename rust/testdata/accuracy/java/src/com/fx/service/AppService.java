package com.fx.service;

import com.fx.store.DataStore;
import com.fx.util.MathUtil;
import java.util.function.IntBinaryOperator;
import java.util.function.UnaryOperator;

public class AppService implements Auditable {
    private final DataStore store;

    public AppService(DataStore store) {
        this.store = store;
    }

    public String loadItem(String key) {
        int total = MathUtil.add(1, 2);
        return this.store.fetch(key + total);
    }

    public String describeItem(String key) {
        IntBinaryOperator adder = MathUtil::add;
        UnaryOperator<String> fetcher = this.store::fetch;
        return Auditable.super.auditTag(key);
    }

    public static void main(String[] args) {
        DataStore ds = new DataStore();
        AppService svc = new AppService(ds);
        svc.loadItem("k");
        svc.describeItem("k");
    }
}
