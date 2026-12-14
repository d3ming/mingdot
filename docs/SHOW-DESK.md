# Echo Show desk data

These features require the Mingdot desk build of TECHO5. The bridge can
run without either one. The camera path goes from the display to Home
Assistant. Only the quote card uses the voice bridge connection.

## Markets

Set these fields in the private bridge configuration.

```toml
[markets]
enabled = true
tickers = ["SPY", "QQQ", "SMH"]
feed = "iex"
```

Use three distinct US symbols of one to five uppercase letters. The default
is disabled. Supply `APCA_API_KEY_ID` and `APCA_API_SECRET_KEY` in the
bridge environment or its private dotenv file. Use credentials authorized
for the Alpaca paper calendar and market data. The bridge makes read-only
requests to the [calendar](https://docs.alpaca.markets/us/reference/legacycalendar)
and [stock snapshots](https://docs.alpaca.markets/us/reference/stocksnapshots-1)
endpoints. The Show receives no account data or provider credentials.

The card shows last trades and changes from the previous regular session's
close for the selected feed. IEX has limited venue and extended-hours
coverage. Select `sip` for consolidated data if the account has that
real-time entitlement. Missing or old trades display dashes. A failed
update retains the last good rows with a STALE badge. The cold start
outside trading hours shows CLOSED with dashes until a valid poll.

The worker uses New York time and the host time zone database. It checks
the calendar starting at 04:00 ET on weekdays and batches the three
symbols once per minute. PRE runs to the regular open, LIVE to the
calendar close, AH for four more hours. CLOSED skips quotes, including
holidays. The bridge keeps the last frame in memory only.

A client advertises `desk_markets_v1` in Hello. After Welcome, it can
receive a `desk_markets` text frame containing `session`, `until` (Unix
seconds), and three ordered rows with `ticker`, `cents` and signed
`change_bp` (100 basis points = 1%). Zero cents means unavailable. Frames
are limited to 512 bytes. The Show expires an old frame locally.

The worker has a separate thread, HTTP client and runtime. The socket
writer checks a single replaceable frame without waiting and gives
priority to call traffic. Delivery waits for idle, including through
preflight. A shared WebSocket still has one ordered byte stream. Bytes
already transmitted cannot be preempted.

## Fluent cameras

Use the device's private Home Assistant sign-in and choose exactly four
distinct HA camera entities ending in `_fluent`. Confirm the actual
[Reolink substream](https://www.home-assistant.io/integrations/reolink/)
in HA before enabling the list. Entity IDs can be renamed. Set the list
order, exclude the device's own camera, disable camera audio and enable
live video. An existing direct Reolink or go2rtc list keeps the standard
picker. Check that list before changing any device settings.

With this profile the Desk Cameras tile goes directly to a 2×2 grid.
It requests one still per camera per second at most, each at cell width,
and serializes decoding. A failure backs off independently. Tapping a
cell opens its HA HLS stream if the device has the video decoder and HA
advertises streaming. Otherwise it uses rate-limited snapshots from the
same entity. Fluent snapshots over 1280×960 pixels are rejected before
decoding. Direct picture URL overrides are ignored for Fluent entities.
No extra go2rtc listener, camera login or main-stream alias is required.

Before promotion, verify all four labels, substream metadata, real
playback, CPU load, closing each view, and wake during a provider outage.
Offline fixtures cover the code paths and cannot certify room hardware.
