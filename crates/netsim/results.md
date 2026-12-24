flood rate 10 MB/s, 200 keys at 50 ms intervals, 16 KB snapshots

## Typing in a quiet pane while another pane floods

| link | design | load | echo p50 | echo p95 | echo p99 | key arrive p50 | key arrive p99 | echoed | MB down | server peak queue MB | snapshots |
|---|---|---|---|---|---|---|---|---|---|---|---|
| lan | naive | idle | 4ms | 5ms | 5ms | 1ms | 4ms | 200/200 | 0.0 | 0.0 | 0 |
| lan | naive | flood | 4ms | 4ms | 4ms | 1ms | 3ms | 200/200 | 132.7 | 0.1 | 0 |
| lan | streams | idle | 4ms | 5ms | 5ms | 1ms | 3ms | 200/200 | 0.0 | 0.0 | 0 |
| lan | streams | flood | 3ms | 4ms | 5ms | 1ms | 3ms | 200/200 | 132.7 | 0.1 | 0 |
| lan | baud | idle | 4ms | 4ms | 5ms | 1ms | 3ms | 200/200 | 0.0 | 0.0 | 0 |
| lan | baud | flood | 3ms | 5ms | 5ms | 1ms | 3ms | 200/200 | 132.1 | 0.2 | 2 |
| lan | baud+bbr | flood | 3ms | 5ms | 6ms | 1ms | 3ms | 200/200 | 131.0 | 1.0 | 3 |
| wifi | naive | idle | 16ms | 18ms | 29ms | 8ms | 20ms | 200/200 | 0.0 | 0.0 | 0 |
| wifi | naive | flood | >13s | >13s | >13s | 8ms | 9ms | 45/200 | 25.2 | 94.6 | 0 |
| wifi | streams | idle | 16ms | 18ms | 29ms | 8ms | 21ms | 200/200 | 0.0 | 0.0 | 0 |
| wifi | streams | flood | 20ms | 33ms | 63ms | 8ms | 30ms | 200/200 | 25.0 | 93.5 | 0 |
| wifi | baud | idle | 16ms | 18ms | 34ms | 8ms | 25ms | 200/200 | 0.0 | 0.0 | 0 |
| wifi | baud | flood | 20ms | 30ms | 32ms | 8ms | 10ms | 200/200 | 22.0 | 0.9 | 93 |
| wifi | baud+bbr | flood | 40ms | 100ms | 112ms | 8ms | 31ms | 200/200 | 62.8 | 1.1 | 67 |
| lte | naive | idle | 63ms | 86ms | 174ms | 32ms | 135ms | 200/200 | 0.0 | 0.0 | 0 |
| lte | naive | flood | >13s | >13s | >13s | 32ms | 113ms | 6/200 | 5.7 | 105.7 | 0 |
| lte | streams | idle | 63ms | 119ms | 175ms | 32ms | 138ms | 200/200 | 0.0 | 0.0 | 0 |
| lte | streams | flood | 77ms | 109ms | 158ms | 32ms | 98ms | 200/200 | 5.7 | 104.4 | 0 |
| lte | baud | idle | 63ms | 83ms | 136ms | 32ms | 105ms | 200/200 | 0.0 | 0.0 | 0 |
| lte | baud | flood | 73ms | 121ms | 146ms | 32ms | 105ms | 200/200 | 5.1 | 0.5 | 225 |
| lte | baud+bbr | flood | 73ms | 179ms | 199ms | 32ms | 139ms | 200/200 | 10.0 | 0.5 | 282 |
| 3g | naive | idle | 184ms | 375ms | 418ms | 93ms | 317ms | 200/200 | 0.0 | 0.0 | 0 |
| 3g | naive | flood | >13s | >13s | >13s | 93ms | 341ms | 0/200 | 1.1 | 111.8 | 0 |
| 3g | streams | idle | 183ms | 381ms | 432ms | 92ms | 319ms | 200/200 | 0.0 | 0.0 | 0 |
| 3g | streams | flood | 239ms | 457ms | 527ms | 93ms | 339ms | 200/200 | 1.1 | 110.5 | 0 |
| 3g | baud | idle | 187ms | 386ms | 484ms | 93ms | 384ms | 200/200 | 0.0 | 0.0 | 0 |
| 3g | baud | flood | 241ms | 426ms | 479ms | 94ms | 323ms | 200/200 | 1.1 | 0.3 | 21 |
| 3g | baud+bbr | flood | 249ms | 522ms | 639ms | 93ms | 522ms | 200/200 | 0.7 | 0.1 | 40 |
| lossy | naive | idle | 120ms | 343ms | 698ms | 49ms | 655ms | 200/200 | 0.0 | 0.0 | 0 |
| lossy | naive | flood | >13s | >13s | >13s | 50ms | 394ms | 8/200 | 0.7 | 98.3 | 0 |
| lossy | streams | idle | 138ms | 346ms | 589ms | 49ms | 537ms | 200/200 | 0.0 | 0.0 | 0 |
| lossy | streams | flood | 196ms | 544ms | 844ms | 49ms | 411ms | 200/200 | 0.7 | 96.8 | 0 |
| lossy | baud | idle | 138ms | 354ms | 591ms | 50ms | 538ms | 200/200 | 0.0 | 0.0 | 0 |
| lossy | baud | flood | 186ms | 627ms | 1027ms | 50ms | 341ms | 200/200 | 0.5 | 0.1 | 31 |
| lossy | baud+bbr | flood | 178ms | 347ms | 439ms | 55ms | 327ms | 200/200 | 2.2 | 0.3 | 83 |

