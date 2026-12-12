namespace Fx.Store
{
    public class DataStore
    {
        public string Fetch(string key)
        {
            return Normalize(key);
        }

        private string Normalize(string key)
        {
            return key.Trim();
        }

        private string DeadCleanup()
        {
            return "";
        }
    }
}
