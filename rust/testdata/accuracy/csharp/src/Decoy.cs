namespace Other;

public static class Decoy
{
    public static int DoubleValue(int x)
    {
        return x * 3;
    }

    private static int Refine(int x)
    {
        return x - 1;
    }
}
