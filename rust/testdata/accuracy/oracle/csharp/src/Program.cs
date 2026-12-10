public class Program
{
    private static int Helper(int x)
    {
        return x + 1;
    }

    private static int DeadHelper()
    {
        return 0;
    }

    public static void Main(string[] args)
    {
        Helper(41);
    }
}
