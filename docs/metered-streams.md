# Metered streams

An x402 metered stream sells output by the chunk: the server sends a few
seconds of a song, offers the next chunk, and pauses until it is paid. The
wire protocol is x402 `streaming.md`; pay pays streams with pay-kit's
stream client and the `batch-settlement` scheme.

## Playing a stream

```sh
pay mpv https://host/song                        # or ffplay, vlc
pay mpv --budget 0.25 https://host/song --no-video
pay play https://host/song -- ffplay -nodisp -autoexit {url}
pay fetch --stream https://host/song | ffplay -nodisp -autoexit -
pay curl -o song.mp3 https://host/song
```

pay's own flags go before the URL; everything after it goes to the player.
In `pay play`, `{url}` stands for the local stream URL.

What happens:

1. pay fetches the URL unpaid and reads the `batch-settlement` offer that
   carries `extra.stream`.
2. When the server says how long the stream is, pay prints what all of it
   costs. If that is more than the default budget of 0.10 USDC, pay asks
   before playing; without a terminal to ask on, or with `--budget` set, it
   plays up to the budget and says so. `--yolo-upto` is never exceeded. The
   wallet then approves one escrow: the full price, or the budget if lower.
3. Once the payment channel is confirmed on chain and the first bytes are in,
   pay runs the player with the decoded bytes on its standard input. Every
   refill is a voucher on the same channel. When the player exits, pay stops
   the stream and prints what it cost.

`pay play` runs any program, so it hands over a URL instead: a loopback proxy
(the payer proxy's stream mode) serves the bytes on
`http://127.0.0.1:<port>/<token>`, where the token is 256 random bits. It
serves one `GET`; a second one gets `409`, since a replay would pay again.
`pay curl` on a stream offer does the same with curl as the player, swapping
the stream URL in curl's arguments for the local one.

## Pausing

Pausing the player pauses the payments. pay cannot see the pause itself: the
player stops reading, the buffers between it and the server fill up, and pay
buys no more until they drain. What is already in them is paid for, so they
are kept short: `pay mpv` limits mpv to 10 seconds ahead
(`--cache-secs=10`) and `pay vlc` limits VLC to 128 KiB; the same options
after the URL override them.

With `pay play` and `pay curl` the program reads a local connection, whose
system buffers hold more: up to 400 KB on macOS, 25 seconds of 128 kbps
audio. The player's own buffer comes on top.

`pay gate media` waits ten minutes for a paused listener, then ends the
stream and settles what was played. When the listener comes back within the
replay window (below), pay picks the stream up where it stopped.

## Playing again what you paid for

A seller may replay paid units, free, to the wallet that paid for them.
`pay gate media` does so for five minutes after a listener stops;
`--replay-for 24h` changes that, and `--replay-for 0` turns it off.

Run the same command again within that time. pay plays the paid part from the
start, free, then pays for the rest from the same payment channel. The approval
covers the rest only, and at least one chunk.

- pay keeps each stream's last receipt in `~/.config/pay/streams`, one file per
  stream, readable by you only, and deletes it once it has expired.
- To replay, pay signs a one-time sign-in message for the seller's host. It
  signs nothing else a seller might put in it.
- If the seller no longer has the stream (`pay gate media` forgets when it
  restarts) or another of your wallets paid for it, pay says so and starts over
  at the full price, with a new approval.
- A connection that drops is not picked up by itself; run the command again.

Replay is a proposal, not yet in the x402 specification. The wire format is in
pay-kit's RFD 0001, `docs/rfd/0001-replaying-paid-stream-units.md`.

## Limits

| Limit | Value |
| --- | --- |
| Budget per stream | 10 USDC at most (`STREAM_BUDGET_MAX_BASE_UNITS`) |
| Chunks per stream | the budget's worth, the offer's `maxChunks`, and 100,000 |
| Signing one refill | 15 s |
| Opening the channel, up to the first bytes | 5 min |
| Bytes per proxied stream | 4 GiB |
| Request bodies to the proxy | none accepted |

## Costs to know

Each stream opens a new channel and escrows its full price up front, or its
budget when the price is higher or unknown. What
the stream does not use stays in that channel. pay does not yet reuse an
earlier stream's channel: the server may hold vouchers newer than the chain,
and pay-kit's stream client does not yet resync a reused channel on open.

## Serving a stream

`pay gate media` sells local audio by the second:

```sh
pay --sandbox gate media ~/Music/song.m4a       # in one terminal
pay --sandbox mpv http://127.0.0.1:4570/song    # in another
```

The seller sees one live line per listener, a tally per track (what it earned,
from how many wallets, how many plays completed or were interrupted) and a
running total. Finished plays scroll away above them. Payout receipts show with
`-v`. When stderr is not a terminal, or `NO_DNA` is set, each play prints a line when it starts and
one when it ends, with its track's tally, and every payout its receipt; with
`PAY_LOG_FORMAT=json` each of those is a JSON object.

Pass files or directories (one level). Each track gets a path from its file
name, printed at startup; `GET /` lists them for free. Options:

| Flag | Default | Meaning |
| --- | --- | --- |
| `--price` | `0.001` | USDC per chunk, at most 1 |
| `--per` | `2s` | seconds of audio per chunk, at most one hour |
| `--refill-at` | `1s` | when the next chunk is offered; at least half of `--per` |
| `--bind` | `127.0.0.1:4570` | address to serve on |

Tracks are served as constant-bitrate MP3, so a second is a fixed number of
bytes. An `.mp3` is served as is, minus its ID3 tag. Any other audio file
(`.m4a`, `.aac`, `.flac`, `.wav`, `.ogg`, ...) is transcoded once at startup
to a 128 kbps MP3 with `ffmpeg`, which must be on `PATH`; without it, convert
the file yourself with `ffmpeg -i song.m4a -b:a 128k song.mp3`.

Delivery is paced at 1.25 times real time, and a background task claims and
settles vouchers every 30 seconds. Like `pay gate inference`'s pricing, the
gate charges on localnet only for now and refuses to start without
`--sandbox`. Its operator is the sandbox gateway wallet, funded on Surfpool
and paid into directly.

## Sharing on your tailnet

```sh
pay --sandbox gate media ~/Music/song.m4a --tailnet
```

`--tailnet`, also on `pay gate inference` and `pay gate api`, makes the gate
reachable at `https://<machine>.<tailnet>.ts.net:<port>` from the machines on
your tailnet, until pay exits. It runs the `tailscale serve` of the Tailscale
installed on this machine, which must be logged in, with MagicDNS and HTTPS
certificates on.

- The gate itself listens on loopback only, so nothing on the local network
  reaches it. A port open to the internet with Tailscale Funnel is refused.
- Who may connect is up to your tailnet's access rules; pay adds none.
- Buyer and gate must use the same chain. On the hosted sandbox they do. When
  `PAY_RPC_URL` is a local Surfpool, it is shared too, and pay prints the
  command for the other machine with its `PAY_RPC_URL`. Surfpool lets anyone
  who reaches it change any account, so share it only with play money.

## Sandbox setup

`--sandbox` points both commands at the hosted Surfpool sandbox
(`https://402.surfnet.dev:8899`) and funds both wallets there. To run
everything locally instead, start a Surfpool (it forks mainnet) and point
both terminals at it:

```sh
surfpool start --no-tui
export PAY_RPC_URL=http://127.0.0.1:8899   # in both terminals
```

On the hosted sandbox, expect a slow start: opening the channel can take a
minute or two, and the player starts only after it. On a local Surfpool,
playback starts within seconds.
