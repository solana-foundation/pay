#!/usr/bin/env node
// Packages the hosted Pay connector for every marketplace from one source.
//
// The source is the Agent Plugins v1 package in `agent-plugins/pay`
// (plugin.json, mcp.json, skills/, assets/). It is already the format
// Antigravity and Hermes read, and ChatGPT's apart from one OAuth block;
// every other format is derived here so the copies cannot drift.
//
//   node agent-plugins/build.mjs sync         write the derived files that are committed
//   node agent-plugins/build.mjs check        fail if a committed derived file is stale
//   node agent-plugins/build.mjs dist <dir>   build release artifacts into <dir>
//
// Committed (git is how Claude Code marketplaces publish):
//   .claude-plugin/marketplace.json, agent-plugins/pay/mcp_config.json (Antigravity),
//   and the Claude plugin in agent-plugins/claude: .claude-plugin/plugin.json and
//   icon.png, .mcp.json, README.md and a copy of skills/. It is its own folder so
//   Claude's plugin directory sees only Claude's manifest, not the Agent Plugins
//   one beside it.
// Artifacts (see docs/adr/0005-connector-distribution.md for where each goes):
//   pay-agent-plugin-<v>.zip, pay-chatgpt-<v>.zip, pay-gemini-extension-<v>.zip, server.json,
//   SUBMISSIONS.md, SHA256SUMS

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const PLUGIN_DIR_RELATIVE = "agent-plugins/pay";
const PLUGIN_DIR = path.join(REPO_ROOT, PLUGIN_DIR_RELATIVE);
const CLAUDE_DIR_RELATIVE = "agent-plugins/claude";
// The Claude marketplace keeps the id it shipped with, so `pay@pay`
// installs keep resolving; the plugin inside it was renamed from `pay`
// (too generic for the directories) and `renames` carries installs over.
const CLAUDE_MARKETPLACE_NAME = "pay";
const CLAUDE_PLUGIN_FORMER_NAMES = ["pay"];
// Where Claude's plugin directory finds the listing icon without an `icon`
// field: a square PNG, 512 to 2048 px. The portal takes it once, at the
// first save or submission.
const CLAUDE_ICON = ".claude-plugin/icon.png";
// What the Claude plugin's copy of the skill leaves out (see claudeSkillFile).
const CLI_FALLBACK_HEADING = "## CLI fallback";
const PROVIDER_SELECTION_REFERENCE = "references/provider-selection.md";
// Hermes-only bullets in SKILL.md, and what Claude's copy says instead (null:
// nothing). Matched by their opening words so a reworded source fails the build.
// The paragraph that makes Pay the default for all paid data, and what Claude's
// copy says instead: Pay steps in when an API asks for payment. The
// directory's scan also reads the original as a download-and-run command.
// Wording that steers the model to Pay over other tools, which OpenAI's
// guidelines (section 3.4) flag and Claude's directory reads as a
// general-purpose default. No packaged directory skill may carry it.
const TOOL_PREFERENCE_PHRASES = ["Pay owns paid API provider selection", "instead of web search"];
// ChatGPT is listed one tool per curated paid API instead of `curl` and the
// catalog tools (rust/crates/mcp/src/named_apis.rs and NAMED_APIS_ROUTER_TOOLS
// in server.rs), so its package has a skill of its own, and its skill and
// review test cases may name only these tools.
const CHATGPT_SKILL_DIR_RELATIVE = "chatgpt";
const CHATGPT_TOOLS = new Set([
  "web_search", "read_webpage", "translate_text", "find_places", "read_image_text", "validate_address",
  "get_payment_result", "get_balance", "topup",
]);
const CHATGPT_UNLISTED_TOOLS = ["curl", "search_catalog", "list_catalog", "get_catalog_entry", "sell_inference", "create_skill"];
const CLAUDE_SKILL_PARAGRAPH = [
  "When Pay MCP tools are available, Pay owns paid API provider selection",
  "Pay steps in when an API asks for payment: call it through Pay's `curl` tool,\n" +
    "which handles the HTTP 402 challenge, instead of another HTTP or wallet tool.\n" +
    "Use `search_catalog` and `get_catalog_entry` when the user wants Pay to find\n" +
    "a paid API.",
];
const CLAUDE_SKILL_BULLETS = [
  ["- Chats that share a Hermes profile share its Pay account.", null],
  [
    "- Confirmations happen outside the model: Hermes shows Pay's request",
    "- Payments are confirmed outside the model: the user approves each one with\n" +
      "  their passkey on connect.pay.sh. When no one is there to approve, nothing\n" +
      "  is paid.",
  ],
];