## Ctrl-C a 2 s flood: keypress to prompt on screen

| link | design | p50 | max | rounds ok | MB down | server peak queue MB |
|---|---|---|---|---|---|---|
| lan | naive | 3ms | 4ms | 5/5 | 100.2 | 0.0 |
| lan | streams | 4ms | 4ms | 5/5 | 100.2 | 0.0 |
| lan | baud | 4ms | 5ms | 5/5 | 99.8 | 0.2 |
| lan | baud+bbr | 3ms | 4ms | 5/5 | 98.0 | 0.6 |
| wifi | naive | 11.2s | 11.6s | 5/5 | 100.2 | 15.6 |
| wifi | streams | 11.2s | 11.4s | 5/5 | 100.2 | 15.3 |
| wifi | baud | 116ms | 261ms | 5/5 | 16.9 | 1.0 |
| wifi | baud+bbr | 62ms | 97ms | 5/5 | 48.9 | 1.1 |
| lte | naive | >15s | >15s | 0/1 | 4.9 | 15.4 |
| lte | streams | >15s | >15s | 0/1 | 4.8 | 16.3 |
| lte | baud | 176ms | 323ms | 5/5 | 3.1 | 0.5 |
| lte | baud+bbr | 117ms | 159ms | 5/5 | 7.8 | 0.5 |
| 3g | naive | >15s | >15s | 0/1 | 1.3 | 17.2 |
| 3g | streams | >15s | >15s | 0/1 | 1.4 | 17.0 |
| 3g | baud | 654ms | 682ms | 5/5 | 0.8 | 0.1 |
| 3g | baud+bbr | 586ms | 728ms | 5/5 | 0.9 | 0.1 |
| lossy | naive | >15s | >15s | 0/1 | 0.9 | 10.2 |
| lossy | streams | >15s | >15s | 0/1 | 0.9 | 10.2 |
| lossy | baud | 687ms | 1600ms | 5/5 | 0.7 | 0.1 |
| lossy | baud+bbr | 418ms | 696ms | 5/5 | 1.0 | 0.1 |

## Two clients at different speeds on one flooding server

| client | design | echo p50 | echo p95 | echo p99 | key arrive p50 | key arrive p99 | echoed | MB down | server peak queue MB |
|---|---|---|---|---|---|---|---|---|---|
| lan (with 3g peer) | naive | 4ms | 4ms | 4ms | 1ms | 3ms | 200/200 | 132.7 | 111.2 |
| 3g (with lan peer) | naive | >13s | >13s | >13s | 91ms | 307ms | 4/200 | 1.2 | 111.2 |
| lan (with 3g peer) | streams | 3ms | 4ms | 5ms | 1ms | 3ms | 200/200 | 132.7 | 103.5 |
| 3g (with lan peer) | streams | 342ms | 1163ms | 1312ms | 93ms | 458ms | 200/200 | 1.2 | 103.5 |
| lan (with 3g peer) | baud | 3ms | 5ms | 6ms | 1ms | 3ms | 200/200 | 132.1 | 0.3 |
| 3g (with lan peer) | baud | 296ms | 568ms | 699ms | 94ms | 413ms | 200/200 | 0.7 | 0.3 |
| lan (with 3g peer) | baud+bbr | 3ms | 5ms | 6ms | 1ms | 3ms | 200/200 | 130.4 | 0.6 |
| 3g (with lan peer) | baud+bbr | 260ms | 575ms | 726ms | 94ms | 441ms | 200/200 | 0.7 | 0.6 |

