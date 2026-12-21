/**
 * @name JavaScript/TypeScript direct callers
 * @description Lists direct function call edges as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/javascript-callers
 */

import javascript

from Function caller, CallExpr call
where
  call.getEnclosingFunction() = caller and
  exists(caller.getName()) and
  exists(call.getCalleeName())
select caller.getLocation().getFile().getRelativePath(), caller.getName(), call.getCalleeName()