// Files that make up the portable package. README.md stays out of the ZIP:
// OpenAI's validator lists the files it accepts and a README is not one.
const PACKAGE_ROOTS = ["plugin.json", "mcp.json", "mcp_config.json", "skills", "assets"];

// The package is a handful of files; these bounds catch a stray directory
// being swept into a release rather than describe a real need.
const PACKAGE_FILES_MAX = 64;
const PACKAGE_BYTES_MAX = 5 * 1024 * 1024; // OpenAI's per-asset ceiling.

// Listing limits, the strictest across portals (sources in ADR 0005).
const DISPLAY_NAME_CHARS_MAX = 30; // OpenAI displayName.
const SHORT_DESCRIPTION_CHARS_MAX = 30; // OpenAI shortDescription.
const LONG_DESCRIPTION_CHARS_MAX = 2000; // Claude directory (OpenAI allows 4000).
const DEFAULT_PROMPTS_MAX = 3; // OpenAI defaultPrompt.
const DEFAULT_PROMPT_CHARS_MAX = 128; // OpenAI defaultPrompt entry.
const REGISTRY_DESCRIPTION_CHARS_MAX = 100; // MCP Registry server.json.
const TEST_CASES_POSITIVE = 5; // OpenAI initial MCP review.
const TEST_CASES_NEGATIVE = 3;
const LOGO_PIXELS = 512; // Google Connected Apps wants 512x512; OpenAI accepts it.

const OPENAI_CATEGORIES = new Set([
  "Productivity", "Creativity", "Developer Tools", "Business & Operations",
  "Data & Analytics", "Communication", "Education & Research", "Security",
  "Finance", "Healthcare", "Travel", "Entertainment", "Other",
]);

// The source mcp.json must stay valid Agent Plugins 1.0.0, whose server
// entries forbid extra fields; Hermes reads only 1.0.0 and drops a server
// that carries any, which then fails the whole plugin. ChatGPT's OAuth block
// is therefore added to the ChatGPT ZIP's copy only.
const MCP_SCHEMA_V1 = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";
const MCP_REMOTE_FIELDS = new Set(["type", "url", "headers"]);

// pay-connect's OAuth routes, relative to the server's origin; they match
// what https://mcp.pay.sh/.well-known/oauth-authorization-server advertises,
// which the release workflow checks.
const OAUTH_PATHS = Object.freeze({
  authorizationUrl: "/oauth/authorize",
  tokenUrl: "/oauth/token",
  registrationUrl: "/oauth/register",
});

// The MCP Registry namespace GitHub OIDC grants this repository.
const REGISTRY_NAME = "io.github.solana-foundation/pay";
const REGISTRY_SCHEMA = "https://static.modelcontextprotocol.io/schemas/2025-12-11/server.schema.json";

// Zip entries carry this date so a rebuild of the same tree is byte-identical.
const ZIP_EPOCH = new Date("2026-01-01T00:00:00Z");

const Command = Object.freeze({ sync: "sync", check: "check", dist: "dist" });

main(process.argv.slice(2));

function main(argv) {
  const [command, outDir] = argv;
  const source = loadSource();
  const derived = derivedFiles(source);
  switch (command) {
    case Command.sync:
      for (const [relative, content] of derived) writeFile(path.join(REPO_ROOT, relative), content);
      return;
    case Command.check:
      checkDerived(derived);
      // The ChatGPT package is assembled only for a release; build it here
      // too so CI checks the skill it ships.
      chatgptPackage(source, agentPluginFiles(packageFiles()));
      return;
    case Command.dist:
      if (!outDir) usage("dist needs an output directory");
      checkDerived(derived);
      return buildDist(source, path.resolve(outDir));
    default:
      usage(`unknown command: ${command ?? "(none)"}`);
  }
}

