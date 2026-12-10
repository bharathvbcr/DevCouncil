struct App {
    private func helper(_ x: Int) -> Int {
        return x + 1
    }

    private func deadHelper() -> Int {
        return 0
    }

    public func run() -> Int {
        return helper(41)
    }
}
