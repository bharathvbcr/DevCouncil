object App {
  private def helper(x: Int): Int = x + 1

  private def deadHelper(): Int = 0

  def main(args: Array[String]): Unit = {
    helper(41)
  }
}
