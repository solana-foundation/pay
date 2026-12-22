import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import {
    RESEND_ATTEMPTS_MAX,
    RESEND_INTERVAL_MS,
    type SendHooks,
    sendUntilAccepted,
    type SignedPayment,
    startSubmission,
} from '../src/client/utils/paymentSubmission.ts';

type Wire = SignedPayment['wire'];
const PAYMENT: SignedPayment = { wire: 'AQID' as Wire, blockhash: '11111111111111111111111111111111' };

/**
 * A fake RPC node that fails the first `failures` sends, and a fake chain whose blockhash expires once `expiresAfter`
 * sends have failed. The clock records each wait and returns at once.
 */
function fakeNetwork({
    failures = 0,
    expiresAfter = Number.POSITIVE_INFINITY,
    cancelAfter = Number.POSITIVE_INFINITY,
}) {
    const sent: Wire[] = [];
    const waits: number[] = [];
    const expiryChecks: string[] = [];
    const hooks: SendHooks = {
        send: async wire => {
            sent.push(wire);
            if (sent.length <= failures) throw new Error('node unreachable');
        },
        isCancelled: () => sent.length >= cancelAfter,
        isExpired: async blockhash => {
            expiryChecks.push(blockhash);
            return sent.length >= expiresAfter;
        },
        sleep: async milliseconds => void waits.push(milliseconds),
    };
    return { sent, waits, expiryChecks, hooks };
}

describe('sendUntilAccepted', () => {
    it('sends once when the node accepts', async () => {
        const network = fakeNetwork({});
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'accepted');
        assert.deepEqual(network.sent, [PAYMENT.wire]);
        assert.deepEqual(network.waits, []);
        assert.deepEqual(network.expiryChecks, []);
    });

    it('resends the same bytes after a failed send, never new ones', async () => {
        const network = fakeNetwork({ failures: 3 });
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'accepted');
        assert.deepEqual(network.sent, [PAYMENT.wire, PAYMENT.wire, PAYMENT.wire, PAYMENT.wire]);
        assert.deepEqual(network.waits, [RESEND_INTERVAL_MS, RESEND_INTERVAL_MS, RESEND_INTERVAL_MS]);
        assert.deepEqual(network.expiryChecks, [PAYMENT.blockhash, PAYMENT.blockhash, PAYMENT.blockhash]);
    });

    it('keeps sending while the blockhash is valid, however long that is', async () => {
        const network = fakeNetwork({ failures: 100 });
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'accepted');
        assert.equal(network.sent.length, 101);
    });

    it('stops as soon as the blockhash has expired', async () => {
        const network = fakeNetwork({ failures: Number.POSITIVE_INFINITY, expiresAfter: 4 });
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'expired');
        assert.equal(network.sent.length, 4);
    });

    it('is accepted on the last allowed attempt', async () => {
        const network = fakeNetwork({ failures: RESEND_ATTEMPTS_MAX - 1 });
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'accepted');
        assert.equal(network.sent.length, RESEND_ATTEMPTS_MAX);
    });

    it('gives up after every allowed send when expiry cannot be confirmed', async () => {
        const network = fakeNetwork({ failures: Number.POSITIVE_INFINITY });
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'gave-up');
        assert.equal(network.sent.length, RESEND_ATTEMPTS_MAX);
        // No wait after the last attempt, and the cap outlasts a blockhash (about 60 seconds) several times over.
        assert.equal(network.waits.length, RESEND_ATTEMPTS_MAX - 1);
        assert.ok(network.waits.reduce((total, wait) => total + wait, 0) > 4 * 60_000);
    });

    it('stops without sending when cancelled first', async () => {
        const network = fakeNetwork({ cancelAfter: 0 });
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'cancelled');
        assert.deepEqual(network.sent, []);
    });

    it('stops resending once cancelled, as when the payment is found', async () => {
        const network = fakeNetwork({ failures: Number.POSITIVE_INFINITY, cancelAfter: 2 });
        assert.equal(await sendUntilAccepted(PAYMENT, network.hooks), 'cancelled');
        assert.equal(network.sent.length, 2);
    });

    it('refuses a transaction without bytes or a blockhash', async () => {
        const network = fakeNetwork({});
        await assert.rejects(sendUntilAccepted({ ...PAYMENT, wire: '' as Wire }, network.hooks), /invariant/);
        await assert.rejects(sendUntilAccepted({ ...PAYMENT, blockhash: '' }, network.hooks), /invariant/);
        assert.deepEqual(network.sent, []);
    });
});

describe('startSubmission', () => {
    it('asks the wallet to sign exactly once', async () => {
        let signatures = 0;
        const submission = startSubmission('reference', async () => {
            signatures += 1;
            return PAYMENT;
        });
        assert.equal(submission.reference, 'reference');
        // Every effect restart awaits the same promise.
        assert.equal(await submission.signed, PAYMENT);
        assert.equal(await submission.signed, PAYMENT);
        assert.equal(signatures, 1);
    });

    it('keeps a rejected signature rejected instead of prompting again', async () => {
        let signatures = 0;
        const submission = startSubmission('reference', async () => {
            signatures += 1;
            throw new Error('user rejected');
        });
        await assert.rejects(submission.signed, /user rejected/);
        await assert.rejects(submission.signed, /user rejected/);
        assert.equal(signatures, 1);
    });

    it('lets an invoice cancelled during preparation stop before the wallet opens', async () => {
        let walletPrompts = 0;
        let preparationDone: () => void = () => {};
        const preparation = new Promise<void>(resolve => {
            preparationDone = resolve;
        });
        const submission = startSubmission('reference', async isCancelled => {
            await preparation;
            if (isCancelled()) throw new Error('cancelled before signing');
            walletPrompts += 1;
            return PAYMENT;
        });
        submission.cancel();
        preparationDone();
        await assert.rejects(submission.signed, /cancelled before signing/);
        assert.equal(walletPrompts, 0);
    });

    it('signs an invoice that is not cancelled', async () => {
        const submission = startSubmission('reference', async isCancelled => {
            assert.equal(isCancelled(), false);
            return PAYMENT;
        });
        assert.equal(await submission.signed, PAYMENT);
    });

    it('refuses a submission without a reference', () => {
        assert.throws(() => startSubmission('', async () => PAYMENT), /invariant/);
    });
});
