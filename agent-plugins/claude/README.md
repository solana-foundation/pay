# pay.sh

When Claude calls an API that asks for payment (HTTP 402, x402 or MPP), Pay takes care of it: it prepares the exact payment, you approve it with your passkey on connect.pay.sh, and Claude gets the API's response. There is no API key to create and no account or subscription with the provider.

Pay.sh is a public good: you pay only the API's price, with no fee on top, and Pay covers the Solana network fee.

Pay keeps a catalog of paid APIs, and in Claude its payment tool only calls APIs in that catalog: it cannot fetch arbitrary addresses.

The plugin connects Claude to Pay's hosted MCP server (`https://mcp.pay.sh/connect`)
and bundles the `pay` skill. Sign in to Pay the first time Claude asks.

## Install

```
/plugin marketplace add solana-foundation/pay
/plugin install pay-sh@pay-sh
```

## What to know before installing

- **Spends money, only with your signature.** The `curl` tool pays HTTP 402
  challenges from your Pay balance in stablecoins. Each payment is signed on
  connect.pay.sh, where you approve it with your wallet's passkey; the hosted
  server holds no key of its own for your wallet, and accepts only a plain
  payment transaction. Two of the wallet provider's (Privy) guarantees this
  relies on are not yet verified: that it asks for the passkey on every
  signature, and that Pay's app credentials alone cannot sign for your wallet
  (see [ADR 0004](https://github.com/solana-foundation/pay/blob/main/docs/adr/0004-connect-owner-signed-payments.md)). Pay sends the approval link (`https://connect.pay.sh/a/<id>`)
  as an MCP URL elicitation; declining that link refuses the payment. A
  payment left unsigned also waits on connect.pay.sh's home page, and the call
  gives up after about 50 seconds, naming the link. Under cron and other
  unattended runs nobody can sign, so paid calls fail and nothing is spent.
- **Network calls.** Tool calls go to `mcp.pay.sh`, and paid requests reach
  the catalog provider you choose through the Pay gateway.
- **Remote tool set.** The tools are served by the hosted MCP server at runtime
  and are not covered by the pinned commit.
- **No telemetry** is sent by the plugin.

## Links

- [Documentation](https://pay.sh/docs/using-pay/ai-agents)
- [Support](https://github.com/solana-foundation/pay/issues)
- [Privacy](https://pay.sh/privacy)
- [Terms](https://pay.sh/terms)
- [Source and other AI hosts](https://github.com/solana-foundation/pay/tree/main/agent-plugins/pay)
