import { address } from '@solana/kit';
import { describe, expect, it } from 'vitest';

import type { TransferRequestURL } from '../src/index.js';
import { encodeURL, parseURL } from '../src/index.js';
import { AmountError, amountErrorMessage, amountToBaseUnits, DecimalAmount } from '../src/utils/amount.js';

describe('DecimalAmount', () => {
    describe('fromNumber', () => {
        it('formats whole and fractional amounts', () => {
            expect(DecimalAmount.fromNumber(0).toString()).toBe('0');
            expect(DecimalAmount.fromNumber(1).toString()).toBe('1');
            expect(DecimalAmount.fromNumber(100).toString()).toBe('100');
            expect(DecimalAmount.fromNumber(1.5).toString()).toBe('1.5');
            expect(DecimalAmount.fromNumber(0.01).toString()).toBe('0.01');
            expect(DecimalAmount.fromNumber(716844.32).toString()).toBe('716844.32');
        });

        it('keeps the exact decimal of a computed amount', () => {
            expect(DecimalAmount.fromNumber(0.1 * 3).toString()).toBe('0.30000000000000004');
            expect(DecimalAmount.fromNumber(0.1 * 3).scale).toBe(17);
            expect(DecimalAmount.fromNumber(100.1 - 100).toString()).toBe('0.09999999999999432');
        });

        it('keeps every digit of an exact float', () => {
            expect(DecimalAmount.fromNumber(Number.MAX_SAFE_INTEGER).toString()).toBe('9007199254740991');
            expect(DecimalAmount.fromNumber(1234567.123456781).toString()).toBe('1234567.123456781');
            expect(DecimalAmount.fromNumber(1.1234567894).scale).toBe(10);
            expect(DecimalAmount.fromNumber(999_999.999999999).toString()).toBe('999999.999999999');
        });

        it('formats small amounts without scientific notation', () => {
            expect(DecimalAmount.fromNumber(1e-9).toString()).toBe('0.000000001');
            expect(DecimalAmount.fromNumber(1.5e-8).toString()).toBe('0.000000015');
            expect(DecimalAmount.fromNumber(1e-10).toString()).toBe('0.0000000001');
            expect(DecimalAmount.fromNumber(1e-10).scale).toBe(10);
        });

        it('formats large amounts without scientific notation', () => {
            expect(DecimalAmount.fromNumber(1e18).toString()).toBe('1000000000000000000');
        });

        it.each([NaN, Infinity, -Infinity, -1, -0.000000001])('rejects %p', n => {
            expect(() => DecimalAmount.fromNumber(n)).toThrow(expect.objectContaining({ reason: 'invalid' }));
        });

        it.each([1e20, 1e21, Number.MAX_VALUE])('rejects %p above u64 max', n => {
            expect(() => DecimalAmount.fromNumber(n)).toThrow(
                expect.objectContaining({ message: 'Amount exceeds u64', reason: 'invalid' }),
            );
        });
    });

    describe('fromNumberAt', () => {
        it.each([
            [0.1 * 3, 9, '0.3'],
            [0.1 + 0.2, 9, '0.3'],
            [19.99 * 7, 2, '139.93'],
            [100.1 - 100, 6, '0.1'],
            [39.97000000000007, 6, '39.97'],
            [19.99 * 1.0825, 6, '21.639175'],
        ])('removes float noise from %p at %p decimals', (n, decimals, expected) => {
            expect(DecimalAmount.fromNumberAt(n, decimals).toString()).toBe(expected);
        });

        it('removes noise accumulated across many additions', () => {
            let total = 0;
            for (let i = 0; i < 1000; i++) total += 0.04;
            expect(total).not.toBe(40);
            expect(DecimalAmount.fromNumberAt(total, 6).toString()).toBe('40');
        });

        it.each([
            [Number.MAX_SAFE_INTEGER, 0, '9007199254740991'],
            [1234567.123456781, 9, '1234567.123456781'],
            [1e18, 0, '1000000000000000000'],
            [1e-9, 9, '0.000000001'],
            [0, 9, '0'],
        ])('keeps the exact amount %p at %p decimals', (n, decimals, expected) => {
            expect(DecimalAmount.fromNumberAt(n, decimals).toString()).toBe(expected);
        });

        it.each([
            [10 / 3, 6],
            [25 / 150, 9],
            [1e-10, 9],
            [1.0000000004, 9],
            [1.00000001, 6],
            [0.5, 0],
        ])('throws instead of rounding real precision of %p at %p decimals', (n, decimals) => {
            expect(() => DecimalAmount.fromNumberAt(n, decimals)).toThrow(
                expect.objectContaining({ reason: 'decimals' }),
            );
        });

        it.each([
            [100000.1234567894, 9, '100000.123456789'],
            [100000000.0000004, 6, '100000000'],
            [1000000000000000.5, 0, '1000000000000001'],
        ])(
            'rounds %p to the nearest base unit at %p decimals, where a number cannot resolve a base unit',
            (n, decimals, expected) => {
                expect(DecimalAmount.fromNumberAt(n, decimals).toString()).toBe(expected);
            },
        );

        it.each([
            [10000.1234567894, 9],
            [10000000.0000004, 6],
            [123456789012.5, 0],
        ])('throws on the same excess precision of the smaller amount %p at %p decimals', (n, decimals) => {
            expect(() => DecimalAmount.fromNumberAt(n, decimals)).toThrow(
                expect.objectContaining({ reason: 'decimals' }),
            );
        });

        it('throws on a positive amount that would round to zero', () => {
            expect(() => DecimalAmount.fromNumberAt(1e-13, 9)).toThrow(expect.objectContaining({ reason: 'decimals' }));
        });

        it.each([NaN, -1, 1e20])('rejects %p', n => {
            expect(() => DecimalAmount.fromNumberAt(n, 9)).toThrow(expect.objectContaining({ reason: 'invalid' }));
        });
    });

    describe('fromString', () => {
        it('parses spec amounts exactly', () => {
            expect(DecimalAmount.fromString('0').toString()).toBe('0');
            expect(DecimalAmount.fromString('1').toString()).toBe('1');
            expect(DecimalAmount.fromString('1.01').toString()).toBe('1.01');
            expect(DecimalAmount.fromString('0.000000001').toString()).toBe('0.000000001');
            expect(DecimalAmount.fromString('716844.32').toNumber()).toBe(716844.32);
        });

        it('keeps trailing zeros in the scale', () => {
            const amount = DecimalAmount.fromString('1.50');
            expect(amount.scale).toBe(2);
            expect(amount.toString()).toBe('1.5');
            expect(amount.toBaseUnits(2)).toBe(150n);
            expect(() => amount.toBaseUnits(1)).toThrow(expect.objectContaining({ reason: 'decimals' }));
        });

        it.each(['9007199254740991', '3.3333333333333335', '999999.999999999', '0.1234567890123456'])(
            'accepts %p, which a number represents exactly',
            s => {
                expect(DecimalAmount.fromString(s).toString()).toBe(s);
                expect(String(DecimalAmount.fromString(s).toNumber())).toBe(s);
            },
        );

        it.each(['123456789.123456789', '9007199254740993', '1.0000000000000001', '3.33333333333333333'])(
            'rejects %p, which a number cannot represent exactly',
            s => {
                expect(() => DecimalAmount.fromString(s)).toThrow(
                    expect.objectContaining({
                        message: 'Amount is not exactly representable as a number',
                        reason: 'invalid',
                    }),
                );
            },
        );

        it.each(['', '+1', '-1', '.5', '1.', '1e21', '1E3', '0x10', ' 1', '1,5', 'Infinity', 'NaN'])(
            'rejects malformed amount %p',
            s => {
                expect(() => DecimalAmount.fromString(s)).toThrow(
                    expect.objectContaining({ message: `Invalid amount: ${s}`, reason: 'invalid' }),
                );
            },
        );

        it('rejects amounts above u64 max', () => {
            expect(() => DecimalAmount.fromString('100000000000000000000')).toThrow('Amount exceeds u64');
        });

        it('handles long runs of zeros in linear time', () => {
            const leading = '0.' + '0'.repeat(200_000) + '1';
            const trailing = '1.' + '0'.repeat(200_000);

            const start = performance.now();
            expect(() => DecimalAmount.fromString(leading)).toThrow('not exactly representable');
            expect(DecimalAmount.fromString(trailing).toString()).toBe('1');
            expect(performance.now() - start).toBeLessThan(500);
        });
    });

    describe('toBaseUnits', () => {
        it('converts whole and fractional amounts', () => {
            expect(DecimalAmount.fromNumber(1).toBaseUnits(9)).toBe(1_000_000_000n);
            expect(DecimalAmount.fromNumber(2).toBaseUnits(6)).toBe(2_000_000n);
            expect(DecimalAmount.fromNumber(1.5).toBaseUnits(9)).toBe(1_500_000_000n);
            expect(DecimalAmount.fromNumber(0.01).toBaseUnits(9)).toBe(10_000_000n);
            expect(DecimalAmount.fromNumber(99999.999999).toBaseUnits(6)).toBe(99_999_999_999n);
        });

        it('converts 1 lamport and zero', () => {
            expect(DecimalAmount.fromNumber(1e-9).toBaseUnits(9)).toBe(1n);
            expect(DecimalAmount.fromNumber(0).toBaseUnits(9)).toBe(0n);
        });

        it('throws instead of rounding when the amount has more decimals than the token', () => {
            expect(() => DecimalAmount.fromNumber(1e-10).toBaseUnits(9)).toThrow('more than 9 decimal places');
            expect(() => DecimalAmount.fromNumber(0.1 * 3).toBaseUnits(9)).toThrow('more than 9 decimal places');
            expect(() => DecimalAmount.fromNumber(0.5).toBaseUnits(0)).toThrow('more than 0 decimal places');
        });

        it('throws when base units exceed u64 max', () => {
            expect(DecimalAmount.fromNumber(18_446_744_073.7095).toBaseUnits(9)).toBe(18_446_744_073_709_500_000n);
            expect(() => DecimalAmount.fromNumber(18_446_744_073.7096).toBaseUnits(9)).toThrow(
                expect.objectContaining({ message: 'Amount exceeds u64', reason: 'invalid' }),
            );
            expect(() => DecimalAmount.fromNumber(1e15).toBaseUnits(9)).toThrow('exceeds u64');
        });
    });
});

