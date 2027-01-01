/**
 * @name C and C++ direct callers
 * @description Calls resolved by CodeQL to their target function, as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/cpp-callers
 */

import cpp

from Function caller, FunctionCall call, Function callee
where
  caller = call.getEnclosingFunction() and
  callee = call.getTarget() and
  caller.hasDefinition() and
  callee.hasDefinition()
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getName()
