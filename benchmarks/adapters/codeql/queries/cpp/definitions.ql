/**
 * @name C and C++ function definitions
 * @description Lists function definitions as (relative_path, symbol_name).
 * @kind table
 * @id devcouncil/cpp-definitions
 */

import cpp

from Function f
where f.hasDefinition()
select f.getLocation().getFile().getRelativePath(), f.getName()
