/**
 * @name JavaScript and TypeScript 3-hop transitive callers
 * @description Functions that reach a target function within 1 to 3 call hops, as (caller_file, caller_name, target_name, target_file).
 * @kind table
 * @id devcouncil/javascript-impact
 */

import javascript

/** The nearest named function around `f`, itself included. */
Function named(Function f) {
  result = f and exists(f.getName())
  or
  not exists(f.getName()) and result = named(f.getEnclosingContainer())
}

predicate directCall(Function caller, Function callee) {
  exists(DataFlow::InvokeNode call |
    callee = call.getACallee() and
    caller = named(call.getContainer())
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
where callsWithin3(caller, target) and exists(target.getName())
select caller.getLocation().getFile().getRelativePath(), caller.getName(), target.getName(),
  target.getLocation().getFile().getRelativePath()
