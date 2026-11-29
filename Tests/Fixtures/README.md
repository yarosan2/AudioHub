# Test fixtures

Recorded from real devices and checked by `audiohub selftest`. Keep the bytes exact:
line endings are CRLF and must stay that way (see `.gitattributes`).

| File | Source | Edits |
| --- | --- | --- |
| `github-release-latest.json` | Answer of `GET https://api.github.com/repos/yarosan2/AudioHub/releases/latest` for v0.2.0 (zip attached, no signature). | None. |
| `chromecast-latency-xiaomi.txt` | 4 minutes of playback reports from a Xiaomi Mi Smart Speaker (Cast) playing a silent AudioHub stream: time, audio seconds sent, reported `currentTime`, player state. Recorded with `AUDIOHUB_DRIFT_LOG=1 ./run.sh route <app>=cast:<speaker>`. Used to check the drift estimator against real report noise (±7.5 ms per report). | None. |
| `chromecast-disconnect-xiaomi.txt` | Same speaker; the server dropped the stream connection at 40 s (`AUDIOHUB_TEST_DROP_AT=40`). It did **not** reconnect: it played out its ~8.8 s buffer and went IDLE (FINISHED). Columns: time, audio seconds delivered, `currentTime`, state, connected. Used to check that reports during an outage don't move the drift correction. | None. |
| `chromecast-get.http` | The HTTP request a Google Cast speaker (CrKey 1.52, Xiaomi Mi Smart Speaker) sends to fetch the WAV stream. Recorded with `AUDIOHUB_DUMP_HTTP_DIR=<dir> ./run.sh route <app>=cast:<speaker>`. | Per-route token replaced with `0123456789abcdef0123456789abcdef`; the Mac's LAN address in `Host` replaced with `192.0.2.10` (documentation range). Everything else is byte-for-byte. |

Why this exists: an earlier parser looked for the end of the request line with
`prefix { $0 != "\r" }`. In Swift `"\r\n"` is a single Character, so that never stopped, and
any request **with headers** — i.e. every real one — was rejected with 400, while
hand-written test requests without headers passed.

To record a new fixture, run the command above, then make the same two edits.
