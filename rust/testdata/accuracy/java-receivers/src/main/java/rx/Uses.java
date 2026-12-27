package rx;

class Uses {
    private Leaf held;

    Signal constant() { return Signal.RED; }

    /** A parameter named like the type is a value, not the type. */
    int shadowedConstant(Holder Signal) { return Signal.RED; }

    boolean inherited() { Leaf leaf = new Leaf(); return leaf.ready(); }

    boolean inheritedField() { return held.ready(); }

    boolean inheritedOverload() { Leaf leaf = new Leaf(); return leaf.pick("a"); }

    boolean inheritedExternal() { Leaves leaves = new Leaves(); return leaves.isEmpty(); }

    boolean sameReturnOverload() { return new Chain().add(1).done(); }

    boolean splitReturnOverload() { return new Mixed().add(1).done(); }

    Outer nestedBuilder() { return Outer.builder().step().build(); }

    boolean loopElement(Shelf shelf) {
        for (var leaf : shelf.leaves()) { if (leaf.ready()) return true; }
        return false;
    }

    int headOwn() { return Dial.make().size(); }

    int headOther() { return Dial.pane().size(); }

    int headExternal() { return Dial.label().length(); }
}

class Holder {
    int RED = 1;
}
