package com.acme;

public class Service {
    public int compute(int n) {
        int base = Helper.doubleValue(n);
        return refine(base);
    }

    private int refine(int x) {
        return x + 2;
    }

    private int deadServiceMethod() {
        return 0;
    }
}
