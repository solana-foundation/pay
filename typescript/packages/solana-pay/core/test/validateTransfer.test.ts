import { type Address, address, type Signature } from '@solana/kit';
import { SYSTEM_PROGRAM_ADDRESS } from '@solana-program/system';
import { describe, expect, it, vi } from 'vitest';

import { COMPUTE_BUDGET_PROGRAM_ADDRESS, validateTransfer, ValidateTransferError } from '../src/index.js';

// Mock only findAssociatedTokenPda, keep real parsers/identifiers
vi.mock('@solana-program/token', async importOriginal => {
    const actual = await importOriginal<typeof import('@solana-program/token')>();
    return {
        ...actual,
        findAssociatedTokenPda: vi
            .fn()
            .mockResolvedValue(['GfC73miMwXBoRYDn7gvEZVbhM7n6SUHxJb4LdBz2Mfp6' as Address, 255]),
    };
});

const SIGNATURE = '5UfDuX7hXbDBZpHnSEFMwBN6JdANTF54fGVz9Kp1fZBNTmRmEiGP' as Signature;

const ADDRESSES = {
    sender: address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa'),
    recipient: address('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v'),
    reference: address('82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny'),
    senderATA: address('7dHbWXmci3dT1h5tC8S1ZLw6KcDk4chx6Y6bx4dM3f1h'),
    splToken: address('So11111111111111111111111111111111111111112'),
    recipientATA: address('GfC73miMwXBoRYDn7gvEZVbhM7n6SUHxJb4LdBz2Mfp6'),
};

/**
 * Pre-compiled base64 wire-format transactions.
 * Generated from real @solana/kit compiled transaction messages.
 *
 * Static account order for SOL transfers: [sender(0), recipient(1), systemProgram(2)]
 * Static account order for SPL transfers: [sender(0), senderATA(1), recipientATA(2), splToken(3), tokenProgram(4)]
 */
