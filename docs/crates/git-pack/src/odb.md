# odb.rs

The object database: loose objects, packs and alternates.

## Writing

`write` stores one loose object with zlib level 1. `write_blobs` stores many blobs at once: up to 64 go in as loose
objects, more go into one pack with its index. One file instead of thousands is much faster on file systems where
creating a file is costly, and Git reads the result as any other pack.
