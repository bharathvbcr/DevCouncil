package rx;

class Second {
    static Builder builder() { return new Builder(); }
    static class Builder {
        Builder step() { return this; }
        Second build() { return new Second(); }
    }
}
