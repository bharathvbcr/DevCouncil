/**
 * @name Swift direct callers
 * @description Calls resolved by CodeQL to their static target function, as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/swift-callers
 */

import swift

from Function caller, CallExpr call, Function callee
where
  caller = call.getEnclosingFunction() and
  callee = call.getStaticTarget() and
  exists(caller.getName()) and
  exists(callee.getName()) and
  callee.hasBody()
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getName()
