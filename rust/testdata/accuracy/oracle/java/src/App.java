public class App {
    private static int helper(int x) {
        return x + 1;
    }

    private static int deadHelper() {
        return 0;
    }

    public static void main(String[] args) {
        helper(41);
    }
}
