package q;
import static lib.Ext.m5;
public class B5OwnMethodShadows {
  static String m5(String s) { return "own"; }
  String g(String s) { return m5(s); }
}
