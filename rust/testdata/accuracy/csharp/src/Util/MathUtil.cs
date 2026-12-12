namespace Fx.Util
{
    public static class MathUtil
    {
        public static int Add(int a, int b)
        {
            return Scale(a + b);
        }

        private static int Scale(int n)
        {
            return n * 2;
        }

        private static int UnusedHelper(int x)
        {
            return x - 1;
        }
    }
}
