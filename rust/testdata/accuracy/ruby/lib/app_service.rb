require_relative 'math_util'
require_relative 'data_store'

class AppService
  def load_item(key)
    math = MathUtil.new
    total = math.add(1, 2)
    store = DataStore.new
    store.fetch("#{key}:#{total}")
  end
end
