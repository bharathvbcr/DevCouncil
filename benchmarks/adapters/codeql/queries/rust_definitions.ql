/**
 * @name Rust function definitions
 * @description Lists function definitions as (relative_path, symbol_name).
 * @kind table
 * @id devcouncil/rust-definitions
 */

import rust

from Function f
select f.getLocation().getFile().getRelativePath(), f.getName().getText()
