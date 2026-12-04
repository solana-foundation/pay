import { address } from '@solana/kit';

export { MEMO_PROGRAM_ADDRESS } from '@solana-program/memo';
export { TOKEN_2022_PROGRAM_ADDRESS } from '@solana-program/token-2022';

/** @internal */
export const SOLANA_PROTOCOL = 'solana:';

/** @internal */
export const HTTPS_PROTOCOL = 'https:';

/** @internal */
export const SOL_DECIMALS = 9;

/** @internal */
export const COMPUTE_BUDGET_PROGRAM_ADDRESS = address('ComputeBudget111111111111111111111111111111');

/** @internal Lighthouse, the account assertion program some wallets wrap transactions with. */
export const LIGHTHOUSE_PROGRAM_ADDRESS = address('L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95');
