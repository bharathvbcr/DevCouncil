package rx;

import java.util.ArrayList;
import java.util.List;

class Node {
    boolean ready() { return true; }
    boolean pick(String q) { return true; }
    boolean pick(int at) { return false; }
}

class Leaf extends Node {
}

/** Same member names as {@link Node}, unrelated. */
class Pane {
    boolean ready() { return false; }
    boolean pick(String q) { return false; }
    int size() { return 0; }
    boolean isEmpty() { return false; }
}

/** Its supertype is the JDK's: nothing in this repository answers for it. */
class Leaves extends ArrayList<Leaf> {
}

enum Signal { RED, GREEN }

enum Lamp { RED, AMBER }

class Chain {
    Chain add(int v) { return this; }
    Chain add(String v) { return this; }
    boolean done() { return true; }
}

class Mixed {
    Chain add(int v) { return new Chain(); }
    Pane add(String v) { return new Pane(); }
    boolean done() { return false; }
}

class Outer {
    static Builder builder() { return new Builder(); }
    static class Builder {
        Builder step() { return this; }
        Outer build() { return new Outer(); }
    }
}

class Dial {
    static String label() { return ""; }
    static Pane pane() { return new Pane(); }
    static Dial make() { return new Dial(); }
    int size() { return 1; }
    int length() { return 1; }
}

class Shelf {
    List<Leaf> leaves() { return new ArrayList<>(); }
}
