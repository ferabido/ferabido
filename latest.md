# ferabido vs. git: git version 2.56.1.ferabido.0.1.2

- ferabido: git version 2.56.1.ferabido.0.1.2 (commit `21e1bb392153`)
- git: git version 2.56.1 (reference build)
- Machine: runnervmdxvd2, AMD EPYC 7763 64-Core Processor, 4 CPUs, 16 GB RAM, kernel 7.0.0-1020-azure, CPU governor unknown
- hyperfine 1.18.0, warm cache, 5 runs after 1 warmups (3 runs without warmup when one validation run takes over 60 s); 1000 files dirty for status-dirty, add-A, commit
- Run 2026-12-22T21:52:38Z – 2026-12-23T01:30:19Z

Times are hyperfine medians (wall clock); CPU is mean user + system time per run; RSS is the peak resident set size of one validation run (`/usr/bin/time -v`). Ratio = ferabido / git (below 1 means ferabido is faster).

| Scenario | Repo | git | ferabido | ferabido/git | CPU git | CPU ferabido | RSS git | RSS ferabido | Runs | Status |
|---|---|--:|--:|--:|--:|--:|--:|--:|--:|---|
| index-pack | git | 21.02 s | 13.94 s | 0.66× | 47.99 s | 30.26 s | 588 MB | 555 MB | 5 | ok |
| pack-objects | git | 2.28 s | 1.42 s | 0.62× | 2.31 s | 2.15 s | 361 MB | 440 MB | 5 | ok |
| repack-ad | git | 10.45 s | 6.78 s | 0.65× | 10.04 s | 11.67 s | 558 MB | 762 MB | 5 | ok |
| gc | git | 11.51 s | 7.37 s | 0.64× | 11.13 s | 12.17 s | 558 MB | 774 MB | 5 | ok |
| status-clean | git | 12 ms | 13 ms | 1.08× | 19 ms | 24 ms | 7 MB | 19 MB | 5 | ok |
| status-dirty | git | 25 ms | 22 ms | 0.87× | 31 ms | 34 ms | 8 MB | 25 MB | 5 | ok |
| log-oneline | git | 754 ms | 581 ms | 0.77× | 759 ms | 581 ms | 66 MB | 115 MB | 5 | ok |
| log-p-200 | git | 280 ms | 213 ms | 0.76× | 279 ms | 210 ms | 64 MB | 128 MB | 5 | ok |
| log-L | git | 1.14 s | 1 s | 0.88× | 1.14 s | 1 s | 355 MB | 442 MB | 5 | ok |
| rev-list-objects | git | 4.04 s | 2.47 s | 0.61× | 4.07 s | 2.48 s | 386 MB | 437 MB | 5 | ok |
| fsck-connectivity | git | 5.18 s | 2.04 s | 0.39× | 5.17 s | 7.63 s | 421 MB | 333 MB | 5 | ok |
| cat-file-batch-check | git | 635 ms | 568 ms | 0.89× | 640 ms | 586 ms | 309 MB | 341 MB | 5 | ok |
| diff-stat | git | 690 ms | 646 ms | 0.94× | 690 ms | 672 ms | 108 MB | 205 MB | 5 | ok |
| blame | git | 1.07 s | 648 ms | 0.61× | 1.07 s | 650 ms | 285 MB | 508 MB | 5 | ok |
| log-path | git | 627 ms | 559 ms | 0.89× | 628 ms | 559 ms | 288 MB | 404 MB | 5 | ok |
| rev-list-count-dir | git | 1.15 s | 907 ms | 0.79× | 1.14 s | 906 ms | 304 MB | 438 MB | 5 | ok |
| grep | git | 67 ms | 31 ms | 0.46× | 246 ms | 66 ms | 10 MB | 33 MB | 5 | ok |
| fetch-noop | git | 5 ms | 6 ms | 1.17× | 5 ms | 6 ms | 8 MB | 18 MB | 5 | ok |
| clone-local | git | 337 ms | 197 ms | 0.58× | 343 ms | 292 ms | 75 MB | 96 MB | 5 | ok |
| checkout-full | git | 324 ms | 194 ms | 0.6× | 324 ms | 306 ms | 93 MB | 112 MB | 5 | ok |
| checkout-switch | git | 383 ms | 230 ms | 0.6× | 365 ms | 353 ms | 87 MB | 106 MB | 5 | ok |
| pull-ff | git | 1.9 s | 1.4 s | 0.74× | 2.41 s | 1.95 s | 180 MB | 180 MB | 5 | ok |
| add-A | git | 67 ms | 53 ms | 0.8× | 71 ms | 105 ms | 17 MB | 21 MB | 5 | ok |
| commit | git | 51 ms | 42 ms | 0.81× | 60 ms | 49 ms | 17 MB | 35 MB | 5 | ok |
| index-pack | homebrew-core | 176 s | 101 s | 0.57× | 432 s | 235 s | 2 GB | 1.8 GB | 3 | ok |
| pack-objects | homebrew-core | 13.53 s | 9.83 s | 0.73× | 14.21 s | 18.11 s | 1.9 GB | 2.5 GB | 5 | ok |
| repack-ad | homebrew-core | 291 s | 101 s | 0.35× | 287 s | 218 s | 2.8 GB | 2.9 GB | 3 | ok |
| gc | homebrew-core | 304 s | 111 s | 0.36× | 302 s | 227 s | 2.8 GB | 2.8 GB | 3 | ok |
| status-clean | homebrew-core | 10 ms | 10 ms | 0.99× | 16 ms | 20 ms | 8 MB | 20 MB | 5 | ok |
| status-dirty | homebrew-core | 13 ms | 11 ms | 0.87× | 19 ms | 22 ms | 8 MB | 22 MB | 5 | ok |
| log-oneline | homebrew-core | 8.9 s | 6.85 s | 0.77× | 8.88 s | 6.85 s | 810 MB | 1 GB | 5 | ok |
| log-p-200 | homebrew-core | 21 ms | 21 ms | 1.01× | 21 ms | 22 ms | 106 MB | 124 MB | 5 | ok |
| log-L | homebrew-core | 10.43 s | 9.89 s | 0.95× | 10.38 s | 9.86 s | 2.3 GB | 2.2 GB | 5 | ok |
| rev-list-objects | homebrew-core | 85.62 s | 36.84 s | 0.43× | 85.67 s | 36.86 s | 1.9 GB | 2.1 GB | 3 | ok |
| fsck-connectivity | homebrew-core | 133 s | 69.07 s | 0.52× | 133 s | 268 s | 2 GB | 1 GB | 3 | ok |
| cat-file-batch-check | homebrew-core | 6.76 s | 5.37 s | 0.79× | 6.77 s | 5.39 s | 1.6 GB | 1.9 GB | 5 | ok |
| diff-stat | homebrew-core | 722 ms | 629 ms | 0.87× | 722 ms | 647 ms | 252 MB | 340 MB | 5 | ok |
| blame | homebrew-core | 5.76 s | 4.95 s | 0.86× | 5.76 s | 4.95 s | 1.3 GB | 1.5 GB | 5 | ok |
| log-path | homebrew-core | 6.25 s | 4.59 s | 0.73× | 6.24 s | 4.59 s | 1.7 GB | 1.4 GB | 5 | ok |
| rev-list-count-dir | homebrew-core | 49.08 s | 19.05 s | 0.39× | 48.91 s | 19.07 s | 1.5 GB | 1.9 GB | 5 | ok |
| grep | homebrew-core | 44 ms | 32 ms | 0.73× | 135 ms | 74 ms | 9 MB | 23 MB | 5 | ok |
| fetch-noop | homebrew-core | 5 ms | 3 ms | 0.72× | 5 ms | 4 ms | 8 MB | 18 MB | 5 | ok |
| clone-local | homebrew-core | 351 ms | 217 ms | 0.62× | 351 ms | 360 ms | 151 MB | 192 MB | 5 | ok |
| checkout-full | homebrew-core | 345 ms | 245 ms | 0.71× | 346 ms | 403 ms | 151 MB | 195 MB | 5 | ok |
| checkout-switch | homebrew-core | 413 ms | 260 ms | 0.63× | 415 ms | 468 ms | 152 MB | 197 MB | 5 | ok |
| pull-ff | homebrew-core | 327 ms | 248 ms | 0.76× | 363 ms | 287 ms | 190 MB | 190 MB | 5 | ok |
| add-A | homebrew-core | 30 ms | 28 ms | 0.95× | 34 ms | 54 ms | 81 MB | 17 MB | 5 | ok |
| commit | homebrew-core | 34 ms | 21 ms | 0.62× | 37 ms | 32 ms | 105 MB | 109 MB | 5 | ok |
| index-pack | linux | 403 s | 236 s | 0.58× | 834 s | 475 s | 7.6 GB | 7.6 GB | 3 | ok |
| pack-objects | linux | 66.36 s | 42.67 s | 0.64× | 68.86 s | 73.74 s | 7.7 GB | 9.2 GB | 3 | ok |
| repack-ad | linux | 224 s | 180 s | 0.81× | 219 s | 251 s | 9.9 GB | 4.5 GB | 3 | ok |
| gc | linux | 263 s | 204 s | 0.77× | 245 s | 271 s | 9.9 GB | 4.8 GB | 3 | ok |
| status-clean | linux | 150 ms | 102 ms | 0.68× | 249 ms | 288 ms | 30 MB | 48 MB | 5 | ok |
| status-dirty | linux | 174 ms | 122 ms | 0.7× | 274 ms | 321 ms | 30 MB | 73 MB | 5 | ok |
| log-oneline | linux | 14.95 s | 11.74 s | 0.79× | 14.89 s | 11.72 s | 1.4 GB | 1.6 GB | 5 | ok |
| log-p-200 | linux | 197 ms | 134 ms | 0.68× | 194 ms | 133 ms | 333 MB | 354 MB | 5 | ok |
| log-L | linux | 15.7 s | 12.79 s | 0.81× | 15.6 s | 12.76 s | 3.6 GB | 2.8 GB | 5 | ok |
| rev-list-objects | linux | 71.72 s | 52.98 s | 0.74× | 71.95 s | 52.78 s | 6.7 GB | 6.3 GB | 3 | ok |
| fsck-connectivity | linux | 74.53 s | 37.12 s | 0.5× | 74.24 s | 130 s | 7 GB | 5.3 GB | 3 | ok |
| cat-file-batch-check | linux | 20.02 s | 14.83 s | 0.74× | 20.08 s | 14.86 s | 7.3 GB | 6.7 GB | 5 | ok |
| diff-stat | linux | 8.01 s | 6.2 s | 0.77× | 7.98 s | 6.26 s | 1.3 GB | 2.8 GB | 5 | ok |
| blame | linux | 1.74 s | 1.34 s | 0.77× | 1.74 s | 1.35 s | 1.7 GB | 1.8 GB | 5 | ok |
| log-path | linux | 1.43 s | 1.09 s | 0.76× | 1.42 s | 1.1 s | 1.7 GB | 1.7 GB | 5 | ok |
| rev-list-count-dir | linux | 1.72 s | 1.31 s | 0.76× | 1.72 s | 1.3 s | 1.7 GB | 1.7 GB | 5 | ok |
| grep | linux | 1.01 s | 297 ms | 0.29× | 3.83 s | 907 ms | 79 MB | 276 MB | 5 | ok |
| fetch-noop | linux | 19 ms | 8 ms | 0.45× | 19 ms | 8 ms | 30 MB | 27 MB | 5 | ok |
| clone-local | linux | 7.31 s | 3.52 s | 0.48× | 7.04 s | 5.35 s | 815 MB | 825 MB | 5 | ok |
| checkout-full | linux | 6.34 s | 3.25 s | 0.51× | 6.15 s | 5.4 s | 868 MB | 986 MB | 5 | ok |
| checkout-switch | linux | 4.49 s | 2.66 s | 0.59× | 4.49 s | 4.28 s | 953 MB | 1.1 GB | 5 | ok |
| pull-ff | linux | 22.01 s | 13.38 s | 0.61× | 26.14 s | 18.55 s | 1.6 GB | 1.6 GB | 5 | ok |
| add-A | linux | 304 ms | 224 ms | 0.74× | 461 ms | 563 ms | 190 MB | 41 MB | 5 | ok |
| commit | linux | 238 ms | 116 ms | 0.49× | 376 ms | 174 ms | 295 MB | 270 MB | 5 | ok |
| index-pack | nixpkgs | 545 s | 424 s | 0.78× | 1325 s | 814 s | 4.9 GB | 4.4 GB | 3 | ok |
| pack-objects | nixpkgs | 51.51 s | 37.93 s | 0.74× | 53.73 s | 62.49 s | 4.1 GB | 4.5 GB | 5 | ok |
| repack-ad | nixpkgs | 521 s | 308 s | 0.59× | 520 s | 537 s | 6.2 GB | 4 GB | 3 | ok |
| gc | nixpkgs | 552 s | 338 s | 0.61× | 552 s | 570 s | 6.2 GB | 4 GB | 3 | ok |
| status-clean | nixpkgs | 466 ms | 271 ms | 0.58× | 621 ms | 780 ms | 27 MB | 61 MB | 5 | ok |
| status-dirty | nixpkgs | 472 ms | 284 ms | 0.6× | 629 ms | 808 ms | 27 MB | 76 MB | 5 | ok |
| log-oneline | nixpkgs | 11.59 s | 8.99 s | 0.78× | 11.56 s | 9 s | 976 MB | 1.2 GB | 5 | ok |
| log-p-200 | nixpkgs | 71 ms | 70 ms | 0.99× | 71 ms | 71 ms | 214 MB | 240 MB | 5 | ok |
| log-L | nixpkgs | 12.22 s | 11.61 s | 0.95× | 12.08 s | 11.59 s | 2.6 GB | 2.4 GB | 5 | ok |
| rev-list-objects | nixpkgs | 206 s | 115 s | 0.56× | 204 s | 115 s | 3.6 GB | 3.5 GB | 3 | ok |
| fsck-connectivity | nixpkgs | 276 s | 134 s | 0.49× | 276 s | 511 s | 4 GB | 2.4 GB | 3 | ok |
| cat-file-batch-check | nixpkgs | 12.99 s | 9.49 s | 0.73× | 13 s | 9.5 s | 2.8 GB | 3 GB | 5 | ok |
| diff-stat | nixpkgs | 1 s | 905 ms | 0.9× | 1 s | 930 ms | 520 MB | 650 MB | 5 | ok |
| blame | nixpkgs | 5.12 s | 5.03 s | 0.98× | 5.12 s | 5.03 s | 1.5 GB | 1.6 GB | 5 | ok |
| log-path | nixpkgs | 5.19 s | 3.92 s | 0.76× | 5.18 s | 3.92 s | 1.8 GB | 1.6 GB | 5 | ok |
| rev-list-count-dir | nixpkgs | 85.62 s | 37.89 s | 0.44× | 85.26 s | 37.97 s | 2.3 GB | 2.8 GB | 3 | ok |
| grep | nixpkgs | 757 ms | 226 ms | 0.3× | 1.96 s | 781 ms | 40 MB | 114 MB | 5 | ok |
| fetch-noop | nixpkgs | 21 ms | 7 ms | 0.36× | 20 ms | 7 ms | 27 MB | 22 MB | 5 | ok |
| clone-local | nixpkgs | 4.5 s | 3.28 s | 0.73× | 3.12 s | 3.1 s | 392 MB | 388 MB | 5 | ok |
| checkout-full | nixpkgs | 4.39 s | 3.51 s | 0.8× | 3.11 s | 3.52 s | 392 MB | 453 MB | 5 | ok |
| checkout-switch | nixpkgs | 1.55 s | 927 ms | 0.6× | 1.46 s | 1.05 s | 402 MB | 446 MB | 5 | ok |
| pull-ff | nixpkgs | 6.93 s | 4.82 s | 0.7× | 7.16 s | 5.24 s | 612 MB | 623 MB | 5 | ok |
| add-A | nixpkgs | 431 ms | 339 ms | 0.79× | 533 ms | 873 ms | 252 MB | 38 MB | 5 | ok |
| commit | nixpkgs | 187 ms | 141 ms | 0.75× | 314 ms | 165 ms | 220 MB | 214 MB | 5 | ok |
| index-pack | winget-pkgs | 53.29 s | 40.33 s | 0.76× | 85.88 s | 64.83 s | 1.6 GB | 2 GB | 5 | ok |
| pack-objects | winget-pkgs | 13.96 s | 10.84 s | 0.78× | 15.11 s | 18.39 s | 1.6 GB | 2.3 GB | 5 | ok |
| repack-ad | winget-pkgs | 55.35 s | 34.38 s | 0.62× | 53.09 s | 55.05 s | 2.3 GB | 2.2 GB | 5 | ok |
| gc | winget-pkgs | 60.9 s | 37.96 s | 0.62× | 58.99 s | 58.35 s | 2.3 GB | 2.2 GB | 3 | ok |
| status-clean | winget-pkgs | 3.37 s | 1.92 s | 0.57× | 5.2 s | 5.78 s | 317 MB | 404 MB | 5 | ok, output differs |
| status-dirty | winget-pkgs | 3.16 s | 1.86 s | 0.59× | 4.82 s | 5.57 s | 317 MB | 406 MB | 5 | ok, output differs |
| log-oneline | winget-pkgs | 3.56 s | 2.78 s | 0.78× | 3.57 s | 2.8 s | 515 MB | 600 MB | 5 | ok |
| log-p-200 | winget-pkgs | 40 ms | 42 ms | 1.05× | 43 ms | 42 ms | 138 MB | 166 MB | 5 | ok |
| log-L | winget-pkgs | 5.48 s | 5.38 s | 0.98× | 5.45 s | 5.3 s | 1.4 GB | 1.1 GB | 5 | ok |
| rev-list-objects | winget-pkgs | 18.71 s | 13.87 s | 0.74× | 19.04 s | 13.7 s | 1.7 GB | 1.6 GB | 5 | ok |
| fsck-connectivity | winget-pkgs | 20.46 s | 11.04 s | 0.54× | 20.61 s | 37.51 s | 1.7 GB | 1.1 GB | 5 | ok |
| cat-file-batch-check | winget-pkgs | 4.59 s | 4.07 s | 0.89× | 4.6 s | 4.09 s | 1.2 GB | 1.6 GB | 5 | ok |
| diff-stat | winget-pkgs | 1.29 s | 1.35 s | 1.04× | 1.3 s | 1.46 s | 486 MB | 711 MB | 5 | ok |
| blame | winget-pkgs | 4.87 s | 5.02 s | 1.03× | 4.86 s | 5.5 s | 987 MB | 1.3 GB | 5 | ok |
| log-path | winget-pkgs | 4.65 s | 3.43 s | 0.74× | 4.59 s | 3.43 s | 1.2 GB | 855 MB | 5 | ok |
| rev-list-count-dir | winget-pkgs | 7.13 s | 5.54 s | 0.78× | 7.05 s | 5.56 s | 995 MB | 1 GB | 5 | ok |
| grep | winget-pkgs | 3.51 s | 2.27 s | 0.65× | 10.82 s | 8.4 s | 317 MB | 322 MB | 5 | ok |
| fetch-noop | winget-pkgs | 125 ms | 25 ms | 0.2× | 126 ms | 24 ms | 317 MB | 131 MB | 5 | ok |
| clone-local | winget-pkgs | 30.08 s | 25.46 s | 0.85× | 19.93 s | 21.59 s | 707 MB | 760 MB | 5 | ok |
| checkout-full | winget-pkgs | 30.11 s | 27.24 s | 0.9× | 20.2 s | 26.34 s | 707 MB | 1.1 GB | 5 | ok |
| checkout-switch | winget-pkgs | 3.38 s | 2.69 s | 0.8× | 4.31 s | 4.57 s | 725 MB | 891 MB | 5 | ok |
| pull-ff | winget-pkgs | 2.29 s | 2.03 s | 0.88× | 3.4 s | 3.59 s | 482 MB | 505 MB | 5 | ok |
| add-A | winget-pkgs | 2.64 s | 1.61 s | 0.61× | 3.71 s | 4.87 s | 416 MB | 416 MB | 5 | ok |
| commit | winget-pkgs | 1.04 s | 583 ms | 0.56× | 2.11 s | 713 ms | 319 MB | 340 MB | 5 | ok |