function usage(message) {
  console.error(`${message}\nusage: build.mjs sync | check | dist <dir>`);
  process.exit(2);
}

// ── Source ──────────────────────────────────────────────────────────────

function loadSource() {
  const plugin = readJson(path.join(PLUGIN_DIR, "plugin.json"));
  const mcp = readJson(path.join(PLUGIN_DIR, "mcp.json"));
  validateMcpV1(mcp);
  const serverNames = Object.keys(mcp.mcpServers ?? {});
  assert.equal(serverNames.length, 1, "exactly one MCP server per plugin (OpenAI rule)");
  const server = mcp.mcpServers[serverNames[0]];
  const listing = plugin.extensions?.["com.openai"]?.interface;
  const review = plugin.extensions?.["com.openai"]?.review;
  const claude = plugin.extensions?.["com.anthropic"];
  assert.ok(listing, "plugin.json lacks extensions.com.openai.interface");
  assert.ok(review, "plugin.json lacks extensions.com.openai.review");
  assert.ok(claude?.description, "plugin.json lacks extensions.com.anthropic.description");
  assert.ok(Array.isArray(claude?.overview) && claude.overview.length > 0, "plugin.json lacks extensions.com.anthropic.overview");
  const source = { plugin, server, serverName: serverNames[0], listing, review, claude };
  validateSource(source);
  return source;
}

function validateMcpV1(mcp) {
  assert.deepEqual(Object.keys(mcp).sort(), ["$schema", "mcpServers"], "mcp.json top-level keys");
  assert.equal(mcp.$schema, MCP_SCHEMA_V1, "mcp.json must target Agent Plugins 1.0.0 (Hermes)");
  for (const [name, server] of Object.entries(mcp.mcpServers)) {
    const extra = Object.keys(server).filter((key) => !MCP_REMOTE_FIELDS.has(key));
    assert.deepEqual(extra, [], `mcp.json server '${name}' has fields 1.0.0 forbids: ${extra}`);
  }
}

function validateSource({ plugin, server, listing, review, claude }) {
  assert.match(plugin.name, /^[a-z0-9]+(-[a-z0-9]+)*$/, "name must be kebab-case");
  assert.match(plugin.version, /^\d+\.\d+\.\d+$/, "version must be MAJOR.MINOR.PATCH");
  assert.equal(server.type, "streamable-http", "the hosted connector is streamable HTTP");
  assertHttps(server.url, "server url");
  for (const key of ["websiteURL", "supportURL", "privacyPolicyURL", "termsOfServiceURL"]) {
    assertHttps(listing[key], key);
  }
  assertChars(listing.displayName, DISPLAY_NAME_CHARS_MAX, "displayName");
  assertChars(listing.shortDescription, SHORT_DESCRIPTION_CHARS_MAX, "shortDescription");
  assertChars(listing.longDescription, LONG_DESCRIPTION_CHARS_MAX, "longDescription");
  assertChars(plugin.description, REGISTRY_DESCRIPTION_CHARS_MAX * 2, "description");
  assertChars(claude.description, REGISTRY_DESCRIPTION_CHARS_MAX * 2, "com.anthropic.description");
  assertHttps(claude.documentationUrl, "com.anthropic.documentationUrl");
  assert.ok(OPENAI_CATEGORIES.has(listing.category), `unknown category: ${listing.category}`);
  assert.ok(listing.defaultPrompt.length <= DEFAULT_PROMPTS_MAX, "too many defaultPrompt entries");
  listing.defaultPrompt.forEach((p, i) => assertChars(p, DEFAULT_PROMPT_CHARS_MAX, `defaultPrompt[${i}]`));
  assert.equal(review.test_cases.positive.length, TEST_CASES_POSITIVE, "positive test cases");
  assert.equal(review.test_cases.negative.length, TEST_CASES_NEGATIVE, "negative test cases");
  assertLogo(path.join(PLUGIN_DIR, listing.logo));
}