## Attach to a quiet pane: first screen, then typing while scrollback loads

Run on its own (`--scenario attach`), five rounds per row. The snapshot is
the attach's: 117 KB is `git log --graph --stat` at 240x67 with 1,000 lines
of scrollback, 19 KB the same with zstd, 16 KB the budget's target for a
screen, 5 KB that program's real screen. Echo is for 30 keys typed from the
first screen on, while the client reads the 1,000 lines afterwards (117 KB)
in the reads shown.

| link | attach | snapshot KB | first screen p50 | first screen max | echo p50 | echo p99 |
|---|---|---|---|---|---|---|
| lan | 1,000 lines, raw | 117.0 | 19ms | 19ms | 4ms | 6ms |
| lan | 1,000 lines, zstd | 19.0 | 8ms | 10ms | 4ms | 6ms |
| lan | screen only | 16.0 | 7ms | 33ms | 4ms | 8ms |
| lan | screen only, 5 KB | 5.0 | 4ms | 5ms | 4ms | 5ms |
| lan | screen, then 1,000 lines in 4 KB reads | 16.0 | 7ms | 8ms | 4ms | 8ms |
| lan | screen, then 1,000 lines in 1 read | 16.0 | 7ms | 9ms | 4ms | 6ms |
| lan | screen, then 1,000 lines in 16 KB reads | 16.0 | 7ms | 8ms | 4ms | 6ms |
| wifi | 1,000 lines, raw | 117.0 | 86ms | 206ms | 16ms | 19ms |
| wifi | 1,000 lines, zstd | 19.0 | 38ms | 57ms | 16ms | 30ms |
| wifi | screen only | 16.0 | 37ms | 56ms | 16ms | 19ms |
| wifi | screen only, 5 KB | 5.0 | 20ms | 20ms | 16ms | 28ms |
| wifi | screen, then 1,000 lines in 4 KB reads | 16.0 | 36ms | 55ms | 16ms | 26ms |
| wifi | screen, then 1,000 lines in 1 read | 16.0 | 37ms | 57ms | 16ms | 34ms |
| wifi | screen, then 1,000 lines in 16 KB reads | 16.0 | 36ms | 57ms | 16ms | 33ms |
| lte | 1,000 lines, raw | 117.0 | 351ms | 890ms | 64ms | 126ms |
| lte | 1,000 lines, zstd | 19.0 | 154ms | 219ms | 64ms | 159ms |
| lte | screen only | 16.0 | 149ms | 272ms | 64ms | 216ms |
| lte | screen only, 5 KB | 5.0 | 78ms | 86ms | 65ms | 178ms |
| lte | screen, then 1,000 lines in 4 KB reads | 16.0 | 146ms | 278ms | 65ms | 151ms |
| lte | screen, then 1,000 lines in 1 read | 16.0 | 145ms | 283ms | 67ms | 179ms |
| lte | screen, then 1,000 lines in 16 KB reads | 16.0 | 148ms | 231ms | 65ms | 150ms |
| 3g | 1,000 lines, raw | 117.0 | 2424ms | 3303ms | 188ms | 432ms |
| 3g | 1,000 lines, zstd | 19.0 | 588ms | 860ms | 185ms | 413ms |
| 3g | screen only | 16.0 | 490ms | 862ms | 189ms | 447ms |
| 3g | screen only, 5 KB | 5.0 | 272ms | 284ms | 189ms | 416ms |
| 3g | screen, then 1,000 lines in 4 KB reads | 16.0 | 490ms | 813ms | 190ms | 429ms |
| 3g | screen, then 1,000 lines in 1 read | 16.0 | 492ms | 761ms | 275ms | 624ms |
| 3g | screen, then 1,000 lines in 16 KB reads | 16.0 | 490ms | 864ms | 273ms | 623ms |
| lossy | 1,000 lines, raw | 117.0 | 2093ms | 2943ms | 136ms | 415ms |
| lossy | 1,000 lines, zstd | 19.0 | 317ms | 1700ms | 129ms | 338ms |
| lossy | screen only | 16.0 | 310ms | 1638ms | 135ms | 511ms |
| lossy | screen only, 5 KB | 5.0 | 210ms | 1511ms | 101ms | 334ms |
| lossy | screen, then 1,000 lines in 4 KB reads | 16.0 | 302ms | 1645ms | 143ms | 338ms |
| lossy | screen, then 1,000 lines in 1 read | 16.0 | 312ms | 1633ms | 179ms | 1093ms |
| lossy | screen, then 1,000 lines in 16 KB reads | 16.0 | 313ms | 1622ms | 177ms | 422ms |

