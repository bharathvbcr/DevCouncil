namespace Acme;

public class Program
{
    public static void Main(string[] args)
    {
        var svc = new Service();
        int total = svc.Compute(4);
        int doubled = Helper.DoubleValue(total);
        RecordResult(doubled);
    }

    private static void RecordResult(int v)
    {
        Helper.FormatValue(v);
    }

    private static int UnusedPrivateHelper(int x)
    {
        return x + 1;
    }
}