const TX = {
    /** SOL transfer: sender → recipient, 1 SOL. Accounts: [sender, recipient, system] */
    SOL_TRANSFER:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAED253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAgIAAQwCAAAAAMqaOwAAAAA=',
    /** SOL transfer + reference key. Accounts: [sender, recipient, system, reference] */
    SOL_TRANSFER_WITH_REF:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIE253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAaGfnzwpgxJvAvNES3A/u4ApvkfeqH7Qky9uxLnjnlDIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAECAwABAwwCAAAAAMqaOwAAAAA=',
    /** Memo v3("test") + SOL transfer. Accounts: [sender, recipient, system, memoV3Prog] */
    SOL_TRANSFER_WITH_MEMO:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIE253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABUpTWpkpIQZNJOhxYNo4fHw1td28kruB5B+oQEEFRI0AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIDAQAEdGVzdAICAAEMAgAAAADKmjsAAAAA',
    /** Memo v4("test") + SOL transfer. Accounts: [sender, recipient, system, memoV4Prog] */
    SOL_TRANSFER_WITH_MEMO_V4:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIE253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABUpTUihUzdEDzC5GMaP1F5Kscnzx5Qq8l4KKxZlPPMIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAIDAQAEdGVzdAICAAEMAgAAAADKmjsAAAAA',
    /** Memo program as transfer ix (wrong program). Accounts: [sender, recipient, memoProg] */
    WRONG_PROGRAM:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAED253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQVKU1qZKSEGTSTocWDaOHx8NbXdvJK7geQfqEBBBUSNAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAgIAAQwCAAAAAMqaOwAAAAA=',
    /** SPL TransferChecked (disc=12), 1 USDC. Accounts: [sender, senderATA, recipientATA, splToken, tokenProg] */
    SPL_TRANSFER_CHECKED:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIF253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuNicctxGUdrncy4pSly24NYezTDOv+u5FxoObmmc7sj0Oin7ibcocRFXdbqWkgitQB9+5rV3DjkEl8IvjO3CCBTBpuIV/6rgYT7aH9jRhjANdrEOdwa6ztVmKDwAAAAAAEG3fbh12Whk9nL4UbO63msHLSF7V9bN5E6jPWFfv8AqQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAQQEAQMCAAoMQEIPAAAAAAAG',
    /** SPL Transfer (disc=3), 1 token. Accounts: [sender, senderATA, recipientATA, tokenProg] */
    SPL_TRANSFER:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAEE253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuNicctxGUdrncy4pSly24NYezTDOv+u5FxoObmmc7sj0Oin7ibcocRFXdbqWkgitQB9+5rV3DjkEl8IvjO3CCBTBt324ddloZPZy+FGzut5rBy0he1fWzeROoz1hX7/AKkAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAEDAwECAAkDQEIPAAAAAAA=',
    /** SPL TransferChecked but with system program (wrong). */
    SPL_WRONG_PROGRAM:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIF253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuNicctxGUdrncy4pSly24NYezTDOv+u5FxoObmmc7sj0Oin7ibcocRFXdbqWkgitQB9+5rV3DjkEl8IvjO3CCBTAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAGm4hX/quBhPtof2NGGMA12sQ53BrrO1WYoPAAAAAAAQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAQMEAQQCAAoMQEIPAAAAAAAG',
    /** No instructions. Accounts: [sender] */
    EMPTY: 'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAAB253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuMAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=',
    /** SOL transfer followed by SetComputeUnitLimit + SetComputeUnitPrice, as Solflare appends. Accounts: [sender, recipient, system, computeBudget] */
    SOL_TRANSFER_TRAILING_COMPUTE_BUDGET:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIE253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwZGb+UhFzL/7K26csOb57yM5bvF9xJrLEObOkAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAMCAgABDAIAAAAAypo7AAAAAAMABQJADQMAAwAJAwEAAAAAAAAA',
    /** SetComputeUnitLimit + SetComputeUnitPrice before the SOL transfer. */
    SOL_TRANSFER_LEADING_COMPUTE_BUDGET:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIE253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwZGb+UhFzL/7K26csOb57yM5bvF9xJrLEObOkAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAMDAAUCQA0DAAMACQMBAAAAAAAAAAICAAEMAgAAAADKmjsAAAAA',
    /** Memo + SOL transfer + SetComputeUnitLimit + SetComputeUnitPrice. */
    SOL_TRANSFER_WITH_MEMO_TRAILING_COMPUTE_BUDGET:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAMF253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwZGb+UhFzL/7K26csOb57yM5bvF9xJrLEObOkAAAAAFSlNSKFTN0QPMLkYxo/UXkqxyfPHlCryXgorFmU88wgAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAQABHRlc3QCAgABDAIAAAAAypo7AAAAAAMABQJADQMAAwAJAwEAAAAAAAAA',
    /** Only SetComputeUnitLimit + SetComputeUnitPrice, no transfer. */
    ONLY_COMPUTE_BUDGET:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAEC253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuMDBkZv5SEXMv/srbpyw5vnvIzlu8X3EmssQ5s6QAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAgEABQJADQMAAQAJAwEAAAAAAAAA',
    /** SOL transfer, then a memo, then SetComputeUnitLimit. The memo is not a transfer. */
    SOL_TRANSFER_THEN_MEMO_THEN_COMPUTE_BUDGET:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAMF253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwZGb+UhFzL/7K26csOb57yM5bvF9xJrLEObOkAAAAAFSlNSKFTN0QPMLkYxo/UXkqxyfPHlCryXgorFmU88wgAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwICAAEMAgAAAADKmjsAAAAABAAEdGVzdAMABQJADQMA',
    /** SPL TransferChecked with a reference account, followed by SetComputeUnitLimit + SetComputeUnitPrice (the case in #552). Accounts: [sender, senderATA, recipientATA, splToken, reference, tokenProg, computeBudget] */
    SPL_TRANSFER_CHECKED_WITH_REFERENCE_TRAILING_COMPUTE_BUDGET:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAQH253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuNicctxGUdrncy4pSly24NYezTDOv+u5FxoObmmc7sj0Oin7ibcocRFXdbqWkgitQB9+5rV3DjkEl8IvjO3CCBTaGfnzwpgxJvAvNES3A/u4ApvkfeqH7Qky9uxLnjnlDIDBkZv5SEXMv/srbpyw5vnvIzlu8X3EmssQ5s6QAAAAAabiFf+q4GE+2h/Y0YYwDXaxDncGus7VZig8AAAAAABBt324ddloZPZy+FGzut5rBy0he1fWzeROoz1hX7/AKkAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAMGBQEFAgADCgxAQg8AAAAAAAYEAAUCQA0DAAQACQMBAAAAAAAAAA==',
    /** SOL transfer followed by a Lighthouse assertion instruction. */
    SOL_TRANSFER_TRAILING_LIGHTHOUSE:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAIE253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABN+teWL/sd2SXQqftebQDOYZW6i7OpH9B++YYMXpe7gAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAICAgABDAIAAAAAypo7AAAAAAMBAAUFAAECAw==',
    /** SOL transfer followed by a mix of Compute Budget and Lighthouse instructions. */
    SOL_TRANSFER_TRAILING_COMPUTE_BUDGET_AND_LIGHTHOUSE:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAMF253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwZGb+UhFzL/7K26csOb57yM5bvF9xJrLEObOkAAAAAE3615Yv+x3ZJdCp+15tAM5hlbqLs6kf0H75hgxel7uAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAICAAEMAgAAAADKmjsAAAAAAwAFAkANAwAEAQAFBQABAgMDAAkDAQAAAAAAAAA=',
    /** Version 1 message: SOL transfer followed by SetComputeUnitLimit + SetComputeUnitPrice. */
    SOL_TRANSFER_TRAILING_COMPUTE_BUDGET_V1:
        'gQEAAgAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAME253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwZGb+UhFzL/7K26csOb57yM5bvF9xJrLEObOkAAAAACAgwAAwAFAAMACQAAAQIAAAAAypo7AAAAAAJADQMAAwEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA==',
    /** Memo("test"), then SetComputeUnitLimit, then the SOL transfer. The memo does not immediately precede the transfer. */
    MEMO_THEN_COMPUTE_BUDGET_THEN_SOL_TRANSFER:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAMF253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwZGb+UhFzL/7K26csOb57yM5bvF9xJrLEObOkAAAAAFSlNSKFTN0QPMLkYxo/UXkqxyfPHlCryXgorFmU88wgAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAwQABHRlc3QDAAUCQA0DAAICAAEMAgAAAADKmjsAAAAA',
    /** Two SOL transfers (no memo). Accounts: [sender, recipient, system] */
    TWO_SOL_TRANSFERS:
        'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAED253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACAgIAAQwCAAAAAGXNHQAAAAACAgABDAIAAAAAypo7AAAAAA==',
};

