require_relative "helper"
require_relative "service"

class App
  def run(n)
    svc = Service.new
    total = svc.compute(n)
    doubled = Helper.double_value(total)
    format_output(doubled)
  end

  private

  def format_output(v)
    Helper.format_value(v)
  end

  def unused_private_helper(x)
    x + 1
  end
end
