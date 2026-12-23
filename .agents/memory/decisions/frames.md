# DataFrame and the table engine

- **The `table` crate stays UPL-1.0 (user decision)**, so it links nothing from `numeric`, whose kernels are translated from GNU R. It computes `%%`, `%/%` and `as.numeric` itself.
- **Values follow R wherever Polars differs, and names follow Polars.** A column must hold what the same R code computes on a vector. A date fills only from the same type, because R's `c` of a date and a number silently makes days.
- **`NA` keys match `NA`** in joins, as in `merge()` and data.table. Polars' default drops the rows.
- **Group-bys, joins, sort and distinct run on ry's kernels.** Polars' streaming engine ran out of memory at 1e8 rows on the two largest questions, and was slower on eight of the thirteen it finished. Its sort compares through column types and cannot follow data.table's rules for `NA`, `NaN` and `-0`.
- **Double sums scan the input once per thread, by code range.** Scattering rows into partitions first took 1.42 s against 1.18 s.
- **A grouped median holds row and slot pairs.** Lists of slot and value cost 240 MB of fresh memory per query.
- **Huge pages are for blocks a table operation fills.** Advising by size alone commits the tail of partly filled blocks, and a 32 MiB minimum made joins 15 to 40% slower. A pool of freed mappings is faster (0.43 s against 0.73 s) and keeps memory resident that the 1e8 joins need.
- **The engine's workers are told to return freed memory after large operations.** mimalloc queues blocks freed on another thread until their owner allocates again, which left 9 GB resident for a 1.7 GB table. `MIMALLOC_PURGE_DELAY=0` does not cover that.
- **DataFrame and the checker share one CSV reader**, so a file's schema and its values cannot drift. A parse error on a slice retries the whole file as text.
- **A column reads back as a plain vector, never as an `Array`.** A later join can put `NA` in it, and an `Array` only where no step could would change arithmetic when a join is added.
- **A column of bare tags stores their names, and text never fills one.** A factor would need its levels kept in step with the union.
- **A verb that takes columns through `...` has no formal before them.** Partial matching bound a column `d` to `df`.
- **`x[i, j, by]` is taken before the `[` primitive**, because `i`, `j` and `by` name columns.
- **The checker reports text compared with a number**, which the engine allows, because with a known schema it is almost always the wrong column. It repeats the join's column layout, since it must not depend on Polars.
- **The migration tool treats an unknown bare name as a column** unless something binds it, because a wrong guess fails loudly. `time <- NULL` before a query is the "no visible binding" idiom and means the column. A rewritten table never escapes to code that was not rewritten.
- **`truelength` marks on strings are restored on every exit**, errors included.
- **A holder that reference counts do not see** (`R_PreserveObject`) does not stop an in-place `:=`, so no DataFrame builtin may keep a frame that way.
