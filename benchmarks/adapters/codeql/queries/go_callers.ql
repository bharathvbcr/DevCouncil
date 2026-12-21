/**
 * @name Go direct callers
 * @description Lists direct function call edges as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/go-callers
 */

import go

from FuncDecl caller, CallExpr call, Function callee
where
  call.getEnclosingFunction() = caller and
  call.getTarget() = callee
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getName()
