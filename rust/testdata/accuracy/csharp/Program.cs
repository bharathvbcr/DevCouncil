namespace App
{
    public class Program
    {
        public static void Main(string[] args)
        {
            UsedHelper();
        }

        private static int UsedHelper() => 1;

        private static int DeadHelper() => 2;
    }
}