describe('amountToBaseUnits', () => {
    it('converts computed amounts without float noise', () => {
        expect(amountToBaseUnits(0.1 * 3, 9)).toBe(300_000_000n);
        expect(amountToBaseUnits(100.1 - 100, 9)).toBe(100_000_000n);
        expect(amountToBaseUnits(19.99 * 7, 2)).toBe(13_993n);
    });

    it('keeps exact amounts that need more than 15 significant digits', () => {
        expect(amountToBaseUnits(Number.MAX_SAFE_INTEGER, 0)).toBe(9_007_199_254_740_991n);
        expect(amountToBaseUnits(1234567.123456781, 9)).toBe(1_234_567_123_456_781n);
    });

    describe('precision budget', () => {
        it('SOL (9 decimals): 6 whole digits + 9 fractional', () => {
            expect(amountToBaseUnits(999_999.999999999, 9)).toBe(999_999_999_999_999n);
        });

        it('SOL: large whole amounts when the fractional part is zero', () => {
            expect(amountToBaseUnits(999_999, 9)).toBe(999_999_000_000_000n);
            expect(amountToBaseUnits(100_000_000, 9)).toBe(100_000_000_000_000_000n);
        });

        it('USDC (6 decimals): 9 whole digits + 6 fractional', () => {
            expect(amountToBaseUnits(999_999_999.999999, 6)).toBe(999_999_999_999_999n);
        });

        it('0-decimal token: up to 999 trillion', () => {
            expect(amountToBaseUnits(999_999_999_999_999, 0)).toBe(999_999_999_999_999n);
        });

        it('USDC at cent precision: up to ~$9.9 trillion', () => {
            expect(amountToBaseUnits(9_999_999_999_999.99, 2)).toBe(999_999_999_999_999n);
            expect(amountToBaseUnits(9_999_999_999_999.99, 6)).toBe(9_999_999_999_999_990_000n);
        });
    });
});

