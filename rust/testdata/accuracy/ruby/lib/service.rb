require_relative "helper"

class Service
  def compute(n)
    base = Helper.double_value(n)
    refine(base)
  end

  private

  def refine(x)
    x + 2
  end

  def dead_service_method
    0
  end
end
