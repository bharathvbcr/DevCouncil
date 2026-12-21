/**
 * @name Python direct callers
 * @description Lists direct function call edges as (caller_file, caller_name, callee_name).
 * @kind table
 * @id devcouncil/python-callers
 */

import python

from Function caller, Call call, Name callee
where
  call.getScope() = caller and
  call.getFunc() = callee
select caller.getLocation().getFile().getRelativePath(), caller.getName(), callee.getId()