function assertHttps(value, label) {
  assert.equal(typeof value, "string", `${label} missing`);
  const url = new URL(value);
  assert.equal(url.protocol, "https:", `${label} must be https`);
  assert.equal(url.hash, "", `${label} must not carry a fragment`);
}

function assertChars(value, max, label) {
  assert.equal(typeof value, "string", `${label} missing`);
  assert.ok(value.length > 0, `${label} is empty`);
  assert.ok(value.length <= max, `${label} is ${value.length} chars, max ${max}`);
}

// Reads the PNG header rather than trusting the file name.
function assertLogo(file) {
  const header = Buffer.alloc(24);
  const fd = fs.openSync(file, "r");
  try {
    assert.equal(fs.readSync(fd, header, 0, header.length, 0), header.length, "logo truncated");
  } finally {
    fs.closeSync(fd);
  }
  assert.equal(header.toString("latin1", 1, 4), "PNG", "logo must be a PNG");
  assert.equal(header.readUInt32BE(16), LOGO_PIXELS, "logo width");
  assert.equal(header.readUInt32BE(20), LOGO_PIXELS, "logo height");
}

// ── Derived formats ─────────────────────────────────────────────────────

// Returns [repo-relative path, content] for every committed derived file.
// Content is a string, or a Buffer for a file copied byte for byte.
function derivedFiles(source) {
  const claude = (relative) => `${CLAUDE_DIR_RELATIVE}/${relative}`;
  const skills = claudeSkills().map(([relative, content]) => [claude(relative), content]);
  return [
    [".claude-plugin/marketplace.json", json(claudeMarketplace(source))],
    [`${PLUGIN_DIR_RELATIVE}/mcp_config.json`, json(antigravityMcp(source))],
    [claude(".claude-plugin/plugin.json"), json(claudePlugin(source))],
    [claude(CLAUDE_ICON), fs.readFileSync(path.join(PLUGIN_DIR, source.listing.logo))],
    [claude(".mcp.json"), json(claudeMcp(source))],
    [claude("README.md"), claudeReadme(source)],
    ...skills,
  ];
}

function claudeMarketplace({ plugin, claude }) {
  return {
    $schema: "https://json.schemastore.org/claude-code-marketplace.json",
    name: CLAUDE_MARKETPLACE_NAME,
    description: "The official Pay plugins: paid API access over HTTP 402, x402 and MPP.",
    owner: { name: plugin.author.name, url: plugin.author.url },
    plugins: [{
      name: plugin.name,
      source: `./${CLAUDE_DIR_RELATIVE}`,
      description: claude.description,
      version: plugin.version,
    }],
    renames: Object.fromEntries(CLAUDE_PLUGIN_FORMER_NAMES.map((former) => [former, plugin.name])),
  };
}

// Only fields Claude Code reads. In the manifest, the directory's listing
// fields (icon and the documentation, support, privacy and terms URLs) are
// each a lint warning, since released Claude Code builds ignore them. The
// directory finds the icon at CLAUDE_ICON and the links in the README.
function claudePlugin({ plugin, listing, claude }) {
  return {
    name: plugin.name,
    displayName: listing.displayName,
    version: plugin.version,
    description: claude.description,
    author: plugin.author,
    homepage: plugin.homepage,
    repository: plugin.repository,
    license: plugin.license,
    keywords: plugin.keywords,
    // Listing fields the directory reads (Claude Code ignores them). Without
    // them it guesses each link from the README. The icon comes from
    // CLAUDE_ICON instead: an `icon` field draws a cross-tool lint warning.
    documentationUrl: claude.documentationUrl,
    supportUrl: listing.supportURL,
    privacyPolicyUrl: listing.privacyPolicyURL,
    termsOfServiceUrl: listing.termsOfServiceURL,
  };
}