function createMockRpc(response: any) {
    return {
        getTransaction(_sig: Signature, _opts?: any) {
            return {
                send: vi.fn().mockResolvedValue(response),
            };
        },
    } as any;
}

/** Build a base64-encoded RPC response for SOL transfers. */
function makeSOLResponse(opts: { base64Tx?: string; preBalance?: bigint; postBalance?: bigint; err?: unknown }) {
    return {
        meta: {
            err: opts.err ?? null,
            // Account order: [sender(0), recipient(1), systemProgram(2), ...]
            preBalances: [10_000_000_000n, opts.preBalance ?? 0n, 1n, 1n],
            postBalances: [9_000_000_000n, opts.postBalance ?? 1_000_000_000n, 1n, 1n],
        },
        transaction: [opts.base64Tx ?? TX.SOL_TRANSFER, 'base64'],
    };
}

/** Build a base64-encoded RPC response for SPL transfers. */
function makeSPLResponse(opts: { base64Tx?: string; preAmount?: string; postAmount?: string; decimals?: number }) {
    return {
        meta: {
            err: null,
            preBalances: [1n, 1n, 1n, 1n, 1n],
            postBalances: [1n, 1n, 1n, 1n, 1n],
            // Account order: [sender(0), senderATA(1), recipientATA(2), splToken(3), tokenProg(4)]
            preTokenBalances: [
                {
                    accountIndex: 2, // recipientATA
                    uiTokenAmount: { amount: opts.preAmount ?? '0', decimals: opts.decimals ?? 6 },
                },
            ],
            postTokenBalances: [
                {
                    accountIndex: 2, // recipientATA
                    uiTokenAmount: { amount: opts.postAmount ?? '1000000', decimals: opts.decimals ?? 6 },
                },
            ],
        },
        transaction: [opts.base64Tx ?? TX.SPL_TRANSFER_CHECKED, 'base64'],
    };
}

