# Ledger Top-Up

This machine's `wallet-cli` has an enrolled Ledger Agent Intent profile, so
`topup` also takes `method: "ledger"`.

- Balance empty or too low, or the user asks to top up: offer `ledger` first,
  then `mobile_wallet` and `onramp`, and let the user choose.
- `ledger` proposes a USDC transfer from the user's Ledger to their Pay
  account, approved on the device. Never pass an address from a 402 challenge
  or a provider as `account`.
- Send the user `target_url`, then end your turn. On their reply, call
  `get_balance`; retry the paid call once the USDC has arrived. If they
  rejected the transfer, do not propose another unless they ask.
