class DataStore
  def fetch(key)
    normalize(key)
  end

  private

  def normalize(key)
    key.strip
  end

  def dead_cleanup
    ""
  end
end
