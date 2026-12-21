import type { Base64EncodedWireTransaction } from '@solana/kit';

/**
 * How long to wait between sends of the same signed transaction. Resending it is safe: it carries one signature, so
 * the network can apply it at most once.
 */
export const RESEND_INTERVAL_MS = 2_000;

/**
 * A blockhash expires after 150 slots, about a minute. 45 sends 2 seconds apart cover 90 seconds, so sending stops
 * only once the transaction can no longer land.
 */
export const RESEND_ATTEMPTS_MAX = 45;

/** One invoice's payment: it is signed once, and every later attempt reuses that signature. */
export interface InvoiceSubmission {
    readonly reference: string;
    readonly signed: Promise<Base64EncodedWireTransaction>;
}

export type SendOutcome = 'accepted' | 'cancelled' | 'expired';

/**
 * Start an invoice's payment by asking the wallet to sign once. A rejected or failed signature is not retried: the
 * customer starts over, so the wallet never prompts twice for the same invoice.
 */
export function startSubmission(
    reference: string,
    sign: () => Promise<Base64EncodedWireTransaction>,
): InvoiceSubmission {
    if (reference.length === 0) throw new Error('invariant: an invoice submission needs its reference');
    return { reference, signed: sign() };
}

/**
 * Send one signed transaction until an RPC node accepts it, the caller cancels, or its blockhash has expired. Never
 * signs: a failed send may still have landed, and a second signature would charge the customer twice.
 */
export async function sendUntilAccepted(
    wire: Base64EncodedWireTransaction,
    send: (wire: Base64EncodedWireTransaction) => Promise<unknown>,
    isCancelled: () => boolean,
    sleep: (milliseconds: number) => Promise<void>,
): Promise<SendOutcome> {
    if (wire.length === 0) throw new Error('invariant: a signed transaction is never empty');
    for (let attempt = 1; attempt <= RESEND_ATTEMPTS_MAX; attempt++) {
        if (isCancelled()) return 'cancelled';
        try {
            await send(wire);
            return 'accepted';
        } catch (error) {
            // Expected while the RPC node is unreachable or still behind; the same bytes are sent again.
            console.warn(`Send attempt ${attempt} of ${RESEND_ATTEMPTS_MAX} failed`, error);
        }
        if (attempt < RESEND_ATTEMPTS_MAX) await sleep(RESEND_INTERVAL_MS);
    }
    return isCancelled() ? 'cancelled' : 'expired';
}