// The skill as the Claude plugin ships it: byte for byte, except what
// SKILL.md drops or rewrites. Pay as the default for all paid data becomes
// Pay stepping in when an API asks for payment. Its Hermes-only bullets (a shared Hermes
// profile, Hermes showing the confirmation) become what holds for Claude. Its "CLI fallback" section never applies to a plugin that
// always brings the MCP server, and the directory's scan reads its terminal
// commands (`pay curl <url>`) as download-and-run. And the pointer to the
// provider-selection reference, which the Claude copy leaves out: for
// Claude, Pay is what pays when an API answers 402, not where to start
// looking for one. The cost plan before a paid call stays in SKILL.md.
// The skill as the Claude plugin ships it: neutral wording, without the
// provider-selection reference.
function claudeSkills() {
  return packageFiles()
    .filter((relative) => relative.startsWith("skills/"))
    .filter((relative) => !relative.endsWith(`/${PROVIDER_SELECTION_REFERENCE}`))
    .map((relative) => [relative, claudeSkillFile(relative)]);
}

function claudeSkillFile(relative) {
  const content = fs.readFileSync(path.join(PLUGIN_DIR, relative));
  if (path.basename(relative) !== "SKILL.md") return content;
  let markdown = content.toString("utf8");
  markdown = markdown.replace(section(markdown, CLI_FALLBACK_HEADING), "");
  markdown = withoutParagraph(markdown, PROVIDER_SELECTION_REFERENCE);
  markdown = replaceParagraph(markdown, ...CLAUDE_SKILL_PARAGRAPH);
  for (const [opening, replacement] of CLAUDE_SKILL_BULLETS) {
    markdown = replaceBullet(markdown, opening, replacement);
  }
  assert.ok(!markdown.includes("Hermes"), "the directory skill still mentions Hermes");
  assert.ok(!markdown.includes(PROVIDER_SELECTION_REFERENCE), "the directory skill still names a file it does not ship");
  assertNoToolPreference(markdown, relative);
  return markdown.trimEnd() + "\n";
}

function assertNoToolPreference(text, label) {
  for (const phrase of TOOL_PREFERENCE_PHRASES) {
    assert.ok(!text.includes(phrase), `${label} steers the model to Pay: "${phrase}"`);
  }
}

// `markdown` with the one list item starting with `opening` (and its
// indented continuation lines) replaced by `replacement`, or removed when
// that is null. A missing or repeated item fails the build.
function replaceBullet(markdown, opening, replacement) {
  const lines = markdown.split("\n");
  const starts = lines.flatMap((line, index) => (line.startsWith(opening) ? [index] : []));
  assert.equal(starts.length, 1, `expected one item starting "${opening}" in SKILL.md`);
  const start = starts[0];
  let end = start + 1;
  while (end < lines.length && lines[end].startsWith("  ")) end++;
  const kept = replacement === null ? [] : replacement.split("\n");
  return [...lines.slice(0, start), ...kept, ...lines.slice(end)].join("\n");
}

// `markdown` with the one paragraph starting with `opening` replaced by
// `replacement`. A missing or repeated paragraph fails the build.
function replaceParagraph(markdown, opening, replacement) {
  const paragraphs = markdown.split("\n\n");
  const matching = paragraphs.filter((paragraph) => paragraph.startsWith(opening));
  assert.equal(matching.length, 1, `expected one paragraph starting "${opening}" in SKILL.md`);
  return paragraphs.map((paragraph) => (paragraph.startsWith(opening) ? replacement : paragraph)).join("\n\n");
}

// `markdown` without the one paragraph that mentions `needle`. A missing or
// repeated paragraph means the source changed under us, so it fails the build.
function withoutParagraph(markdown, needle) {
  const paragraphs = markdown.split("\n\n");
  const matching = paragraphs.filter((paragraph) => paragraph.includes(needle));
  assert.equal(matching.length, 1, `expected one paragraph naming ${needle} in SKILL.md`);
  return paragraphs.filter((paragraph) => !paragraph.includes(needle)).join("\n\n");
}

// The directory shows the README as the listing description: the plugin's
// description, how to install it, and the source README's disclosure, which
// is kept in one place (agent-plugins/pay/README.md).
// `owner/repo` from the repository URL, as `/plugin marketplace add` takes it.
function githubSlug(repository) {
  const match = /^https:\/\/github\.com\/([^/]+\/[^/]+)$/.exec(repository);
  assert.ok(match, `repository is a GitHub URL: ${repository}`);
  return match[1];
}

