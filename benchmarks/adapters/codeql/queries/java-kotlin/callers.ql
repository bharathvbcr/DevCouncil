/**
 * @name Java and Kotlin direct callers
 * @description Calls resolved by CodeQL to their target callable, as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/java-kotlin-callers
 */

import java

from Callable caller, Call call, Callable callee
where
  caller = call.getEnclosingCallable() and
  callee = call.getCallee().getSourceDeclaration() and
  caller.fromSource() and
  callee.fromSource()
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getName()
