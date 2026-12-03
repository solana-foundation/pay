import type { createMerchantClient, createQR, encodeURL, parseURL } from '@solana/pay';

declare const qr: ReturnType<typeof createQR>;
declare const url: ReturnType<typeof encodeURL>;
declare const parsed: ReturnType<typeof parseURL>;
declare const pay: ReturnType<typeof createMerchantClient>['pay'];

// @ts-expect-error createQR returns QRCodeStyling, not any
export const qrIsTyped: number = qr;

// @ts-expect-error encodeURL returns URL, not any
export const urlIsTyped: number = url;

// @ts-expect-error parseURL returns a request URL, not any
export const parsedIsTyped: number = parsed;

// @ts-expect-error the merchant client's pay namespace is typed, not any
export const payIsTyped: number = pay;
