/**
 * @name Python function definitions
 * @description Lists function definitions as (relative_path, symbol_name).
 * @kind table
 * @id devcouncil/python-definitions
 */

import python

from Function f
select f.getLocation().getFile().getRelativePath(), f.getName()
