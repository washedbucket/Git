# Benchmarks

Compared with: git.

Measured on Windows 11, 12 threads, 32 GB RAM, RTX 4050, with other programs running. Lower is better.

| case | ours | git |
|---|---|---|
| add 3000 files, first read by the antivirus | 27453 ms, 17 MB | 9253 ms, 7 MB |
| add 3000 files, already scanned | 756 ms | 12338 ms |
| commit | 378 ms, 6 MB | 2283 ms, 7 MB |
| status clean | 89 ms, 7 MB | 136 ms, 7 MB |
| status 50 changed | 96 ms, 7 MB | 157 ms, 7 MB |
| diff | 92 ms, 6 MB | 111 ms, 7 MB |
| commit -a | 519 ms, 7 MB | 952 ms, 7 MB |
| log | 30 ms, 6 MB | 110 ms, 7 MB |

The first `add` of freshly written files waits on Windows Defender scanning each one for an unsigned program.
