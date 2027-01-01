/**
 * @name Go 3-hop transitive callers
 * @description Functions that reach a target function within 1 to 3 call hops, as (caller_file, caller_name, target_name, target_file).
 * @kind table
 * @id devcouncil/go-impact
 */

import go

/** The declared function around `e`; function literals are looked through. */
FuncDecl declared(Expr e) {
  result = e.getEnclosingFunction()
  or
  result = declared(e.getEnclosingFunction().(FuncLit))
}

predicate directCall(FuncDecl caller, FuncDecl callee) {
  exists(CallExpr call, Function target |
    caller = declared(call) and
    target = call.getTarget() and
    callee = target.getFuncDecl()
  )
}

predicate callsWithin3(FuncDecl caller, FuncDecl target) {
  directCall(caller, target)
  or
  exists(FuncDecl mid | directCall(caller, mid) and directCall(mid, target))
  or
  exists(FuncDecl mid1, FuncDecl mid2 |
    directCall(caller, mid1) and directCall(mid1, mid2) and directCall(mid2, target)
  )
}

from FuncDecl caller, FuncDecl target
where callsWithin3(caller, target)
select caller.getLocation().getFile().getRelativePath(), caller.getName(), target.getName(),
  target.getLocation().getFile().getRelativePath()
