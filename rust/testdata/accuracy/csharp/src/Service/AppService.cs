using Fx.Store;
using Fx.Util;

namespace Fx.Service
{
    public class AppService
    {
        private readonly DataStore _store;

        public AppService(DataStore store)
        {
            _store = store;
        }

        public string LoadItem(string key)
        {
            int total = MathUtil.Add(1, 2);
            return _store.Fetch(key + total);
        }

        public static void Main(string[] args)
        {
            var ds = new DataStore();
            var svc = new AppService(ds);
            svc.LoadItem("k");
        }
    }
}
