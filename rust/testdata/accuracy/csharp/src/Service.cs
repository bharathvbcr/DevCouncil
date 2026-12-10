namespace Acme;

public class Service
{
    public int Compute(int n)
    {
        int b = Helper.DoubleValue(n);
        return Refine(b);
    }

    private int Refine(int x)
    {
        return x + 2;
    }

    private int DeadServiceMethod()
    {
        return 0;
    }
}
