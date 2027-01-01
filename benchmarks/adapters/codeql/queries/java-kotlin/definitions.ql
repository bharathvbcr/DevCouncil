/**
 * @name Java and Kotlin callable definitions
 * @description Lists callable definitions as (relative_path, symbol_name).
 * @kind table
 * @id devcouncil/java-kotlin-definitions
 */

import java

from Callable c
where c.fromSource()
select c.getLocation().getFile().getRelativePath(), c.getName()
