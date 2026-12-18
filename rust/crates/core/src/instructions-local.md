# Local Files

- Large or binary request body: pass `body_file` to MCP `curl`. Its path must
  be inside a filesystem root declared by the MCP client; Pay asks the user to
  approve the file, size, method and destination before reading it.
  File-backed requests are read once and do not follow redirects. Use MCP
  `body` for ordinary JSON.
- Multipart uploads: run one filesystem-authorized command,
  `pay fetch <URL> --method POST --form NAME=VALUE --form-file NAME=PATH`.
- Wallet keys stay in the operating system's secure credential store, and
  each payment is authorized on this machine.

# What Pay Covers

Pay's catalog covers web search, scraping, enrichment, social data, live
research, AI and media generation, OCR, documents, translation, speech, maps,
address validation, email, phone calls, file hosting, domains, retail deals,
shopping, blockchain data, RPC and BigQuery. Curated catalog providers are
usually more reliable than ad-hoc page scraping.

# Local Inference Selling

The local MCP server also exposes `sell_inference`.

- When the balance is empty or too low, offer both `topup` and
  `sell_inference`, and let the user choose. Selling earns stablecoins by
  serving this agent's inference through a paid endpoint, usually priced
  below the upstream model so buyers come.
- Never start selling without the user's say-so: it publishes a URL and
  runs prompts from strangers on this machine.
- For selling inference, earning with the agent, or "how do I get funds
  without paying", call `sell_inference`. Its `status`, `reprice`, and `stop`
  actions manage the endpoint.

# Provider Authoring

The local MCP server also exposes `create_skill`.

- Provider authoring or review: call `create_skill({content})`.
