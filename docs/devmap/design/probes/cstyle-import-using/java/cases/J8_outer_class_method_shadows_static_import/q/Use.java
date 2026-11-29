package q;
import static lib.Ext.single;
public class Use {
  static String single(String s) { return "outer"; }
  class In { String g(String s) { return single(s); } }
}