describe('amountErrorMessage', () => {
    it('maps a decimals failure to "amount decimals invalid"', () => {
        expect(amountErrorMessage(new AmountError('decimals', 'x'))).toBe('amount decimals invalid');
    });

    it('maps any other failure to "amount invalid"', () => {
        expect(amountErrorMessage(new AmountError('invalid', 'x'))).toBe('amount invalid');
        expect(amountErrorMessage(new Error('x'))).toBe('amount invalid');
        expect(amountErrorMessage(undefined)).toBe('amount invalid');
    });
});

/** Deterministic PRNG (mulberry32) so failures are reproducible. */
function random(seed: number): () => number {
    return () => {
        seed = (seed + 0x6d2b79f5) | 0;
        let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
        t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
    };
}

describe('encodeURL / parseURL amount round trip', () => {
    const recipient = address('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');
    const next = random(0x5eed);
    const int = (max: number) => Math.floor(next() * (max + 1));
    const digits = (length: number) => Array.from({ length }, () => int(9)).join('');

    function encodedAmount(amount: number): string {
        return encodeURL({ recipient, amount }).searchParams.get('amount')!;
    }

    it('round trips decimal literals with up to 15 significant digits and 9 decimal places', () => {
        for (let i = 0; i < 10_000; i++) {
            const fractionDigits = int(9);
            const wholeDigits = int(15 - fractionDigits);
            const literal = `${digits(wholeDigits) || '0'}${fractionDigits ? '.' : ''}${digits(fractionDigits)}`;
            const amount = Number(literal);
            const canonical = literal
                .replace(/^0+(?=\d)/, '')
                .replace(/(\.\d*?)0+$/, '$1')
                .replace(/\.$/, '');

            const encoded = encodedAmount(amount);
            expect(encoded, literal).toBe(canonical);
            expect((encoded.split('.')[1] ?? '').length).toBeLessThanOrEqual(9);

            const parsed = parseURL(encodeURL({ recipient, amount })) as TransferRequestURL;
            expect(parsed.amount, literal).toBe(amount);
        }
    });

    it('encodes price * quantity amounts without float noise', () => {
        for (let i = 0; i < 10_000; i++) {
            const cents = int(99_999);
            const quantity = int(1_000);
            const total = BigInt(cents) * BigInt(quantity);
            const whole = total / 100n;
            const fraction = (total % 100n).toString().padStart(2, '0').replace(/0+$/, '');
            const expected = fraction ? `${whole}.${fraction}` : `${whole}`;

            expect(encodedAmount((cents / 100) * quantity), `${cents / 100} * ${quantity}`).toBe(expected);
        }
    });

    it('converts cart totals with discounts to exact base units', () => {
        for (let i = 0; i < 20_000; i++) {
            const lines = 1 + int(999);
            let total = 0;
            let totalCents = 0n;
            for (let line = 0; line < lines; line++) {
                const cents = int(99_999);
                if (next() < 0.1 && totalCents - BigInt(cents) >= 1n) {
                    total -= cents / 100;
                    totalCents -= BigInt(cents);
                } else {
                    total += cents / 100;
                    totalCents += BigInt(cents);
                }
            }

            expect(DecimalAmount.fromNumberAt(total, 6).toBaseUnits(6), `${total}`).toBe(totalCents * 10_000n);
        }
    });
});
