<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://github.com/solana-foundation/pay/raw/main/docs/assets/banner-main-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="https://github.com/solana-foundation/pay/raw/main/docs/assets/banner-main-light.png">
    <img alt="pay.sh" width="100%" src="https://github.com/solana-foundation/pay/raw/main/docs/assets/banner-main-light.png">
  </picture>
</div>

<p align="center">
  <a href="https://skills.sh/solana-foundation/pay"><img alt="skills.sh" src="https://skills.sh/b/solana-foundation/pay"></a>
  <a href="https://x402.org"><img alt="x402" src="https://img.shields.io/badge/protocol-x402-black"></a>
  <a href="https://paymentauth.org"><img alt="MPP" src="https://img.shields.io/badge/protocol-MPP-black"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-green"></a>
</p>

<p align="center">
  <b>Let your agent use paid APIs, and let agents pay for yours, with no platform fee.</b>
</p>

<p align="center">
  <a href="#use-it-in-your-ai-app">Use it in your AI app</a> ·
  <a href="#installation">Install the CLI</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="https://pay.sh/docs">Docs</a>
</p>

---

## What is pay.sh

**Eleven tabs open to compare three image models?** Keep one. Ask your agent to draw the same idea with FLUX, Recraft and Nano Banana, and the results land side by side in the chat. The same goes for live web search, translating a contract, reading a scanned receipt or finding a quiet café nearby. Your agent picks the right API from the pay.sh catalog, tells you the price, usually a fraction of a cent, and runs it once you say yes. You never leave the conversation or create an account somewhere else.

**For the people building those APIs, the math finally works.** A card processor's cut plus its fixed fee per charge swallows a $0.001 sale whole, so per-call pricing has always been out of reach. With pay.sh, an agent pays your API the moment it calls it, in stablecoins, straight to your wallet, and pay.sh takes nothing. Price a call at a tenth of a cent if you like. [List it once](https://github.com/solana-foundation/pay-skills), and every agent on pay.sh can become a paying customer on its first request.

