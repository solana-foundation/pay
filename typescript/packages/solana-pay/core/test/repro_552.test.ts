import { type Address, address, type Signature } from '@solana/kit';
import { describe, expect, it, vi } from 'vitest';
import { validateTransfer } from '../src/index.js';

const SIGNATURE = '5UfDuX7hXbDBZpHnSEFMwBN6JdANTF54fGVz9Kp1fZBNTmRmEiGP' as Signature;
const RECIPIENT = address('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v');

vi.mock('@solana/kit', async importOriginal => {
    const actual = await importOriginal<typeof import('@solana/kit')>();
    return {
        ...actual,
        decodeTransactionFromRpcResponse: vi.fn().mockReturnValue({
            compiledMessage: { version: 'legacy', addressTableLookups: [] },
            loadedAddresses: { writable: [], readonly: [] },
        }),
        getInstructionsFromCompiledTransactionMessage: vi.fn().mockReturnValue([
            {
                programAddress: '11111111111111111111111111111111' as Address, // System Program
                accounts: [
                    { address: 'FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa' as Address },
                    { address: 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v' as Address },
                ],
                data: new Uint8Array([2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), // Transfer 0
            },
            {
                programAddress: 'ComputeBudget111111111111111111111111111111' as Address,
                accounts: [],
                data: new Uint8Array([]),
            },
        ]),
        getAccountMetasFromCompiledTransactionMessage: vi
            .fn()
            .mockReturnValue([
                { address: 'FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa' as Address },
                { address: 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v' as Address },
                { address: '11111111111111111111111111111111' as Address },
            ]),
    };
});

function createMockRpc(response: any) {
    return {
        getTransaction(_sig: Signature, _opts?: any) {
            return {
                send: vi.fn().mockResolvedValue(response),
            };
        },
    } as any;
}

describe('Issue #552 reproduction', () => {
    it('should validate transfer when Compute Budget is the last instruction', async () => {
        const response = {
            meta: {
                err: null,
                preBalances: [100n, 0n, 1n],
                postBalances: [100n, 0n, 1n],
            },
            transaction: [
                'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAED253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAgIAAQwCAAAAAMqaOwAAAAA=',
                'base64',
            ],
        };
        const rpc = createMockRpc(response);

        await expect(
            validateTransfer(rpc, SIGNATURE, {
                recipient: RECIPIENT,
                amount: 0,
            }),
        ).resolves.toBeDefined();
    });

    it('should validate transfer and memo when Compute Budget is appended', async () => {
        const { getInstructionsFromCompiledTransactionMessage } = await import('@solana/kit');
        (getInstructionsFromCompiledTransactionMessage as any).mockReturnValue([
            {
                programAddress: 'MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr' as Address, // Memo v3
                accounts: [],
                data: new TextEncoder().encode('test'),
            },
            {
                programAddress: '11111111111111111111111111111111' as Address, // System Program
                accounts: [
                    { address: 'FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa' as Address },
                    { address: 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v' as Address },
                ],
                data: new Uint8Array([2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), // Transfer 0
            },
            {
                programAddress: 'ComputeBudget111111111111111111111111111111' as Address,
                accounts: [],
                data: new Uint8Array([]),
            },
        ]);

        const response = {
            meta: {
                err: null,
                preBalances: [100n, 0n, 1n],
                postBalances: [100n, 0n, 1n],
            },
            transaction: [
                'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAED253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAgIAAQwCAAAAAMqaOwAAAAA=',
                'base64',
            ],
        };
        const rpc = createMockRpc(response);

        await expect(
            validateTransfer(rpc, SIGNATURE, {
                recipient: RECIPIENT,
                amount: 0,
                memo: 'test',
            }),
        ).resolves.toBeDefined();
    });

    it('should throw when an unrelated instruction is appended', async () => {
        const { getInstructionsFromCompiledTransactionMessage } = await import('@solana/kit');
        (getInstructionsFromCompiledTransactionMessage as any).mockReturnValue([
            {
                programAddress: '11111111111111111111111111111111' as Address, // System Program
                accounts: [
                    { address: 'FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa' as Address },
                    { address: 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v' as Address },
                ],
                data: new Uint8Array([2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), // Transfer 0
            },
            {
                programAddress: 'MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr' as Address, // Memo v3 (unrelated trailing)
                accounts: [],
                data: new Uint8Array([]),
            },
        ]);

        const response = {
            meta: {
                err: null,
                preBalances: [100n, 0n, 1n],
                postBalances: [100n, 0n, 1n],
            },
            transaction: [
                'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAED253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAgIAAQwCAAAAAMqaOwAAAAA=',
                'base64',
            ],
        };
        const rpc = createMockRpc(response);

        await expect(
            validateTransfer(rpc, SIGNATURE, {
                recipient: RECIPIENT,
                amount: 0,
            }),
        ).rejects.toThrow('invalid transfer');
    });

    it('should throw when an unrelated instruction follows a skippable one', async () => {
        const { getInstructionsFromCompiledTransactionMessage } = await import('@solana/kit');
        (getInstructionsFromCompiledTransactionMessage as any).mockReturnValue([
            {
                programAddress: '11111111111111111111111111111111' as Address, // System Program
                accounts: [
                    { address: 'FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa' as Address },
                    { address: 'EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v' as Address },
                ],
                data: new Uint8Array([2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), // Transfer 0
            },
            {
                programAddress: 'ComputeBudget111111111111111111111111111111' as Address,
                accounts: [],
                data: new Uint8Array([]),
            },
            {
                programAddress: 'MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr' as Address, // Memo v3 (unrelated trailing)
                accounts: [],
                data: new TextEncoder().encode('test'),
            },
        ]);

        const response = {
            meta: {
                err: null,
                preBalances: [100n, 0n, 1n],
                postBalances: [100n, 0n, 1n],
            },
            transaction: [
                'AQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAAED253ynD68LT6pZYKXCxW2ZdXbKibEiRnYD8UPXLZkNuPG+nrzvtutOj1l82qryXQxsbvkwtL24OR8pgIDRS9dYQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABAgIAAQwCAAAAAMqaOwAAAAA=',
                'base64',
            ],
        };
        const rpc = createMockRpc(response);

        await expect(
            validateTransfer(rpc, SIGNATURE, {
                recipient: RECIPIENT,
                amount: 0,
            }),
        ).rejects.toThrow('invalid transfer');
    });
});