describe('ValidateTransferError', () => {
    it('should create error with correct name', () => {
        const err = new ValidateTransferError('test');
        expect(err.name).toBe('ValidateTransferError');
        expect(err).toBeInstanceOf(Error);
    });
});

describe('validateTransfer', () => {
    describe('input validation', () => {
        it('should throw "amount invalid" for negative amount', async () => {
            const rpc = createMockRpc(null);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: -1 }),
            ).rejects.toThrow('amount invalid');
        });

        it('should throw "amount invalid" for NaN amount', async () => {
            const rpc = createMockRpc(null);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: NaN }),
            ).rejects.toThrow('amount invalid');
        });

        it('should throw "amount invalid" for Infinity', async () => {
            const rpc = createMockRpc(null);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: Infinity }),
            ).rejects.toThrow('amount invalid');
        });

        it('should accept amount of 0', async () => {
            const response = makeSOLResponse({ postBalance: 0n, preBalance: 0n });
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 0,
            });
            expect(result).toBe(response);
        });
    });

    describe('SOL transfers', () => {
        it('should validate a valid SOL transfer', async () => {
            const response = makeSOLResponse({ postBalance: 1_000_000_000n });
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 1,
            });
            expect(result).toBe(response);
        });

        it('should throw "not found" when transaction is null', async () => {
            const rpc = createMockRpc(null);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 }),
            ).rejects.toThrow('not found');
        });

        it('should throw "missing meta" when meta is null', async () => {
            const rpc = createMockRpc({
                meta: null,
                transaction: [TX.SOL_TRANSFER, 'base64'],
            });
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 }),
            ).rejects.toThrow('missing meta');
        });

        it('should throw ValidateTransferError when transaction has an error', async () => {
            const response = makeSOLResponse({ err: { InstructionError: [0, 'Custom'] } });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 }),
            ).rejects.toThrow(ValidateTransferError);
        });

        it('should include the transaction error in the message', async () => {
            const response = makeSOLResponse({ err: { InstructionError: [0, { Custom: 6004 }] } });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 }),
            ).rejects.toThrow('{"InstructionError":[0,{"Custom":6004}]}');
        });

        it('should throw ValidateTransferError when the transaction error contains a bigint', async () => {
            const response = makeSOLResponse({ err: { InstructionError: [3, { Custom: 6004n }] } });
            const rpc = createMockRpc(response);
            const promise = validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 });
            await expect(promise).rejects.toThrow(ValidateTransferError);
            await expect(promise).rejects.toThrow('{"InstructionError":[3,{"Custom":"6004"}]}');
        });

        it('should throw "amount decimals invalid" for an amount finer than 1 lamport', async () => {
            const rpc = createMockRpc(makeSOLResponse({ postBalance: 0n }));
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 0.0000000001 }),
            ).rejects.toThrow('amount decimals invalid');
        });

        it('should validate a computed amount without float noise', async () => {
            const response = makeSOLResponse({ postBalance: 300_000_000n });
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 0.1 * 3 });
            expect(result).toBe(response);
        });

        it('should require every lamport of an amount with more than 15 significant digits', async () => {
            const amount = 1234567.123456781;
            const short = createMockRpc(makeSOLResponse({ postBalance: 1_234_567_123_456_780n }));
            await expect(
                validateTransfer(short, SIGNATURE, { recipient: ADDRESSES.recipient, amount }),
            ).rejects.toThrow('amount not transferred');

            const response = makeSOLResponse({ postBalance: 1_234_567_123_456_781n });
            const exact = createMockRpc(response);
            await expect(validateTransfer(exact, SIGNATURE, { recipient: ADDRESSES.recipient, amount })).resolves.toBe(
                response,
            );
        });

        it('should throw "amount not transferred" when insufficient amount', async () => {
            const response = makeSOLResponse({ postBalance: 100n });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 }),
            ).rejects.toThrow('amount not transferred');
        });

        it('should validate transfer with correct references', async () => {
            const response = makeSOLResponse({
                base64Tx: TX.SOL_TRANSFER_WITH_REF,
                postBalance: 1_000_000_000n,
            });
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 1,
                reference: ADDRESSES.reference,
            });
            expect(result).toBe(response);
        });

        it('should validate transfer with reference passed as array', async () => {
            const response = makeSOLResponse({
                base64Tx: TX.SOL_TRANSFER_WITH_REF,
                postBalance: 1_000_000_000n,
            });
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 1,
                reference: [ADDRESSES.reference],
            });
            expect(result).toBe(response);
        });

        it('should throw "invalid references" when reference count mismatch', async () => {
            // TX has no reference accounts but we expect one
            const response = makeSOLResponse({ postBalance: 1_000_000_000n });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    reference: ADDRESSES.reference,
                }),
            ).rejects.toThrow('invalid references');
        });

        it('should throw "invalid reference" when address does not match', async () => {
            // TX has reference key but we expect a different one
            const response = makeSOLResponse({
                base64Tx: TX.SOL_TRANSFER_WITH_REF,
                postBalance: 1_000_000_000n,
            });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    reference: ADDRESSES.sender, // wrong address
                }),
            ).rejects.toThrow('invalid reference 0');
        });

        it('should throw when the last instruction is not a system transfer', async () => {
            // WRONG_PROGRAM has memo program as the transfer instruction's program
            const response = makeSOLResponse({ base64Tx: TX.WRONG_PROGRAM, postBalance: 1_000_000_000n });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 }),
            ).rejects.toThrow(ValidateTransferError);
        });

        it('should throw "missing instruction" for empty transaction', async () => {
            const response = makeSOLResponse({ base64Tx: TX.EMPTY });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, { recipient: ADDRESSES.recipient, amount: 1 }),
            ).rejects.toThrow('missing instruction');
        });
    });

    describe('SPL transfers', () => {
        it('should validate a valid SPL TransferChecked', async () => {
            const response = makeSPLResponse({});
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 1,
                splToken: ADDRESSES.splToken,
            });
            expect(result).toBe(response);
        });

        it('should throw "invalid transfer" when the program is not a token program', async () => {
            const response = makeSPLResponse({ base64Tx: TX.SPL_WRONG_PROGRAM });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('invalid transfer');
        });

        it('should throw "amount decimals invalid" for an amount finer than the mint', async () => {
            const rpc = createMockRpc(makeSPLResponse({ postAmount: '1000000' }));
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1.0000001,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('amount decimals invalid');
        });

        it('should validate an amount at the mint precision', async () => {
            const response = makeSPLResponse({ postAmount: '1000001' });
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 1.000001,
                splToken: ADDRESSES.splToken,
            });
            expect(result).toBe(response);
        });

        it('should throw "amount decimals invalid" for a repeating decimal', async () => {
            const rpc = createMockRpc(makeSPLResponse({ postAmount: '3333334' }));
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 10 / 3,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('amount decimals invalid');
        });

        it('should require every base unit of a large amount for a 0-decimal mint', async () => {
            const fields = {
                recipient: ADDRESSES.recipient,
                amount: Number.MAX_SAFE_INTEGER,
                splToken: ADDRESSES.splToken,
            };
            const short = createMockRpc(makeSPLResponse({ postAmount: '9007199254740990', decimals: 0 }));
            await expect(validateTransfer(short, SIGNATURE, fields)).rejects.toThrow('amount not transferred');

            const response = makeSPLResponse({ postAmount: '9007199254740991', decimals: 0 });
            await expect(validateTransfer(createMockRpc(response), SIGNATURE, fields)).resolves.toBe(response);
        });

        it('should throw "amount not transferred" for insufficient SPL amount', async () => {
            const response = makeSPLResponse({ postAmount: '100' }); // only 100 base units
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1, // 1 token = 1_000_000 base units
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('amount not transferred');
        });

        it('should throw "invalid transfer" when destination ATA does not match', async () => {
            // Mock findAssociatedTokenPda to return a different ATA
            const { findAssociatedTokenPda } = await import('@solana-program/token');
            (findAssociatedTokenPda as ReturnType<typeof vi.fn>).mockResolvedValueOnce([
                ADDRESSES.sender as Address, // wrong ATA
                255,
            ]);
            const response = makeSPLResponse({});
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('invalid transfer');
        });

        it('should throw "invalid transfer" when mint does not match splToken', async () => {
            const response = makeSPLResponse({});
            const rpc = createMockRpc(response);
            // Pass a different splToken — the tx's mint account won't match
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.sender, // wrong mint
                }),
            ).rejects.toThrow('invalid transfer');
        });
    });

    describe.each([
        { instruction: 'Transfer', base64Tx: TX.SPL_TRANSFER },
        { instruction: 'TransferChecked', base64Tx: TX.SPL_TRANSFER_CHECKED },
    ])('SPL $instruction recipient balances', ({ base64Tx }) => {
        it('accepts a recipient token account created by the transaction', async () => {
            const response = makeSPLResponse({ base64Tx });
            // RPC records token balances, but this account did not exist before
            // the transaction. Its amount and decimals are in the post entry.
            response.meta.preTokenBalances = [];
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.splToken,
                }),
            ).resolves.toBe(response);
        });

        it('rejects an underpaid newly created recipient account', async () => {
            const response = makeSPLResponse({ base64Tx, postAmount: '999999' });
            response.meta.preTokenBalances = [];
            await expect(
                validateTransfer(createMockRpc(response), SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('amount not transferred');
        });

        it('keeps the existing recipient balance when calculating the increase', async () => {
            const response = makeSPLResponse({ base64Tx, preAmount: '1000000', postAmount: '1500000' });
            await expect(
                validateTransfer(createMockRpc(response), SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('amount not transferred');
        });

        it.each(['preTokenBalances', 'postTokenBalances'])('rejects missing %s metadata', async field => {
            const response = makeSPLResponse({ base64Tx });
            Reflect.deleteProperty(response.meta, field);
            await expect(
                validateTransfer(createMockRpc(response), SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('missing balance data');
        });

        it('rejects a missing recipient post-balance entry', async () => {
            const response = makeSPLResponse({ base64Tx });
            response.meta.postTokenBalances = [];
            await expect(
                validateTransfer(createMockRpc(response), SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    splToken: ADDRESSES.splToken,
                }),
            ).rejects.toThrow('missing balance data');
        });
    });

    describe('allowedTrailingPrograms', () => {
        /** Lighthouse, an account assertion program some wallets append instructions for. */
        const LIGHTHOUSE_PROGRAM_ADDRESS = address('L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95');
        const COMPUTE_BUDGET = [COMPUTE_BUDGET_PROGRAM_ADDRESS];
        const COMPUTE_BUDGET_AND_LIGHTHOUSE = [COMPUTE_BUDGET_PROGRAM_ADDRESS, LIGHTHOUSE_PROGRAM_ADDRESS];

        const validateSol = (
            base64Tx: string,
            allowedTrailingPrograms?: readonly Address[],
            extra: { memo?: string; postBalance?: bigint } = {},
        ) =>
            validateTransfer(
                createMockRpc(makeSOLResponse({ base64Tx, postBalance: extra.postBalance })),
                SIGNATURE,
                { recipient: ADDRESSES.recipient, amount: 1, memo: extra.memo },
                { allowedTrailingPrograms },
            );

        const validateSplWithReference = (reference: Address, allowedTrailingPrograms?: readonly Address[]) =>
            validateTransfer(
                createMockRpc(
                    makeSPLResponse({ base64Tx: TX.SPL_TRANSFER_CHECKED_WITH_REFERENCE_TRAILING_COMPUTE_BUDGET }),
                ),
                SIGNATURE,
                { recipient: ADDRESSES.recipient, amount: 1, splToken: ADDRESSES.splToken, reference },
                { allowedTrailingPrograms },
            );

        describe('by default', () => {
            it('rejects a SOL transfer followed by compute budget instructions', async () => {
                await expect(validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET)).rejects.toThrow(
                    'missing instruction accounts',
                );
            });

            it('rejects a SOL transfer followed by compute budget instructions when the list is empty', async () => {
                await expect(validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET, [])).rejects.toThrow(
                    'missing instruction accounts',
                );
            });

            it('rejects a version 1 transfer followed by compute budget instructions', async () => {
                await expect(validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET_V1)).rejects.toThrow(
                    'missing instruction accounts',
                );
            });

            it('rejects an SPL transfer followed by compute budget instructions', async () => {
                await expect(validateSplWithReference(ADDRESSES.reference)).rejects.toThrow(
                    'missing instruction accounts',
                );
            });

            it('rejects a SOL transfer followed by a lighthouse instruction', async () => {
                await expect(validateSol(TX.SOL_TRANSFER_TRAILING_LIGHTHOUSE)).rejects.toThrow('invalid transfer');
            });

            it('validates a transfer preceded by compute budget instructions', async () => {
                await expect(validateSol(TX.SOL_TRANSFER_LEADING_COMPUTE_BUDGET)).resolves.toBeDefined();
            });

            it('ignores an allowlist supplied in the transfer fields', async () => {
                const fields = {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    allowedTrailingPrograms: COMPUTE_BUDGET,
                };
                await expect(
                    validateTransfer(
                        createMockRpc(makeSOLResponse({ base64Tx: TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET })),
                        SIGNATURE,
                        fields,
                    ),
                ).rejects.toThrow('missing instruction accounts');
            });
        });

        describe('with allowed programs', () => {
            it('validates a SOL transfer followed by compute budget instructions', async () => {
                const response = makeSOLResponse({ base64Tx: TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET });
                const result = await validateTransfer(
                    createMockRpc(response),
                    SIGNATURE,
                    { recipient: ADDRESSES.recipient, amount: 1 },
                    { allowedTrailingPrograms: COMPUTE_BUDGET },
                );
                expect(result).toBe(response);
            });

            it('validates a memo and transfer followed by compute budget instructions', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_WITH_MEMO_TRAILING_COMPUTE_BUDGET, COMPUTE_BUDGET, { memo: 'test' }),
                ).resolves.toBeDefined();
            });

            it('validates a version 1 transfer followed by compute budget instructions', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET_V1, COMPUTE_BUDGET),
                ).resolves.toBeDefined();
            });

            it('validates an SPL TransferChecked with a reference followed by compute budget instructions', async () => {
                await expect(validateSplWithReference(ADDRESSES.reference, COMPUTE_BUDGET)).resolves.toBeDefined();
            });

            it('validates a SOL transfer followed by a lighthouse instruction', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_TRAILING_LIGHTHOUSE, [LIGHTHOUSE_PROGRAM_ADDRESS]),
                ).resolves.toBeDefined();
            });

            it('validates a SOL transfer followed by instructions of several allowed programs', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET_AND_LIGHTHOUSE, COMPUTE_BUDGET_AND_LIGHTHOUSE),
                ).resolves.toBeDefined();
            });

            it('validates a transfer with no trailing instructions', async () => {
                await expect(validateSol(TX.SOL_TRANSFER, COMPUTE_BUDGET_AND_LIGHTHOUSE)).resolves.toBeDefined();
            });

            it('rejects a trailing instruction of a program that is not allowed', async () => {
                await expect(validateSol(TX.SOL_TRANSFER_TRAILING_LIGHTHOUSE, COMPUTE_BUDGET)).rejects.toThrow(
                    'invalid transfer',
                );
            });

            it('rejects trailing instructions when only some of their programs are allowed', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET_AND_LIGHTHOUSE, COMPUTE_BUDGET),
                ).rejects.toThrow('invalid transfer');
            });

            it('skips only the contiguous run of allowed instructions at the end', async () => {
                // A valid transfer is followed by a memo and then a compute budget instruction. Only the compute
                // budget instruction is skipped, so the memo is taken as the transfer and rejected.
                await expect(
                    validateSol(TX.SOL_TRANSFER_THEN_MEMO_THEN_COMPUTE_BUDGET, COMPUTE_BUDGET),
                ).rejects.toThrow('missing instruction accounts');
            });

            it('rejects an allowed instruction between the memo and the transfer', async () => {
                await expect(
                    validateSol(TX.MEMO_THEN_COMPUTE_BUDGET_THEN_SOL_TRANSFER, COMPUTE_BUDGET, { memo: 'test' }),
                ).rejects.toThrow('invalid memo program');
            });

            it('still requires the memo', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET, COMPUTE_BUDGET, { memo: 'test' }),
                ).rejects.toThrow('missing memo instruction');
            });

            it('still checks the memo content', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_WITH_MEMO_TRAILING_COMPUTE_BUDGET, COMPUTE_BUDGET, { memo: 'other' }),
                ).rejects.toThrow('invalid memo');
            });

            it('still checks the reference', async () => {
                await expect(validateSplWithReference(ADDRESSES.sender, COMPUTE_BUDGET)).rejects.toThrow(
                    'invalid reference 0',
                );
            });

            it('still checks the amount', async () => {
                await expect(
                    validateSol(TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET, COMPUTE_BUDGET, { postBalance: 100n }),
                ).rejects.toThrow('amount not transferred');
                await expect(
                    validateSol(TX.SOL_TRANSFER_TRAILING_LIGHTHOUSE, [LIGHTHOUSE_PROGRAM_ADDRESS], {
                        postBalance: 100n,
                    }),
                ).rejects.toThrow('amount not transferred');
            });

            it('still checks the recipient', async () => {
                await expect(
                    validateTransfer(
                        createMockRpc(makeSOLResponse({ base64Tx: TX.SOL_TRANSFER_TRAILING_COMPUTE_BUDGET })),
                        SIGNATURE,
                        { recipient: ADDRESSES.sender, amount: 1 },
                        { allowedTrailingPrograms: COMPUTE_BUDGET },
                    ),
                ).rejects.toThrow('invalid transfer');
            });

            it('throws "missing instruction" when every instruction is skipped', async () => {
                await expect(validateSol(TX.ONLY_COMPUTE_BUDGET, COMPUTE_BUDGET)).rejects.toThrow(
                    /^missing instruction$/,
                );
                await expect(validateSol(TX.SOL_TRANSFER, [SYSTEM_PROGRAM_ADDRESS])).rejects.toThrow(
                    /^missing instruction$/,
                );
            });
        });
    });

    describe('memo validation', () => {
        it('should validate valid memo from the legacy v3 memo program', async () => {
            const response = {
                meta: {
                    err: null,
                    preBalances: [10_000_000_000n, 0n, 1n, 1n],
                    postBalances: [9_000_000_000n, 1_000_000_000n, 1n, 1n],
                },
                transaction: [TX.SOL_TRANSFER_WITH_MEMO, 'base64'],
            };
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 1,
                memo: 'test',
            });
            expect(result).toBe(response);
        });

        it('should validate valid memo from the v4 memo program', async () => {
            const response = {
                meta: {
                    err: null,
                    preBalances: [10_000_000_000n, 0n, 1n, 1n],
                    postBalances: [9_000_000_000n, 1_000_000_000n, 1n, 1n],
                },
                transaction: [TX.SOL_TRANSFER_WITH_MEMO_V4, 'base64'],
            };
            const rpc = createMockRpc(response);
            const result = await validateTransfer(rpc, SIGNATURE, {
                recipient: ADDRESSES.recipient,
                amount: 1,
                memo: 'test',
            });
            expect(result).toBe(response);
        });

        it('should throw "missing memo instruction" when memo expected but not present', async () => {
            // SOL_TRANSFER has only 1 instruction, so after popping transfer there's nothing left for memo
            const response = makeSOLResponse({ postBalance: 1_000_000_000n });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    memo: 'test',
                }),
            ).rejects.toThrow('missing memo instruction');
        });

        it('should throw "invalid memo" on wrong memo content', async () => {
            const response = {
                meta: {
                    err: null,
                    preBalances: [10_000_000_000n, 0n, 1n, 1n],
                    postBalances: [9_000_000_000n, 1_000_000_000n, 1n, 1n],
                },
                transaction: [TX.SOL_TRANSFER_WITH_MEMO, 'base64'],
            };
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    memo: 'wrong memo',
                }),
            ).rejects.toThrow('invalid memo');
        });

        it('should throw "invalid memo program" when second-to-last instruction is not memo program', async () => {
            // TWO_SOL_TRANSFERS has 2 system transfer ixs — second-to-last is system, not memo
            const response = makeSOLResponse({
                base64Tx: TX.TWO_SOL_TRANSFERS,
                postBalance: 1_000_000_000n,
            });
            const rpc = createMockRpc(response);
            await expect(
                validateTransfer(rpc, SIGNATURE, {
                    recipient: ADDRESSES.recipient,
                    amount: 1,
                    memo: 'test',
                }),
            ).rejects.toThrow('invalid memo program');
        });
    });
});
