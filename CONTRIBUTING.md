# Contributing

Pay is developed in public and we appreciate contributions.

## Before you start

- Search existing issues and pull requests before opening a new one.
- Open an issue, or comment on an existing one, and wait for a maintainer to label it `accepted` before you write code. Agreeing on the approach first keeps a finished change from being rejected on scope.
- Set up [commit signing](https://docs.github.com/en/authentication/managing-commit-signature-verification/about-commit-signature-verification). Every commit in a Solana Foundation repository must be verified.
- Do not include secrets, private keys, seed phrases, API keys, or RPC URLs that contain API keys in issues, pull requests, commits, logs, or screenshots.
- Report a security vulnerability privately, as [SECURITY.md](./SECURITY.md) describes, not in a public issue.

## Important: Branch Targeting

The `main` branch is the integration branch. All feature work and bug fixes should target `main`.

### Prerequisites

- [Just](https://github.com/casey/just) (command runner)
- Rust 1.91+
- Solana CLI 2.2+
- Node.js 20+ and pnpm (for SDK)

## Getting Started

Install all dependencies:

```shell
just install
```

## Rust CLI

```shell
just rs build              # Build release binary
just rs lint               # Clippy (warnings = errors)
just rs fmt                # Format check
just rs test               # Run all tests
just rs unit-test          # Unit tests only
just rs integration-test   # Integration tests only
just rs run -- --help      # Run the CLI
```

## TypeScript SDK

```shell
just ts install            # Install pnpm dependencies
just ts build              # Build the core package
just ts lint               # Check lint + formatting
just ts fmt                # Auto-fix formatting + lint
just ts typecheck          # Typecheck
just ts test-types         # Type-check built dist as CJS and ESM consumers
just ts test               # Run tests
just ts test-watch         # Run tests in watch mode
```

## Correctness by construction

Payment code fails open in subtle ways: a check at one call site gets skipped by a sibling path, a second replica, a later refactor, or another SDK. Fix the class, not the instance:

- **Make invalid states unrepresentable.** Validate once at the boundary into a newtype with a private constructor (parse, don't validate). Prefer enums to bool/`Option` flags. No `Default` for security-relevant config.
- **Make required steps unskippable.** If B must follow check A, have A return a value (guard, token, proof) that B takes as an argument: a lock guard to write a journal, a reservation token to commit, a "not landed" proof to replace a transaction.
- **Put atomicity in the contract.** Check-and-reserve belongs inside one storage operation, not in callers. Every implementation of a storage trait runs the same shared test suite.
- **Cover every exit path.** Metering, settlement and cleanup that must happen run from a guard/`Drop` or a spawned task that a cancelled request cannot drop.
- **Enforce, don't document.** Prefer a compile error, then a test that fails in default CI, then a comment.
- **Pin behaviour across crates.** When pay relies on a pay-kit invariant, add a test on the pay side too, so a pay-kit bump that weakens it fails here.

## Making a change

- Keep each pull request to one problem.
- Run `just ci` (full lint, typecheck, test, build for both Rust and TypeScript).
- Behavioural fixes ship with a regression test that fails before the change, plus a positive control.
- Update the documentation when the change affects users.
- Explain any new dependency.

## Pull requests

Fill in every section of the pull request template. The title must follow [Conventional Commits](https://www.conventionalcommits.org/), because a squash merge makes it the commit message on `main`.

The `PR hygiene` workflow checks every pull request that a bot didn't open:

| Check | What it requires | If it fails | Applies to |
| --- | --- | --- | --- |
| Accepted issue linked | The description says `Fixes #<issue>` for an open issue labeled `accepted` | Labels the pull request `needs-issue` and closes it | Authors without write access |
| Commits signed | Every commit is verified | Requests changes until every commit is verified | Everyone |
| Pull request size | At most 1,000 added lines, not counting lockfiles | Closes the pull request | Authors without write access |
| Restricted files unchanged | No changes to files under `.github/` | Closes the pull request | Authors without write access |
| Account age | A GitHub account at least 30 days old | Closes the pull request | Authors without write access |

Typos, broken links, and comment-only fixes don't need an issue. Write `Linked issue: trivial` in the description instead.

Tests count toward the size limit. Split a larger change into pull requests that can each be reviewed on their own, and describe the split in the issue. If a change can't be split, or needs to modify a file under `.github/`, explain why in a comment on the closed pull request. A maintainer can reopen it.

### If your pull request was closed for a missing issue

1. Get the issue labeled `accepted`.
2. Edit the pull request description to add `Fixes #<issue>`. If the line is already there, make any edit to the description, because labeling the issue doesn't re-run the check.

The check then removes the label and reopens the pull request. If the pull request was also closed for its size or for changing restricted files, a maintainer has to reopen it. Don't force-push while the pull request is closed, even to sign commits: GitHub can't reopen a pull request whose branch was force-pushed after it closed.

## AI use

You may use AI tools, but you are responsible for the result. Review the generated code, understand how it behaves, and run the same checks as for any other contribution. You must be able to explain every line of your diff without an LLM.

Before you open the pull request, look for these common problems in generated code:

- Comments that describe the previous behavior or the history of the change. Put that context in the pull request description.
- Comments that narrate what the code does. Explain why, and only where it isn't obvious.
- Refactoring that is unrelated to the change.
- Tests that restate the implementation or would still pass if the change were reverted.

When a maintainer asks a question or suggests a change, answer in your own words instead of pasting a model's response.

## License

By contributing, you agree that your contributions are licensed under the project's [LICENSE](./LICENSE).
