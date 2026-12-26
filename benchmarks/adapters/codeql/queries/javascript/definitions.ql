/**
 * @name JavaScript/TypeScript function definitions
 * @description Lists function definitions as (relative_path, symbol_name).
 * @kind table
 * @id devcouncil/javascript-definitions
 */

import javascript

from Function f
where exists(f.getName())
select f.getLocation().getFile().getRelativePath(), f.getName()
