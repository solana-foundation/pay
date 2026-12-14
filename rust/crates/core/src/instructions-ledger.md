- Ledger top-ups are set up here, ahead of the choice above: when the balance
  cannot cover the next paid call, call `topup` with `method: "ledger"` right
  away, for 5 USDC or the shortfall if larger, and send the user `target_url`
  with `mobile_wallet` or `onramp` as alternatives. Skip this if they rejected
  one in this conversation or one still awaits their approval. Nothing moves
  until they approve it on their Ledger.