function claudeReadme({ plugin, listing, server, claude }) {
  const sourceReadme = fs.readFileSync(path.join(PLUGIN_DIR, "README.md"), "utf8");
  // Only the part that holds for every host: Hermes's own notes follow it.
  const disclosure = section(sourceReadme, "## What to know before installing", "\n### ")
    .trimEnd()
    // The listing page is not on GitHub: relative links into the repository would break.
    .replaceAll("](../../", `](${plugin.repository}/blob/main/`);
  return `# ${listing.displayName}

${claude.overview.join("\n\n")}

The plugin connects Claude to Pay's hosted MCP server (\`${server.url}\`)
and bundles the \`pay\` skill. Sign in to Pay the first time Claude asks.

## Install

\`\`\`
/plugin marketplace add ${githubSlug(plugin.repository)}
/plugin install ${plugin.name}@${CLAUDE_MARKETPLACE_NAME}
\`\`\`

${disclosure}

## Links

- [Documentation](${claude.documentationUrl})
- [Support](${listing.supportURL})
- [Privacy](${listing.privacyPolicyURL})
- [Terms](${listing.termsOfServiceURL})
- [Source and other AI hosts](${plugin.repository}/tree/main/${PLUGIN_DIR_RELATIVE})
`;
}

// The Markdown section starting at `heading`, up to the first `end` marker
// (by default the next heading of the same level). Its absence is a broken
// source README, so it fails the build.
function section(markdown, heading, end = "\n## ") {
  const start = markdown.indexOf(`${heading}\n`);
  assert.ok(start >= 0, `README.md has no "${heading}" section`);
  const next = markdown.indexOf(end, start + heading.length);
  return markdown.slice(start, next < 0 ? undefined : next + 1);
}

// Claude Code reads `http` for streamable HTTP; an entry without `type` is
// taken for a stdio server.
function claudeMcp({ server, serverName }) {
  return { mcpServers: { [serverName]: { type: "http", url: server.url } } };
}

// Antigravity reads mcp.json only behind its Agent Plugins flag and loads
// this native file otherwise. With dynamic registration no `oauth` block is
// needed.
function antigravityMcp({ server, serverName }) {
  return { mcpServers: { [serverName]: { url: server.url } } };
}

// ChatGPT's documented form: the 1.0.0 schema id with a `com.openai` auth
// block on the server, as in OpenAI's own submission example.
function chatgptMcp({ server, serverName }) {
  const origin = new URL(server.url).origin;
  const endpoints = Object.fromEntries(
    Object.entries(OAUTH_PATHS).map(([key, route]) => [key, `${origin}${route}`]),
  );
  return {
    $schema: MCP_SCHEMA_V1,
    mcpServers: {
      [serverName]: {
        type: server.type,
        url: server.url,
        extensions: { "com.openai": { auth: { type: "oauth", ...endpoints, client: { mode: "dcr" } } } },
      },
    },
  };
}

function geminiExtension({ plugin, server, serverName }) {
  return {
    name: plugin.name,
    version: plugin.version,
    description: plugin.description,
    // `httpUrl` is streamable HTTP in Gemini CLI; `url` would mean SSE.
    mcpServers: { [serverName]: { httpUrl: server.url } },
    contextFileName: "skills/pay/SKILL.md",
  };
}

function registryServer({ plugin, server, listing }) {
  const description = "Discover priced APIs and pay per request (HTTP 402, x402, MPP) with stablecoins.";
  assertChars(description, REGISTRY_DESCRIPTION_CHARS_MAX, "registry description");
  return {
    $schema: REGISTRY_SCHEMA,
    name: REGISTRY_NAME,
    title: listing.displayName,
    description,
    version: plugin.version,
    websiteUrl: plugin.homepage,
    repository: { url: plugin.repository, source: "github" },
    remotes: [{ type: server.type, url: server.url }],
  };
}

function agentPluginFiles(files) {
  return files.map((relative) => [relative, fs.readFileSync(path.join(PLUGIN_DIR, relative))]);
}

