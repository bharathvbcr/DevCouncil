/**
 * @name Python direct callers
 * @description Calls resolved by CodeQL's own dispatch, as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/python-callers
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

from Function caller, CallNode call, Function callee
where
  Dispatch::resolveCall(call, callee, _) and
  caller = named(call.getScope())
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getName()
