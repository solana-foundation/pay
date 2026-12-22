import type { Base64EncodedWireTransaction } from '@solana/kit';

/**
 * How long to wait between sends of the same signed transaction. Resending it is safe: it carries one signature, so
 * the network can apply it at most once.
 */
export const RESEND_INTERVAL_MS = 2_000;

/**
 * Sending normally stops when the blockhash expires, after 150 blocks or about a minute. This cap, 5 minutes of sends,
 * only ends sending when expiry cannot be confirmed, such as while the RPC node stays unreachable.
 */
export const RESEND_ATTEMPTS_MAX = 150;

/** An invoice's one signed transaction and the blockhash that bounds its lifetime. */
export interface SignedPayment {
    readonly wire: Base64EncodedWireTransaction;
    readonly blockhash: string;
}

/** One invoice's payment: it is signed once, and every later attempt reuses that signature. */
export interface InvoiceSubmission {
    readonly reference: string;
    readonly signed: Promise<SignedPayment>;
    /** Abandon the invoice: a signature not yet requested never will be. */
    cancel(): void;
}

/** Thrown by a signer that finds its invoice abandoned before it opens the wallet. */
export class InvoiceCancelledError extends Error {
    name = 'InvoiceCancelledError';
}

/** `expired`: the transaction can no longer land. `gave-up`: its fate is unknown after every allowed send. */
export type SendOutcome = 'accepted' | 'cancelled' | 'expired' | 'gave-up';

export interface SendHooks {
    send: (wire: Base64EncodedWireTransaction) => Promise<unknown>;
    isCancelled: () => boolean;
    /** Whether the blockhash can no longer land a transaction. `false` when that cannot be determined. */
    isExpired: (blockhash: string) => Promise<boolean>;
    sleep: (milliseconds: number) => Promise<void>;
}

/**
 * Start an invoice's payment by asking the wallet to sign once. A rejected or failed signature is not retried: the
 * customer starts over, so the wallet never prompts twice for the same invoice. `sign` checks `isCancelled` right
 * before it opens the wallet, so an invoice abandoned while its transaction is prepared never prompts.
 */
export function startSubmission(
    reference: string,
    sign: (isCancelled: () => boolean) => Promise<SignedPayment>,
): InvoiceSubmission {
    if (reference.length === 0) throw new Error('invariant: an invoice submission needs its reference');
    let isCancelled = false;
    return {
        reference,
        signed: sign(() => isCancelled),
        cancel: () => {
            isCancelled = true;
        },
    };
}

/**
 * Send one signed transaction until an RPC node accepts it, the caller cancels, or its blockhash expires. Never signs:
 * a failed send may still have landed, and a second signature would charge the customer twice.
 */
export async function sendUntilAccepted(payment: SignedPayment, hooks: SendHooks): Promise<SendOutcome> {
    if (payment.wire.length === 0) throw new Error('invariant: a signed transaction is never empty');
    if (payment.blockhash.length === 0) throw new Error('invariant: a signed transaction names its blockhash');
    for (let attempt = 1; attempt <= RESEND_ATTEMPTS_MAX; attempt++) {
        if (hooks.isCancelled()) return 'cancelled';
        try {
            await hooks.send(payment.wire);
            return 'accepted';
        } catch (error) {
            // Expected while the RPC node is unreachable or still behind; the same bytes are sent again.
            console.warn(`Send attempt ${attempt} of ${RESEND_ATTEMPTS_MAX} failed`, error);
        }
        if (await hooks.isExpired(payment.blockhash)) return 'expired';
        if (attempt < RESEND_ATTEMPTS_MAX) await hooks.sleep(RESEND_INTERVAL_MS);
    }
    return hooks.isCancelled() ? 'cancelled' : 'gave-up';
}
