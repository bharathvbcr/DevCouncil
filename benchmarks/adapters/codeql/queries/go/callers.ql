/**
 * @name Go direct callers
 * @description Calls resolved by CodeQL to their target, as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/go-callers
 */

import go

/** The declared function around `e`; function literals are looked through. */
FuncDecl declared(Expr e) {
  result = e.getEnclosingFunction()
  or
  result = declared(e.getEnclosingFunction().(FuncLit))
}

from FuncDecl caller, CallExpr call, Function callee
where
  caller = declared(call) and
  callee = call.getTarget() and
  exists(callee.getFuncDecl())
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getName()
