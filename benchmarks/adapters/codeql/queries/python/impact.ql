/**
 * @name Python 3-hop transitive callers
 * @description Functions that reach a target function within 1 to 3 call hops, as (caller_file, caller_name, target_name, target_file).
 * @kind table
 * @id devcouncil/python-impact
 */

import python
import semmle.python.dataflow.new.internal.DataFlowDispatch as Dispatch

/** The nearest named function around `s`; lambdas and comprehensions are looked through. */
Function named(Scope s) {
  result = s and not s.getName() in ["lambda", "listcomp", "setcomp", "dictcomp", "genexpr"]
  or
  s.(Function).getName() in ["lambda", "listcomp", "setcomp", "dictcomp", "genexpr"] and
  result = named(s.getEnclosingScope())
}

predicate directCall(Function caller, Function callee) {
  exists(CallNode call |
    Dispatch::resolveCall(call, callee, _) and
    caller = named(call.getScope())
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
