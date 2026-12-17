- Ledger top-ups are set up here, ahead of the choice above: before a task's
  first paid call, price the whole task (catalog price × every call it needs,
  counting calls for input the user will send later) and call `get_balance()`.
  When the balance cannot cover that, or later the next paid call, call `topup`
  with `method: "ledger"` right away, for 5 USDC or the shortfall if larger,
  and send the user `target_url` with `mobile_wallet` or `onramp` as
  alternatives. Skip this if they rejected one in this conversation or one
  still awaits their approval. Nothing moves until they approve it on their
  Ledger.
