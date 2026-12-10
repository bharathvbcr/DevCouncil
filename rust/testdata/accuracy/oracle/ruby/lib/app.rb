class App
  def run
    helper(41)
  end

  private

  def helper(x)
    x + 1
  end

  def dead_helper
    0
  end
end