Under the hood, pay.sh speaks HTTP 402 Payment Required through the two open standards for it, [x402](https://x402.org) and [MPP](https://paymentauth.org). When an API answers 402, pay prepares the stablecoin payment, you approve it, and pay retries the request with the proof. Nothing is paid without your approval: Touch ID or your OS keychain on your own machine, a passkey on connect.pay.sh in a chat app. pay.sh is open source from the Solana Foundation.

```sh
# Without pay, you get a 402
curl https://debugger.pay.sh/mpp/quote/AAPL

# With pay, it handles the 402 challenge and returns the response
pay curl https://debugger.pay.sh/mpp/quote/AAPL
```

## Use it in your AI app

pay.sh runs as a hosted MCP server at `https://mcp.pay.sh/connect`, with OAuth sign-in and no keys to manage. Add it where you already chat:

| App | How |
| --- | --- |
| ChatGPT | Open [pay.sh in ChatGPT's plugin directory](https://chatgpt.com/plugins/plugin_asdk_app_6b25ae7b6a84819182bb839a90fc9953) and connect it. |
| Claude Code | `/plugin marketplace add solana-foundation/pay`, then `/plugin install pay-sh@pay`. |
| Claude, Grok, Muse | Add `https://mcp.pay.sh/connect` as a custom connector. The switch on [pay.sh](https://pay.sh) opens each one for you. |
| Hermes | `hermes plugins install pay`, then `hermes plugins enable pay`. |
| Any other MCP client | Add `https://mcp.pay.sh/connect` as a remote (streamable HTTP) MCP server with OAuth. |

The [AI agents guide](https://pay.sh/docs/using-pay/ai-agents) has the details. To pay from a wallet on your own machine instead, use the CLI below: `pay claude` and `pay codex` start your agent with pay already in it.

## pay.sh in action

<a href="https://www.youtube.com/playlist?list=PLfF4misS6NgI">
  <picture>
    <source srcset="https://github.com/solana-foundation/pay/raw/main/docs/assets/youtube.png">
    <img alt="pay.sh video series on YouTube" width="100%" src="https://github.com/solana-foundation/pay/raw/main/docs/assets/youtube.png">
  </picture>
</a>

## Key Features

### 💵 Transparent 402 Handling

Wrap your CLI (`curl`, `claude`, `codex`, etc.) -- when an API returns 402, `pay` detects the payment protocol, prepares the stablecoin transaction, asks the local wallet to authorize and sign it, then retries with the payment proof.

Supports both live payment standards on Solana:
- **[MPP](https://paymentauth.org/draft-solana-charge-00.html/)** — Machine Payments Protocol
- **[x402](https://x402.org/)** — x402 Payment Protocol

Stablecoins deployed to Solana are supported out of the box.

### 🤖 AI-Native with MCP

`pay` ships with a built-in [MCP](https://modelcontextprotocol.io/) server, letting AI assistants request paid API calls through the same local wallet-approval flow.

```sh
# Run Claude Code or Codex with pay injected into the agent session
pay claude
pay codex
```

For unattended agents, `pay mcp` can enforce pay-kit's payment permissions
before any transaction is built or signed. Configure them inline or with a
strict YAML file:

```sh
pay mcp --allow-origin https://api.example.com --allow-network mainnet --max-payment '$1.00'
pay mcp --permissions ./pay-permissions.yml
```

```yaml
origins: [https://api.example.com]
networks: [mainnet]
max_payment: "$1.00"
allow_any_asset: false
```

Configured permissions apply to MPP charge and x402 exact, upto, and
batch-settlement payments. Stateful MPP sessions and subscriptions fail closed
while a permission policy is active.

ACP clients such as Buzz can launch the same paid inference route without
sharing their protocol stream with Pay:

```sh
# Interactive provider/model selection when run from a terminal
pay acp goose

# Deterministic configuration for a headless ACP client
pay acp goose --provider alibaba --model qwen3.7-plus
```

`pay acp` supports `goose`, `claude`, and `codex`. It starts the payer proxy,
configures the selected ACP adapter to use it, and passes ACP JSON-RPC through
stdin/stdout unchanged. Headless clients may set `PAY_ACP_PROVIDER` and
`PAY_ACP_MODEL` instead of passing flags.

### 🛠️ Payment debugging and simulations

`pay` ships with an embedded Payment Debugger — a local web UI that visualizes every 402 challenge-response cycle as a sequence diagram. See exactly which headers were sent, which protocol was used (MPP or x402), and where things went wrong.

Everything runs locally — no data leaves your machine.

```sh
# Start a gateway with the debugger on any paywall
pay gate api paywall.yml --debugger

# Discover and gate local inference with optional per-model rates
pay --sandbox gate inference rates.yml

# Or run the bundled demo (sandbox + debugger + sample endpoints)
pay gate demo
```

A [public debugger](https://debugger.pay.sh) is also available.

### 🔐 Gated Payments via Biometrics

`pay` lets AI agents use paid APIs without giving them your private key or an API-wide spending credential.

When a command, Claude Code, Codex, or another MCP client hits a paid endpoint, `pay` prepares the payment locally and asks your wallet backend to authorize the signature. On macOS, that means Touch ID via Keychain. On Windows, Windows Hello. On Linux, GNOME Keyring / polkit. If you reject the prompt, the payment is not signed and the request does not go through.

  
```sh
pay setup    # Touch ID on macOS, Windows Hello on Windows, GNOME Keyring on Linux, or choose 1Password
```

Prefer to keep no key on the machine at all? `pay` can also sign through an [Openfort backend wallet](https://www.openfort.io/docs/products/server/accounts): the private key stays in Openfort's TEE, each payment is a policy-checked API call, and the local credentials are revocable.

```sh
pay account new agent --backend openfort   # connect an existing Openfort backend wallet (acc_…)
```

Setting up a server or script? Pass the credentials from files or environment variables instead of prompts. They still go into the OS secret store, so the host needs one. Add `--wallet-id acc_…` if the project has more than one Solana wallet.

```sh
pay setup --backend openfort \
  --credential secret_key=@/run/secrets/openfort-secret-key \
  --credential wallet_secret=@/run/secrets/openfort-wallet-secret

OPENFORT_SECRET_KEY=… OPENFORT_WALLET_SECRET=… pay setup --backend openfort   # same, from the environment
```

### 📚 Open Source Catalog

The paid API catalog is open source in the [`pay-skills`](https://github.com/solana-foundation/pay-skills) repo.

Anyone can contribute a provider listing, improve endpoint metadata, or add usage guidance for agents. Catalog entries follow the [`pay-skills` contributing guide](https://github.com/solana-foundation/pay-skills/blob/main/CONTRIBUTING.md), which defines the metadata, pricing, endpoint, and usage-note standards that keep **Agent experience** consistent.
  
```sh
  pay skills search "maps"
```

Good catalog entries make paid APIs easier for both humans and agents to discover, compare, and use safely.

## Installation

### Prebuilt Binaries

```sh
# macOS
brew install pay

# via NPM
npm install -g @solana/pay
```

### From Source

```sh
git clone https://github.com/solana-foundation/pay.git
cd pay
just install pay
```

### Verify

```sh
pay --version
```

## Quick Start

```sh
# 1. Setup your account
pay setup
pay whoami

# 2. Make a paid gated API call to https://debugger.pay.sh sandbox endpoints
pay --sandbox curl https://debugger.pay.sh/mpp/quote/AAPL

# 3. Or let your AI agent handle it
pay claude
```

## Contributing

```sh
cd rust
just build   # release binary
just test    # all tests
just lint    # clippy (warnings = errors)
```

We welcome contributions — check [open issues](https://github.com/solana-foundation/pay/issues) to get started.

## Troubleshooting

### Linux: `pay topup` or `pay curl` errors with "auth failed"

GNOME Keyring auth uses polkit, which requires a one-time setup step:

```sh
sudo cp rust/config/polkit/sh.pay.unlock-keypair.policy /usr/share/polkit-1/actions/
```

This grants `pay` the right to prompt for your password or fingerprint before accessing the keypair.

## License

MIT — see [LICENSE](./LICENSE).

Subject to the foregoing, the Terms of Service available at [solana.com/tos](https://solana.com/tos)