// ChatGPT gets its own mcp.json, its own skill, and none of the other
// hosts' files.
function chatgptPackage(source, agentPlugin) {
  const skills = chatgptSkills();
  const files = [
    ...agentPlugin
      .filter(([relative]) => relative !== "mcp_config.json" && !relative.startsWith("skills/"))
      .map(([relative, content]) =>
        relative === "mcp.json" ? [relative, Buffer.from(json(chatgptMcp(source)))] : [relative, content]),
    ...skills,
  ];
  assert.ok(skills.length > 0, "the ChatGPT package needs a skill (OpenAI rule)");
  for (const [relative, content] of skills) {
    const text = content.toString("utf8");
    assertNoToolPreference(text, `pay-chatgpt ${relative}`);
    assertNamesOnlyChatgptTools(text, `pay-chatgpt ${relative}`);
  }
  for (const testCase of source.review.test_cases.positive) {
    for (const tool of testCase.tools_triggered.split(",").map((name) => name.trim())) {
      assert.ok(CHATGPT_TOOLS.has(tool), `test case "${testCase.description}" names ${tool}, which ChatGPT is not listed`);
    }
  }
  return files;
}

function chatgptSkills() {
  const root = path.join(PLUGIN_DIR, CHATGPT_SKILL_DIR_RELATIVE);
  return listFiles(root, "skills").map((relative) => [relative, fs.readFileSync(path.join(root, relative))]);
}

function assertNamesOnlyChatgptTools(text, label) {
  for (const tool of CHATGPT_UNLISTED_TOOLS) {
    assert.ok(!text.includes(`\`${tool}\``), `${label} names ${tool}, which ChatGPT is not listed`);
  }
}

function checkDerived(derived) {
  const stale = derived
    .filter(([relative, content]) => {
      const committed = readOptional(path.join(REPO_ROOT, relative));
      return committed === null || !committed.equals(Buffer.from(content));
    })
    .map(([relative]) => relative);
  if (stale.length > 0) {
    console.error(`stale derived files (run \`just connectors sync\`):\n  ${stale.join("\n  ")}`);
    process.exit(1);
  }
}

// ── Artifacts ───────────────────────────────────────────────────────────

function buildDist(source, outDir) {
  const { version } = source.plugin;
  const files = packageFiles();
  prepareOutDir(outDir);

  const agentPlugin = agentPluginFiles(files);
  const chatgpt = chatgptPackage(source, agentPlugin);
  const gemini = [
    ["gemini-extension.json", Buffer.from(json(geminiExtension(source)))],
    ...agentPlugin.filter(([relative]) => relative.startsWith("skills/")),
  ];
  const artifacts = [
    zip(path.join(outDir, `pay-agent-plugin-${version}.zip`), agentPlugin),
    zip(path.join(outDir, `pay-chatgpt-${version}.zip`), chatgpt),
    zip(path.join(outDir, `pay-gemini-extension-${version}.zip`), gemini),
    writeFile(path.join(outDir, "server.json"), json(registryServer(source))),
    writeFile(path.join(outDir, "SUBMISSIONS.md"), submissionSheet(source)),
  ];
  const sums = artifacts.map((file) => `${sha256(file)}  ${path.basename(file)}`).join("\n");
  writeFile(path.join(outDir, "SHA256SUMS"), `${sums}\n`);
  console.log(`built ${artifacts.length} artifacts for pay ${version} in ${outDir}`);
}

// Creates `outDir`, which must be missing or empty: dist never deletes
// anything, so a mistyped path (the repository, a home directory) loses
// nothing. Inside the plugin it would package its own output, so that is
// refused too.
function prepareOutDir(outDir) {
  const insidePlugin = path.relative(PLUGIN_DIR, outDir);
  if (insidePlugin === "" || !insidePlugin.startsWith("..")) {
    usage(`dist cannot write inside the plugin's source (${PLUGIN_DIR})`);
  }
  if (fs.existsSync(outDir)) {
    if (!fs.statSync(outDir).isDirectory()) usage(`dist output ${outDir} is not a directory`);
    if (fs.readdirSync(outDir).length > 0) usage(`dist output ${outDir} must be empty or not exist yet`);
  }
  fs.mkdirSync(outDir, { recursive: true });
}

