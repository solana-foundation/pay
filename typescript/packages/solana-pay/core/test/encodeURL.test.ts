import { address } from '@solana/kit';
import { describe, expect, it } from 'vitest';

import { encodeURL, EncodeURLError } from '../src/index.js';

describe('encodeURL', () => {
    describe('TransferRequestURL', () => {
        it('encodes a URL', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const amount = 0.000000001;
            const splToken = address('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v');
            const reference1 = address('9aE476sH92Vz7DMPyq5WLPkrKWivxeuTKEFKd2sZZcde');
            const reference2 = address('2jDmYQMRCBnXUQeFRvQABcU6hLcvjVTdG7AoHravxWJX');

            const reference = [reference1, reference2];
            const label = 'label';
            const message = 'message';
            const memo = 'memo';

            const url = encodeURL({ recipient, amount, splToken, reference, label, message, memo });

            expect(String(url)).toBe(
                `solana:${recipient}?amount=0.000000001&spl-token=${splToken}&reference=${reference1}&reference=${reference2}&label=${label}&message=${message}&memo=${memo}`,
            );
        });

        it('encodes a url with recipient', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');

            const url = encodeURL({ recipient });

            expect(String(url)).toBe(`solana:${recipient}`);
        });

        it('encodes a memo of 566 UTF-8 bytes and rejects 567', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const ok = 'a'.repeat(564) + 'é';
            const tooLong = 'a'.repeat(567);

            expect(String(encodeURL({ recipient, memo: ok }))).toContain(`memo=${encodeURIComponent(ok)}`);
            expect(() => encodeURL({ recipient, memo: tooLong })).toThrow('memo invalid');
            // 566 UTF-16 code units, 567 UTF-8 bytes — must not pass a character-count check
            expect(() => encodeURL({ recipient, memo: 'a'.repeat(565) + 'é' })).toThrow('memo invalid');
        });

        it('encodes a url with recipient and amount', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const amount = 1;

            const url = encodeURL({ recipient, amount });

            expect(String(url)).toBe(`solana:${recipient}?amount=1`);
        });

        it('encodes an amount without float noise', () => {
            const recipient = address('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');
            const splToken = address('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v');

            expect(String(encodeURL({ recipient, amount: 716844.32 }))).toBe(`solana:${recipient}?amount=716844.32`);
            expect(String(encodeURL({ recipient, amount: 19.99 * 7 }))).toBe(`solana:${recipient}?amount=139.93`);
            expect(String(encodeURL({ recipient, amount: 0.1 * 3 }))).toBe(`solana:${recipient}?amount=0.3`);
            expect(String(encodeURL({ recipient, amount: 100.1 - 100 }))).toBe(`solana:${recipient}?amount=0.1`);
            // Without the mint's decimals, noise can't be told from real digits, so a token amount is kept as given.
            expect(String(encodeURL({ recipient, amount: 0.1 * 3, splToken }))).toBe(
                `solana:${recipient}?amount=0.30000000000000004&spl-token=${splToken}`,
            );
        });

        it('encodes a large amount without scientific notation', () => {
            const recipient = address('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');

            expect(String(encodeURL({ recipient, amount: 1e18 }))).toBe(
                `solana:${recipient}?amount=1000000000000000000`,
            );
        });

        it.each([NaN, Infinity, -1, 1e20, 1e21])('throws on invalid amount %p', amount => {
            const recipient = address('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');
            const splToken = address('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v');

            expect(() => encodeURL({ recipient, amount })).toThrow(new EncodeURLError('amount invalid'));
            expect(() => encodeURL({ recipient, amount, splToken })).toThrow(new EncodeURLError('amount invalid'));
        });

        it.each([1.0000000001, 1e-10, 10 / 3])('throws on a SOL amount %p with more than 9 decimal places', amount => {
            const recipient = address('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');

            expect(() => encodeURL({ recipient, amount })).toThrow(EncodeURLError);
            expect(() => encodeURL({ recipient, amount })).toThrow('amount decimals invalid');
        });

        it('encodes a SOL amount with 9 decimal places', () => {
            const recipient = address('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');

            expect(String(encodeURL({ recipient, amount: 1.000000001 }))).toBe(
                `solana:${recipient}?amount=1.000000001`,
            );
        });

        it.each([
            [1.0000000001, '1.0000000001'],
            [1e-10, '0.0000000001'],
            [10 / 3, '3.3333333333333335'],
            // Within float tolerance of 9 decimals, yet real units of a mint with more decimals.
            [65536.1234567891, '65536.1234567891'],
            [65536.12345678912, '65536.12345678912'],
            [1.12345678901234, '1.12345678901234'],
        ])('encodes a token amount %p with more than 9 decimal places exactly', (amount, expected) => {
            const recipient = address('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');
            const splToken = address('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v');

            expect(String(encodeURL({ recipient, amount, splToken }))).toBe(
                `solana:${recipient}?amount=${expected}&spl-token=${splToken}`,
            );
        });

        it('encodes a url with recipient, amount and token', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const amount = 1.01;
            const splToken = address('EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v');

            const url = encodeURL({ recipient, amount, splToken });

            expect(String(url)).toBe(`solana:${recipient}?amount=1.01&spl-token=${splToken}`);
        });

        it('encodes a url with recipient, amount and references', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const amount = 100000.123456;
            const reference1 = address('9aE476sH92Vz7DMPyq5WLPkrKWivxeuTKEFKd2sZZcde');
            const reference = [reference1];

            const url = encodeURL({ recipient, amount, reference });

            expect(String(url)).toBe(`solana:${recipient}?amount=100000.123456&reference=${reference1}`);
        });

        it('encodes a url with recipient, amount and label', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const amount = 1.99;
            const label = 'label';

            const url = encodeURL({ recipient, amount, label });

            expect(String(url)).toBe(`solana:${recipient}?amount=1.99&label=${label}`);
        });

        it('encodes a url with recipient, amount and message', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const amount = 1;
            const message = 'message';

            const url = encodeURL({ recipient, amount, message });

            expect(String(url)).toBe(`solana:${recipient}?amount=1&message=${message}`);
        });

        it('encodes a url with recipient, amount and memo', () => {
            const recipient = address('FnHyam9w4NZoWR6mKN1CuGBritdsEWZQa4Z4oawLZGxa');
            const amount = 100;
            const memo = 'memo';

            const url = encodeURL({ recipient, amount, memo });

            expect(String(url)).toBe(`solana:${recipient}?amount=100&memo=${memo}`);
        });
    });

    describe('TransactionRequestURL', () => {
        it('encodes a URL', () => {
            const link = 'https://example.com';
            const label = 'label';
            const message = 'message';

            const url = encodeURL({ link: new URL(link), label, message });

            expect(String(url)).toBe(`solana:${link}?label=${label}&message=${message}`);
        });

        it('encodes a URL with query parameters', () => {
            const link = 'https://example.com?query=param';
            const label = 'label';
            const message = 'message';

            const url = encodeURL({ link: new URL(link), label, message });

            expect(String(url)).toBe(`solana:${encodeURIComponent(link)}?label=${label}&message=${message}`);
        });
    });
});
