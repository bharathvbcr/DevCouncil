/**
 * @name Rust direct callers
 * @description Lists direct function call edges as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/rust-callers
 */

import rust

from Function caller, CallExpr call
where
  call.getEnclosingCallable() = caller
select caller.getLocation().getFile().getRelativePath(), caller.getName().getText(), call.getFunction().toString()
