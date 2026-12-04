flood rate 10 MB/s, 200 keys at 50 ms intervals

## Typing in a quiet pane while another pane floods

| link | design | load | echo p50 | echo p95 | echo p99 | key arrive p50 | key arrive p99 | echoed | MB down | server peak queue MB | snapshots |
|---|---|---|---|---|---|---|---|---|---|---|---|
| lan | naive | idle | 4ms | 4ms | 5ms | 1ms | 3ms | 200/200 | 0.0 | 0.0 | 0 |
| lan | naive | flood | 4ms | 4ms | 6ms | 1ms | 3ms | 200/200 | 132.7 | 0.1 | 0 |
| lan | streams | idle | 4ms | 4ms | 5ms | 1ms | 3ms | 200/200 | 0.0 | 0.0 | 0 |
| lan | streams | flood | 4ms | 4ms | 4ms | 1ms | 3ms | 200/200 | 132.7 | 0.1 | 0 |
| lan | baud | idle | 3ms | 5ms | 5ms | 1ms | 2ms | 200/200 | 0.0 | 0.0 | 0 |
| lan | baud | flood | 3ms | 5ms | 6ms | 1ms | 3ms | 200/200 | 132.0 | 0.2 | 2 |
| lan | baud+bbr | flood | 3ms | 5ms | 5ms | 1ms | 3ms | 200/200 | 131.1 | 1.0 | 3 |
| wifi | naive | idle | 16ms | 18ms | 78ms | 8ms | 70ms | 200/200 | 0.0 | 0.0 | 0 |
| wifi | naive | flood | >13s | >13s | >13s | 8ms | 35ms | 44/200 | 25.0 | 93.4 | 0 |
| wifi | streams | idle | 16ms | 18ms | 19ms | 8ms | 11ms | 200/200 | 0.0 | 0.0 | 0 |
| wifi | streams | flood | 19ms | 29ms | 53ms | 8ms | 10ms | 200/200 | 25.1 | 94.6 | 0 |
| wifi | baud | idle | 16ms | 18ms | 32ms | 8ms | 25ms | 200/200 | 0.0 | 0.0 | 0 |
| wifi | baud | flood | 20ms | 30ms | 34ms | 8ms | 10ms | 200/200 | 20.7 | 0.8 | 96 |
| wifi | baud+bbr | flood | 37ms | 85ms | 100ms | 8ms | 10ms | 200/200 | 63.7 | 1.0 | 71 |
| lte | naive | idle | 64ms | 118ms | 171ms | 32ms | 141ms | 200/200 | 0.0 | 0.0 | 0 |
| lte | naive | flood | >13s | >13s | >13s | 32ms | 136ms | 6/200 | 5.8 | 109.8 | 0 |
| lte | streams | idle | 63ms | 87ms | 177ms | 32ms | 139ms | 200/200 | 0.0 | 0.0 | 0 |
| lte | streams | flood | 77ms | 141ms | 197ms | 32ms | 143ms | 200/200 | 5.7 | 105.9 | 0 |
| lte | baud | idle | 63ms | 91ms | 141ms | 32ms | 107ms | 200/200 | 0.0 | 0.0 | 0 |
| lte | baud | flood | 74ms | 116ms | 154ms | 33ms | 102ms | 200/200 | 5.2 | 0.5 | 362 |
| lte | baud+bbr | flood | 71ms | 149ms | 195ms | 32ms | 137ms | 200/200 | 8.7 | 0.5 | 351 |
| 3g | naive | idle | 184ms | 376ms | 419ms | 93ms | 318ms | 200/200 | 0.0 | 0.0 | 0 |
| 3g | naive | flood | >13s | >13s | >13s | 94ms | 491ms | 0/200 | 1.1 | 112.0 | 0 |
| 3g | streams | idle | 185ms | 392ms | 430ms | 94ms | 317ms | 200/200 | 0.0 | 0.0 | 0 |
| 3g | streams | flood | 240ms | 321ms | 471ms | 92ms | 234ms | 200/200 | 1.1 | 110.1 | 0 |
| 3g | baud | idle | 187ms | 392ms | 465ms | 93ms | 386ms | 200/200 | 0.0 | 0.0 | 0 |
| 3g | baud | flood | 243ms | 408ms | 495ms | 95ms | 323ms | 200/200 | 0.9 | 0.1 | 110 |
| 3g | baud+bbr | flood | 1071ms | 2986ms | 3386ms | 96ms | 793ms | 200/200 | 1.4 | 0.5 | 16 |
| lossy | naive | idle | 138ms | 380ms | 591ms | 49ms | 539ms | 200/200 | 0.0 | 0.0 | 0 |
| lossy | naive | flood | >13s | >13s | >13s | 50ms | 288ms | 8/200 | 0.7 | 97.5 | 0 |
| lossy | streams | idle | 138ms | 337ms | 580ms | 49ms | 538ms | 200/200 | 0.0 | 0.0 | 0 |
| lossy | streams | flood | 180ms | 383ms | 508ms | 49ms | 317ms | 200/200 | 0.7 | 95.4 | 0 |
| lossy | baud | idle | 141ms | 391ms | 591ms | 51ms | 539ms | 200/200 | 0.0 | 0.0 | 0 |
| lossy | baud | flood | 192ms | 432ms | 517ms | 50ms | 290ms | 200/200 | 0.6 | 0.1 | 74 |
| lossy | baud+bbr | flood | 160ms | 374ms | 446ms | 50ms | 336ms | 200/200 | 1.8 | 0.3 | 132 |

