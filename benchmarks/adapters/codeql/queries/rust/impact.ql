/**
 * @name Rust 3-hop transitive callers
 * @description Functions that reach a target function within 1 to 3 call hops, as (caller_file, caller_name, target_name, target_file).
 * @kind table
 * @id devcouncil/rust-impact
 */

import rust

/** The named function around `n`; closures are looked through. */
Function named(AstNode n) {
  result = n.getEnclosingCallable()
  or
  result = named(n.getEnclosingCallable().(ClosureExpr))
}

predicate directCall(Function caller, Function callee) {
  exists(Call call |
    callee = call.getStaticTarget() and
    callee.fromSource() and
    caller = named(call)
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
select caller.getLocation().getFile().getRelativePath(), caller.getName().getText(),
  target.getName().getText(), target.getLocation().getFile().getRelativePath()
