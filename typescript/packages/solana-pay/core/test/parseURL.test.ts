import { describe, expect, it } from 'vitest';

import type { TransferRequestURL } from '../src/index.js';
import { parseURL } from '../src/index.js';

describe('parseURL', () => {
    describe('parsing', () => {
        describe('when given correct params', () => {
            it('should parse successfully', () => {
                const url =
                    'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=0.000000001&reference=82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny&label=Michael&message=Thanks%20for%20all%20the%20fish&memo=OrderId5678';

                const { recipient, amount, splToken, reference, label, message, memo } = parseURL(
                    url,
                ) as TransferRequestURL;

                expect(recipient).toBe('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');
                expect(amount).toBe(0.000000001);
                expect(splToken).toBeUndefined();
                expect(reference).toHaveLength(1);
                expect(reference![0]).toBe('82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny');
                expect(label).toBe('Michael');
                expect(message).toBe('Thanks for all the fish');
                expect(memo).toBe('OrderId5678');
            });

            it('should parse with spl-token', () => {
                const url =
                    'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=1.01&spl-token=82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny&label=Michael&message=Thanks%20for%20all%20the%20fish&memo=OrderId5678';

                const { recipient, amount, splToken, reference, label, message, memo } = parseURL(
                    url,
                ) as TransferRequestURL;

                expect(recipient).toBe('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');
                expect(amount).toBe(1.01);
                expect(splToken).toBe('82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny');
                expect(reference).toBeUndefined();
                expect(label).toBe('Michael');
                expect(message).toBe('Thanks for all the fish');
                expect(memo).toBe('OrderId5678');
            });

            it('should parse without an amount', () => {
                const url =
                    'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?reference=82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny&label=Michael&message=Thanks%20for%20all%20the%20fish&memo=OrderId5678';

                const { recipient, amount, splToken, reference, label, message, memo } = parseURL(
                    url,
                ) as TransferRequestURL;

                expect(recipient).toBe('mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN');
                expect(amount).toBeUndefined();
                expect(splToken).toBeUndefined();
                expect(reference).toHaveLength(1);
                expect(reference![0]).toBe('82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny');
                expect(label).toBe('Michael');
                expect(message).toBe('Thanks for all the fish');
                expect(memo).toBe('OrderId5678');
            });
        });
    });

    describe('errors', () => {
        it('throws an error on invalid length', () => {
            const url = 'X'.repeat(2049);
            expect(() => parseURL(url)).toThrow('length invalid');
        });

        it('throws an error on invalid protocol', () => {
            const url = 'eth:0xffff';
            expect(() => parseURL(url)).toThrow('protocol invalid');
        });

        it('throws an error on invalid recepient', () => {
            const url = 'solana:0xffff';
            expect(() => parseURL(url)).toThrow('recipient invalid');
        });

        it.each([['1milliondollars'], [-0.1], [-100]])('throws an error on invalid amount: %p', amount => {
            const url = `solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=${amount}`;

            expect(() => parseURL(url)).toThrow('amount invalid');
        });

        it.each([['%2B1'], ['+1'], ['1e21'], ['.5'], ['1.'], ['0x10']])(
            'throws an error on non-spec amount: %p',
            amount => {
                const url = `solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=${amount}`;

                expect(() => parseURL(url)).toThrow('amount invalid');
            },
        );

        it('throws an error on an amount a number cannot represent exactly', () => {
            const url = 'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=123456789.123456789';

            expect(() => parseURL(url)).toThrow('amount invalid');
        });

        it.each([
            ['123456.123456789', 123456.123456789],
            ['9007199254740991', Number.MAX_SAFE_INTEGER],
        ])('parses an amount a number represents exactly: %p', (param, expected) => {
            const url = `solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=${param}`;

            expect((parseURL(url) as TransferRequestURL).amount).toBe(expected);
        });

        it('throws an error on a SOL amount with more than 9 decimal places', () => {
            const url = 'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=1.0000000001';

            expect(() => parseURL(url)).toThrow('amount invalid');
            expect(() => parseURL('solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=1.0000000000')).toThrow(
                'amount invalid',
            );
            expect(
                (
                    parseURL(
                        'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=1.000000001',
                    ) as TransferRequestURL
                ).amount,
            ).toBe(1.000000001);
        });

        it('parses a token amount with more than 9 decimal places', () => {
            const url =
                'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=1.0000000001&spl-token=EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v';

            expect((parseURL(url) as TransferRequestURL).amount).toBe(1.0000000001);
        });

        it('throws an error on invalid token', () => {
            const url = 'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=1&spl-token=0xffff';

            expect(() => parseURL(url)).toThrow('token invalid');
        });

        it('reports an invalid amount before an invalid token', () => {
            const url = 'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=abc&spl-token=0xffff';

            expect(() => parseURL(url)).toThrow('amount invalid');
        });

        it('throws an error on invalid reference', () => {
            const url = 'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?amount=1&reference=0xffff';

            expect(() => parseURL(url)).toThrow('reference invalid');
        });

        it.each([
            ['amount', '1', '2'],
            [
                'spl-token',
                '82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny',
                'mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN',
            ],
            ['label', 'A', 'B'],
            ['message', 'A', 'B'],
            ['memo', 'A', 'B'],
        ])('throws an error on duplicate %s', (field, first, second) => {
            const url = `solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?${field}=${first}&${field}=${second}`;

            expect(() => parseURL(url)).toThrow(`${field} invalid`);
        });

        it('accepts repeated reference fields', () => {
            const url =
                'solana:mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN?reference=82ZJ7nbGpixjeDCmEhUcmwXYfvurzAgGdtSMuHnUgyny&reference=mvines9iiHiQTysrwkJjGf2gb9Ex9jXJX8ns3qwf2kN';

            const { reference } = parseURL(url) as TransferRequestURL;

            expect(reference).toHaveLength(2);
        });

        it.each(['label', 'message'])('throws an error on duplicate transaction-request %s', field => {
            const url = `solana:https://example.com/solana-pay?${field}=A&${field}=B`;

            expect(() => parseURL(url)).toThrow(`${field} invalid`);
        });
    });
});
