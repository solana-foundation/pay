# Pay agent plugin

The official [Pay](https://pay.sh) plugin for AI agents. Discover priced APIs
and pay per request (HTTP 402, x402, MPP) with stablecoins, without API keys.
Every payment is confirmed by you before funds move.

This is a portable [Agent Plugins v1](https://agent-plugins.org/specification)
package. It contains:

- **`mcp.json`**: the hosted Pay MCP server (`https://mcp.pay.sh/connect`,
  Streamable HTTP, OAuth sign-in). No local binary, wallet file or API key.
- **`skills/pay`**: an [Agent Skill](https://agentskills.io) that teaches the
  agent how to pick a provider, plan spend, make the smallest useful paid call,
  and stop on a declined payment.

There is no executable code and nothing that downloads or updates itself.

`plugin.json` and `mcp.json` are the source for every host's format.
`agent-plugins/build.mjs` derives the Claude Code files (`.claude-plugin/`,
`.mcp.json`), Antigravity's `mcp_config.json`, the Gemini CLI extension, the
MCP Registry entry and the marketplace ZIPs from them; run
`just connectors sync` after editing either. Keep `mcp.json` to Agent Plugins
1.0.0 fields (`type`, `url`, `headers`): Hermes refuses a server entry with
any other, and the build enforces it.

## Install in Claude Code

```
/plugin marketplace add solana-foundation/pay
/plugin install pay-sh@pay
```

## Install in Claude, ChatGPT, Gemini, Grok or Muse

Until Pay is listed in a host's directory, add it as a custom connector with
the server URL `https://mcp.pay.sh/connect` and sign in when asked:

- **Claude**: Settings → Connectors → Add custom connector.
- **ChatGPT**: enable developer mode in the Apps settings, then create an app
  with the URL.
- **Gemini** (gemini.google.com, personal accounts in the US): add a custom
  app with the URL.
- **Grok** (grok.com): Connectors → New Connector → Custom.
- **Muse**: ask Muse to build a custom connector for the URL.

## Install in Antigravity or Gemini CLI

Download `pay-agent-plugin-<version>.zip` (Antigravity) or
`pay-gemini-extension-<version>.zip` (Gemini CLI) from the
[latest `connectors-v*` release](https://github.com/solana-foundation/pay/releases).
The archives keep their files at the root, so unzip each into its own
directory, then install that directory:

```bash
unzip pay-agent-plugin-<version>.zip -d pay-agent-plugin
agy plugin install ./pay-agent-plugin

unzip pay-gemini-extension-<version>.zip -d pay-gemini-extension
gemini extensions install ./pay-gemini-extension
```

## Install in Hermes Agent

From the Hermes plugin catalog, which still lists the plugin as `pay`:

```bash
hermes plugins install pay
hermes plugins enable pay
```

Or directly from this repository:

```bash
hermes plugins install solana-foundation/pay/agent-plugins/pay --no-enable
hermes plugins enable pay-sh
```

Then connect your Pay account. Hermes signs in only to MCP servers you add
yourself, so add the Pay server once:

```bash
hermes mcp add pay --url https://mcp.pay.sh/connect --auth oauth --connect-timeout 300
```

Your browser opens the Pay sign-in page. Approve access; the command waits up
to five minutes. Hermes then lists the Pay tools. They load in your next
session (or after `/reload-mcp`). To sign in again later, run
`hermes mcp login pay`. Over SSH, follow Hermes's redirect-paste or
port-forwarding instructions.

Keep the name `pay`: your entry then takes the place of the plugin's server
entry, and the plugin keeps providing the `pay` skill.

In **Hermes Desktop**, open **Capabilities → Connectors**, choose **Add your
own**, enter name `pay`, type Streamable HTTP, URL
`https://mcp.pay.sh/connect`, auth OAuth, then choose **Authenticate**.

You can browse the catalog before funding the account. When a call needs a
wallet, Pay replies with a setup link.

### Local wallet instead

To keep the wallet on your machine, install the
[`pay-cli`](../pay-cli/README.md) plugin instead. It runs the local `pay mcp`
server. Both plugins can be installed side by side.

## What to know before installing

- **Spends money, only with your signature.** The `curl` tool pays HTTP 402
  challenges from your Pay balance in stablecoins. Each payment is signed on
  connect.pay.sh, where you approve it with your wallet's passkey; the hosted
  server holds no key of its own for your wallet, and accepts only a plain
  payment transaction. Two of the wallet provider's (Privy) guarantees this
  relies on are not yet verified: that it asks for the passkey on every
  signature, and that Pay's app credentials alone cannot sign for your wallet
  (see [ADR 0004](../../docs/adr/0004-connect-owner-signed-payments.md)). Pay sends the approval link (`https://connect.pay.sh/a/<id>`)
  as an MCP URL elicitation; declining that link refuses the payment. A
  payment left unsigned also waits on connect.pay.sh's home page, and the call
  gives up after about 50 seconds, naming the link. Under cron and other
  unattended runs nobody can sign, so paid calls fail and nothing is spent.
- **Network calls.** Tool calls go to `mcp.pay.sh`, and paid requests reach
  the catalog provider you choose through the Pay gateway.
- **Remote tool set.** The tools are served by the hosted MCP server at runtime
  and are not covered by the pinned commit.
- **No telemetry** is sent by the plugin.

### Hermes specifics

- **Hermes and approval links.** Hermes releases that decline MCP URL
  elicitations refuse every hosted payment this way; catalog tools still
  work. Use a Hermes release that shows URL elicitations, or the
  [`pay-cli`](../pay-cli/README.md) plugin, to pay from Hermes.
- **Untrusted server.** The plugin marks the server `untrusted`, so Hermes
  asks before each write-capable call while the plugin's own server entry is
  in use.
- **Shared account.** Chats that share a Hermes profile share its Pay account.
  Use a personal profile.
- **Credentials.** OAuth tokens are stored by Hermes's MCP client in your
  Hermes home. The plugin reads no credential files.

## License

MIT
