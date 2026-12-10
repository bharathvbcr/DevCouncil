package com.other;

public class Decoy {
    public static int doubleValue(int x) {
        return x * 3;
    }

    private int refine(int x) {
        return x - 1;
    }
}
