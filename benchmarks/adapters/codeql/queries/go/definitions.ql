/**
 * @name Go function definitions
 * @description Lists function definitions as (relative_path, symbol_name).
 * @kind table
 * @id devcouncil/go-definitions
 */

import go

from FuncDecl f
select f.getLocation().getFile().getRelativePath(), f.getName()
