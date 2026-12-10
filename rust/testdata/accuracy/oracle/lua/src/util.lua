local function helper(x)
  return x + 1
end

local function dead_helper()
  return 0
end

local M = {}
function M.run()
  return helper(41)
end
return M
