/**
 * @name Swift function definitions
 * @description Lists function definitions as (relative_path, symbol_name).
 * @kind table
 * @id devcouncil/swift-definitions
 */

import swift

from Function f
where exists(f.getName()) and f.hasBody()
select f.getLocation().getFile().getRelativePath(), f.getName()
