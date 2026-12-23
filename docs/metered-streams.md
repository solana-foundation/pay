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
2. pay asks the wallet once to escrow the stream's budget (`--budget`,
   default 0.10 USDC, never above `--yolo-upto` when that is set).
3. A loopback proxy (the payer proxy's stream mode) serves the decoded bytes
   on `http://127.0.0.1:<port>/<token>`, where the token is 256 random bits.
   The first `GET` opens the paid stream; a second one gets `409`, since a
   replay would pay again.
4. pay runs the player on that URL. Every refill is a voucher on the same
   channel. When the player exits, pay stops the stream and prints what it
   cost.

`pay curl` on a stream offer does the same with curl as the player, swapping
the stream URL in curl's arguments for the local one.

## Limits

| Limit | Value |
| --- | --- |
| Budget per stream | 10 USDC at most (`STREAM_BUDGET_MAX_BASE_UNITS`) |
| Chunks per stream | the budget's worth, the offer's `maxChunks`, and 100,000 |
| Signing one refill | 15 s |
| First bytes after the player connects | 90 s |
| Bytes per proxied stream | 4 GiB |
| Request bodies to the proxy | none accepted |

## Costs to know

Each stream opens a new channel and escrows its whole budget up front. What
the stream does not use stays in that channel. pay does not yet reuse an
earlier stream's channel: the server may hold vouchers newer than the chain,
and pay-kit's stream client does not yet resync a reused channel on open.

## Serving a stream

`pay gate` cannot host a metered stream yet: its routes answer one request
with one response, and a stream needs a long-lived SSE response plus refill
requests on the same path. Run pay-kit's example server instead (pay-kit
branch `feat/x402-metered-streaming`):

```sh
ffmpeg -f lavfi -i "sine=frequency=440:duration=12" -ac 2 -ar 44100 -b:a 128k /tmp/tone.mp3
export MPP_OPERATOR_KEY="$(cat operator.json)"   # 64-byte keypair JSON
export MPP_SECRET_KEY="$(openssl rand -hex 32)"
export STREAM_PAY_TO=<receiver address> STREAM_NETWORK=devnet
export STREAM_RPC_URL=http://127.0.0.1:18899 STREAM_BIND=127.0.0.1:4570
cargo run -p solana-pay-kit --example axum_stream_song --features axum -- /tmp/tone.mp3
```

It sells the MP3 at 0.001 USDC per 2-second chunk and paces delivery at
1.25 times real time.

## Local demo on Surfpool

```sh
surfpool start --network devnet --no-tui --port 18899
```

Give the operator and receiver SOL and an empty devnet USDC account with
`surfnet_setAccount` and `surfnet_setTokenAccount`
(mint `4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU`). Then:

```sh
export PAY_RPC_URL=http://127.0.0.1:18899
pay --sandbox fetch --stream http://127.0.0.1:4570/song > /dev/null
pay --sandbox whoami                 # the localnet wallet the first run created
# fund that wallet with SOL and devnet USDC with the same cheatcodes
pay --sandbox mpv http://127.0.0.1:4570/song
pay --sandbox fetch --stream http://127.0.0.1:4570/song | ffplay -nodisp -autoexit -
```

The offer's Surfpool blockhash routes the payment to `localnet`, where
`--sandbox` creates a wallet on first use. It funds that wallet with mainnet
USDC only, so on a devnet fork the first stream fails at the channel open
until the wallet holds devnet USDC.
