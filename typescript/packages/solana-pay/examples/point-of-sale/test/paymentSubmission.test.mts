import assert from 'node:assert/strict';
import { describe, it } from 'node:test';

import {
    RESEND_ATTEMPTS_MAX,
    RESEND_INTERVAL_MS,
    sendUntilAccepted,
    startSubmission,
} from '../src/client/utils/paymentSubmission.ts';

type Wire = Parameters<typeof sendUntilAccepted>[0];
const WIRE = 'AQID' as Wire;

/** A fake clock: records each wait and returns at once. */
function fakeSleep() {
    const waits: number[] = [];
    return { waits, sleep: async (milliseconds: number) => void waits.push(milliseconds) };
}

/** A fake RPC node that fails the first `failures` sends and records every send. */
function fakeNode(failures: number) {
    const sent: Wire[] = [];
    return {
        sent,
        send: async (wire: Wire) => {
            sent.push(wire);
            if (sent.length <= failures) throw new Error('node unreachable');
        },
    };
}

describe('sendUntilAccepted', () => {
    it('sends once when the node accepts', async () => {
        const node = fakeNode(0);
        const clock = fakeSleep();
        assert.equal(await sendUntilAccepted(WIRE, node.send, () => false, clock.sleep), 'accepted');
        assert.deepEqual(node.sent, [WIRE]);
        assert.deepEqual(clock.waits, []);
    });

    it('resends the same bytes after a failed send, never new ones', async () => {
        const node = fakeNode(3);
        const clock = fakeSleep();
        assert.equal(await sendUntilAccepted(WIRE, node.send, () => false, clock.sleep), 'accepted');
        assert.deepEqual(node.sent, [WIRE, WIRE, WIRE, WIRE]);
        assert.deepEqual(clock.waits, [RESEND_INTERVAL_MS, RESEND_INTERVAL_MS, RESEND_INTERVAL_MS]);
    });

    it('is accepted on the last allowed attempt', async () => {
        const node = fakeNode(RESEND_ATTEMPTS_MAX - 1);
        const clock = fakeSleep();
        assert.equal(await sendUntilAccepted(WIRE, node.send, () => false, clock.sleep), 'accepted');
        assert.equal(node.sent.length, RESEND_ATTEMPTS_MAX);
    });

    it('stops once the blockhash has expired', async () => {
        const node = fakeNode(Number.POSITIVE_INFINITY);
        const clock = fakeSleep();
        assert.equal(await sendUntilAccepted(WIRE, node.send, () => false, clock.sleep), 'expired');
        assert.equal(node.sent.length, RESEND_ATTEMPTS_MAX);
        // No wait after the last attempt, and the attempts outlast a blockhash (about 60 seconds).
        assert.equal(clock.waits.length, RESEND_ATTEMPTS_MAX - 1);
        assert.ok(clock.waits.reduce((total, wait) => total + wait, 0) > 60_000);
    });

    it('stops without sending when cancelled first', async () => {
        const node = fakeNode(0);
        const clock = fakeSleep();
        assert.equal(await sendUntilAccepted(WIRE, node.send, () => true, clock.sleep), 'cancelled');
        assert.deepEqual(node.sent, []);
    });

    it('stops resending once cancelled, as when the payment is found', async () => {
        const node = fakeNode(Number.POSITIVE_INFINITY);
        const clock = fakeSleep();
        const isCancelled = () => node.sent.length >= 2;
        assert.equal(await sendUntilAccepted(WIRE, node.send, isCancelled, clock.sleep), 'cancelled');
        assert.equal(node.sent.length, 2);
    });

    it('refuses an empty transaction', async () => {
        const node = fakeNode(0);
        await assert.rejects(
            sendUntilAccepted('' as Wire, node.send, () => false, fakeSleep().sleep),
            /invariant/,
        );
        assert.deepEqual(node.sent, []);
    });
});

describe('startSubmission', () => {
    it('asks the wallet to sign exactly once', async () => {
        let signatures = 0;
        const submission = startSubmission('reference', async () => {
            signatures += 1;
            return WIRE;
        });
        assert.equal(submission.reference, 'reference');
        // Every effect restart awaits the same promise.
        assert.equal(await submission.signed, WIRE);
        assert.equal(await submission.signed, WIRE);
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

    it('refuses a submission without a reference', () => {
        assert.throws(() => startSubmission('', async () => WIRE), /invariant/);
    });
});