## The real server: local socket vs QUIC (server_gate)

`server_gate` and `server_gate --quic`, ten runs each, alternating, on one
4-vCPU Linux machine (2026-12-11). Every run passed every check. Each
cell is min / median / max over the ten runs; the limits are the gate's,
the same for both transports.

| check | limit | local socket | QUIC |
|---|---|---|---|
| 3g typing echo p50, idle | | 182 / 183 / 184 ms | 187 / 188 / 190 ms |
| 3g typing echo p50, flood | | 250 / 266 / 277 ms | 236 / 244 / 253 ms |
| 3g flood minus idle, p50 | +150 ms | 67 / 83 / 95 ms | 49 / 56 / 66 ms |
| 3g Ctrl-C to prompt, p50 | 1 s | 261 / 336 / 478 ms | 293 / 377 / 491 ms |
| 3g Ctrl-C to prompt, max of 5 | 2 s | 396 / 489 / 1212 ms | 457 / 576 / 994 ms |
| lan next to 3g, echo p99 | 10 ms | 5.8 / 6.6 / 7.9 ms | 5.9 / 7.2 / 8.0 ms |
| server backlog peak, any scenario | 1 MB | 0.15 / 0.17 / 0.17 MB | 0.17 / 0.17 / 0.19 MB |
| 3g typing under flood: snapshots-on-lag | | 141 / 157 / 174 | 105 / 127 / 146 |
| 3g typing under flood: MB down | | 1.0 / 1.0 / 1.1 | 0.8 / 0.8 / 0.8 |
| 3g next to lan, echo p50 | | 224 / 234 / 250 ms | 255 / 271 / 279 ms |

What QUIC does better: a flooding pane delays echo in another one by
56 ms at the median on 3G, against 83 ms on one ordered stream, since a
lost packet of flood output no longer holds up the echo behind it. That
is about the 50 ms the server adds with the link's loss turned off.

Where it doesn't: on 3G, Ctrl-C to prompt is about 40 ms slower at the
median, and the 3G client beside a LAN client echoes about 40 ms slower.
On a 1 Mbit/s link QUIC's per-packet overhead and its separate ack stream
upstream cost some of the link (0.8 MB of output down in a run against
1.0 MB). Idle echo is 5 ms slower, from QUIC's per-packet overhead on
the 0.5 Mbit/s uplink (the handshake is done before anything is timed).

Congestion control: the server runs quinn's default, Cubic, and on 3G it
holds up. Nothing stalled, the backlog stayed under 0.2 MB, and the worst
Ctrl-C of fifty rounds was under 1 s. The prototype found BBR unstable
there; nothing here calls for leaving Cubic.

Variance: the tightest margin is the LAN client's echo p99 next to a 3G
client, 8.0 ms at worst against 10 ms on both transports; QUIC's spread
there is the stream's. Ctrl-C's worst round varies most: on the local
socket one run of ten reached 1.2 s, and one CI run has failed it at
2051 ms. QUIC's worst was 994 ms. Neither limit is loosened; if the
Ctrl-C max starts failing in CI, the honest fix is to judge it on the
median of three runs of the scenario, not a higher limit.
