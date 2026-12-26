/**
 * @name JavaScript and TypeScript direct callers
 * @description Calls resolved by CodeQL to a callee, as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/javascript-callers
 */

import javascript

/** The nearest named function around `f`, itself included. */
Function named(Function f) {
  result = f and exists(f.getName())
  or
  not exists(f.getName()) and result = named(f.getEnclosingContainer())
}

from Function caller, DataFlow::InvokeNode call, Function callee
where
  callee = call.getACallee() and
  caller = named(call.getContainer())
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getName()
