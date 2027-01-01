/**
 * @name Swift 3-hop transitive callers
 * @description Functions that reach a target function within 1 to 3 call hops, as (caller_file, caller_name, target_name, target_file).
 * @kind table
 * @id devcouncil/swift-impact
 */

import swift

predicate directCall(Function caller, Function callee) {
  exists(CallExpr call |
    caller = call.getEnclosingFunction() and
    callee = call.getStaticTarget() and
    exists(caller.getName()) and
    exists(callee.getName()) and
    callee.hasBody()
  )
}

predicate callsWithin3(Function caller, Function target) {
  directCall(caller, target)
  or
  exists(Function mid | directCall(caller, mid) and directCall(mid, target))
  or
  exists(Function mid1, Function mid2 |
    directCall(caller, mid1) and directCall(mid1, mid2) and directCall(mid2, target)
  )
}

from Function caller, Function target
where callsWithin3(caller, target)
select caller.getLocation().getFile().getRelativePath(), caller.getName(), target.getName(),
  target.getLocation().getFile().getRelativePath()