## Ctrl-C a 2 s flood: keypress to prompt on screen

| link | design | p50 | max | rounds ok | MB down | server peak queue MB |
|---|---|---|---|---|---|---|
| lan | naive | 4ms | 4ms | 5/5 | 100.2 | 0.0 |
| lan | streams | 3ms | 4ms | 5/5 | 100.2 | 0.3 |
| lan | baud | 3ms | 4ms | 5/5 | 99.7 | 0.2 |
| lan | baud+bbr | 4ms | 5ms | 5/5 | 97.8 | 0.6 |
| wifi | naive | 11.3s | 11.4s | 5/5 | 100.1 | 15.6 |
| wifi | streams | 11.2s | 11.5s | 5/5 | 100.2 | 14.0 |
| wifi | baud | 54ms | 204ms | 5/5 | 16.2 | 0.5 |
| wifi | baud+bbr | 55ms | 167ms | 5/5 | 48.1 | 0.9 |
| lte | naive | >15s | >15s | 0/1 | 5.0 | 16.1 |
| lte | streams | >15s | >15s | 0/1 | 4.8 | 15.5 |
| lte | baud | 152ms | 679ms | 5/5 | 3.1 | 0.5 |
| lte | baud+bbr | 143ms | 399ms | 5/5 | 6.7 | 0.5 |
| 3g | naive | >15s | >15s | 0/1 | 1.4 | 17.3 |
| 3g | streams | >15s | >15s | 0/1 | 1.4 | 17.0 |
| 3g | baud | 495ms | 626ms | 5/5 | 0.9 | 0.1 |
| 3g | baud+bbr | 354ms | 789ms | 5/5 | 1.0 | 0.1 |
| lossy | naive | >15s | >15s | 0/1 | 0.9 | 15.9 |
| lossy | streams | >15s | >15s | 0/1 | 1.0 | 15.9 |
| lossy | baud | 515ms | 1174ms | 5/5 | 0.7 | 0.1 |
| lossy | baud+bbr | 236ms | 672ms | 5/5 | 1.1 | 0.1 |

## Two clients at different speeds on one flooding server

| client | design | echo p50 | echo p95 | echo p99 | key arrive p50 | key arrive p99 | echoed | MB down | server peak queue MB |
|---|---|---|---|---|---|---|---|---|---|
| lan (with 3g peer) | naive | 3ms | 4ms | 19ms | 1ms | 3ms | 200/200 | 132.7 | 112.1 |
| 3g (with lan peer) | naive | >13s | >13s | >13s | 92ms | 391ms | 4/200 | 1.3 | 112.1 |
| lan (with 3g peer) | streams | 4ms | 4ms | 4ms | 1ms | 3ms | 200/200 | 132.7 | 110.5 |
| 3g (with lan peer) | streams | 335ms | 1212ms | 1316ms | 90ms | 387ms | 200/200 | 1.3 | 110.5 |
| lan (with 3g peer) | baud | 3ms | 5ms | 5ms | 1ms | 3ms | 200/200 | 132.0 | 0.3 |
| 3g (with lan peer) | baud | 287ms | 500ms | 637ms | 94ms | 357ms | 200/200 | 0.8 | 0.3 |
| lan (with 3g peer) | baud+bbr | 3ms | 5ms | 6ms | 1ms | 3ms | 200/200 | 129.7 | 1.2 |
| 3g (with lan peer) | baud+bbr | 285ms | 577ms | 642ms | 93ms | 495ms | 200/200 | 1.0 | 1.2 |
