/**
 * @name Rust direct callers
 * @description Calls resolved by CodeQL to a static target, as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/rust-callers
 */

import rust

/** The named function around `n`; closures are looked through. */
Function named(AstNode n) {
  result = n.getEnclosingCallable()
  or
  result = named(n.getEnclosingCallable().(ClosureExpr))
}

from Function caller, Call call, Function callee
where
  callee = call.getStaticTarget() and
  callee.fromSource() and
  caller = named(call)
select caller.getLocation().getFile().getRelativePath(), caller.getName().getText(),
  callee.getName().getText()
