/**
 * @name Java and Kotlin 3-hop transitive callers
 * @description Callables that reach a target callable within 1 to 3 call hops, as (caller_file, caller_name, target_name, target_file).
 * @kind table
 * @id devcouncil/java-kotlin-impact
 */

import java

predicate directCall(Callable caller, Callable callee) {
  exists(Call call |
    caller = call.getEnclosingCallable() and
    callee = call.getCallee().getSourceDeclaration() and
    caller.fromSource() and
    callee.fromSource()
  )
}

predicate callsWithin3(Callable caller, Callable target) {
  directCall(caller, target)
  or
  exists(Callable mid | directCall(caller, mid) and directCall(mid, target))
  or
  exists(Callable mid1, Callable mid2 |
    directCall(caller, mid1) and directCall(mid1, mid2) and directCall(mid2, target)
  )
}

from Callable caller, Callable target
where callsWithin3(caller, target)
select caller.getLocation().getFile().getRelativePath(), caller.getName(), target.getName(),
  target.getLocation().getFile().getRelativePath()
