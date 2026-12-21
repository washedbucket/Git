# ops.rs

The commands that change the index, the working tree and history.

## Staging many files

`add` reads and hashes files on several threads, in batches of 4096 to bound memory. Contents the database does not
have yet are handed to `Odb::write_blobs` once per batch.
