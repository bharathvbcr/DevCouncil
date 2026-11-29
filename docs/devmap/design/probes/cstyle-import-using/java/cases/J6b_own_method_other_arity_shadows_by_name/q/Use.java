package q;
import static lib.Ext.single;
public class Use {
  static String single(String s, int n) { return "own"; }
  String g(String s) { return single(s); }
}
