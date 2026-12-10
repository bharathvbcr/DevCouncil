class App {
    private fun helper(x: Int): Int {
        return x + 1
    }

    private fun deadHelper(): Int {
        return 0
    }

    fun run(): Int {
        return helper(41)
    }
}