// Lists the package's files, sorted, bounded in count and size.
function packageFiles() {
  const files = listFiles(PLUGIN_DIR, ...PACKAGE_ROOTS);
  const bytes = files.reduce((sum, f) => sum + fs.statSync(path.join(PLUGIN_DIR, f)).size, 0);
  assert.ok(bytes <= PACKAGE_BYTES_MAX, `package is ${bytes} bytes, max ${PACKAGE_BYTES_MAX}`);
  return files;
}

// The files under `roots`, relative to `base`, sorted; no symlinks and at
// most PACKAGE_FILES_MAX of them.
function listFiles(base, ...roots) {
  const files = [];
  const pending = [...roots];
  while (pending.length > 0) {
    assert.ok(files.length + pending.length <= PACKAGE_FILES_MAX, "package has too many files");
    const relative = pending.pop();
    const stat = fs.lstatSync(path.join(base, relative));
    assert.ok(!stat.isSymbolicLink(), `symlink in package: ${relative}`);
    if (stat.isDirectory()) {
      for (const entry of fs.readdirSync(path.join(base, relative))) {
        if (!entry.startsWith(".")) pending.push(`${relative}/${entry}`);
      }
    } else {
      files.push(relative);
    }
  }
  return files.sort();
}

// Writes entries at the archive root, with fixed timestamps and order.
function zip(target, entries) {
  assert.ok(entries.length > 0 && entries.length <= PACKAGE_FILES_MAX, "zip entry count");
  const staging = fs.mkdtempSync(path.join(os.tmpdir(), "pay-connector-"));
  try {
    const names = entries.map(([relative, content]) => {
      assert.ok(!relative.includes("..") && !path.isAbsolute(relative), `bad entry: ${relative}`);
      const file = path.join(staging, relative);
      writeFile(file, content);
      fs.utimesSync(file, ZIP_EPOCH, ZIP_EPOCH);
      return relative;
    }).sort();
    execFileSync("zip", ["-q", "-X", "-D", target, ...names], { cwd: staging, env: { ...process.env, TZ: "UTC" } });
  } finally {
    fs.rmSync(staging, { recursive: true, force: true });
  }
  return target;
}

// The copy every hand-filled portal asks for, from the same source.
function submissionSheet({ plugin, server, listing, review }) {
  const prompts = listing.defaultPrompt.map((p) => `- ${p}`).join("\n");
  const capabilities = listing.capabilities.map((c) => `- ${c}`).join("\n");
  const cases = review.test_cases.positive
    .map((c) => `- **${c.description}**: "${c.prompt}" → ${c.tools_triggered}. ${c.expected_behavior}`)
    .join("\n");
  return `# Pay ${plugin.version}: marketplace submission sheet

Generated by \`agent-plugins/build.mjs\` from \`agent-plugins/pay/plugin.json\`.
Edit that file, not this one. Where each field goes: docs/adr/0005-connector-distribution.md.

| Field | Value |
| --- | --- |
| Name | ${listing.displayName} |
| Server URL | ${server.url} |
| Transport | Streamable HTTP, OAuth 2.1 (dynamic client registration, PKCE S256) |
| One-liner | ${listing.shortDescription} |
| Developer | ${listing.developerName} |
| Category | ${listing.category} |
| Website | ${listing.websiteURL} |
| Support | ${listing.supportURL} |
| Privacy policy | ${listing.privacyPolicyURL} |
| Terms of service | ${listing.termsOfServiceURL} |
| Logo | assets/logo.png (512×512 PNG, in the agent-plugin ZIP) |

## Description

${listing.longDescription}

## Capabilities

${capabilities}

## Example prompts

${prompts}

## Reviewer test cases

${cases}

## Payments disclosure

${review.commerce_description}
`;
}

// ── Helpers ─────────────────────────────────────────────────────────────

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, "utf8"));
}

// A missing file reads as null so `check` reports it as stale.
function readOptional(file) {
  try {
    return fs.readFileSync(file);
  } catch (error) {
    if (error.code === "ENOENT") return null;
    throw error;
  }
}

function writeFile(file, content) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
  return file;
}

function json(value) {
  return `${JSON.stringify(value, null, 2)}\n`;
}

function sha256(file) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex");
}
