package com.acme;

public class Main {
    public static void main(String[] args) {
        Service svc = new Service();
        int total = svc.compute(4);
        int doubled = Helper.doubleValue(total);
        recordResult(doubled);
    }

    private static void recordResult(int v) {
        Helper.formatValue(v);
    }

    private static int unusedPrivateHelper(int x) {
        return x + 1;
    }
}
