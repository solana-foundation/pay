import { address } from '@solana/kit';

import { HTTPS_PROTOCOL, SOL_DECIMALS, SOLANA_PROTOCOL } from './constants.js';
import type { Amount, Label, Link, Memo, Message, Recipient, Reference, SPLToken } from './types.js';
import { DecimalAmount } from './utils/amount.js';

/**
 * A Solana Pay transaction request URL.
 */
export interface TransactionRequestURL {
    /** `link` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#link). */
    link: Link;
    /** `label` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#label-1). */
    label: Label | undefined;
    /** `message` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#message-1). */
    message: Message | undefined;
}

/**
 * A Solana Pay transfer request URL.
 */
export interface TransferRequestURL {
    /** `recipient` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#recipient). */
    recipient: Recipient;
    /** `amount` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#amount). */
    amount: Amount | undefined;
    /** `spl-token` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#spl-token). */
    splToken: SPLToken | undefined;
    /** `reference` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#reference). */
    reference: Reference[] | undefined;
    /** `label` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#label). */
    label: Label | undefined;
    /** `message` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#message). */
    message: Message | undefined;
    /** `memo` in the [Solana Pay spec](https://github.com/solana-foundation/pay/blob/main/typescript/packages/solana-pay/spec/SPEC.md#memo). */
    memo: Memo | undefined;
}

/**
 * Thrown when a URL can't be parsed as a Solana Pay URL.
 */
export class ParseURLError extends Error {
    name = 'ParseURLError';
}

/**
 * Parse a Solana Pay URL.
 *
 * @param url - URL to parse.
 *
 * @throws {ParseURLError}
 */
export function parseURL(url: URL | string): TransactionRequestURL | TransferRequestURL {
    if (typeof url === 'string') {
        if (url.length > 2048) throw new ParseURLError('length invalid');
        url = new URL(url);
    }

    if (url.protocol !== SOLANA_PROTOCOL) throw new ParseURLError('protocol invalid');
    if (!url.pathname) throw new ParseURLError('pathname missing');

    return /[:%]/.test(url.pathname) ? parseTransactionRequestURL(url) : parseTransferRequestURL(url);
}

function requireSingle(searchParams: URLSearchParams, name: string, error: string): string | null {
    const values = searchParams.getAll(name);
    if (values.length > 1) throw new ParseURLError(error);
    return values.length ? values[0] : null;
}

function parseTransactionRequestURL({ pathname, searchParams }: URL): TransactionRequestURL {
    const link = new URL(decodeURIComponent(pathname));
    if (link.protocol !== HTTPS_PROTOCOL) throw new ParseURLError('link invalid');

    const label = requireSingle(searchParams, 'label', 'label invalid') || undefined;
    const message = requireSingle(searchParams, 'message', 'message invalid') || undefined;

    return {
        link,
        label,
        message,
    };
}

function parseTransferRequestURL({ pathname, searchParams }: URL): TransferRequestURL {
    let recipient: Recipient;
    try {
        recipient = address(pathname);
    } catch {
        throw new ParseURLError('recipient invalid');
    }

    let amount: number | undefined;
    const amountParam = requireSingle(searchParams, 'amount', 'amount invalid');
    if (amountParam != null) {
        let value: DecimalAmount;
        try {
            value = DecimalAmount.fromString(amountParam);
        } catch {
            throw new ParseURLError('amount invalid');
        }
        // Only SOL's limit is known here. An SPL amount is held to its mint's decimals when the transfer is created.
        if (!searchParams.has('spl-token') && value.scale > SOL_DECIMALS) throw new ParseURLError('amount invalid');
        amount = value.toNumber();
    }

    let splToken: SPLToken | undefined;
    const splTokenParam = requireSingle(searchParams, 'spl-token', 'spl-token invalid');
    if (splTokenParam != null) {
        try {
            splToken = address(splTokenParam);
        } catch {
            throw new ParseURLError('spl-token invalid');
        }
    }

    let reference: Reference[] | undefined;
    const referenceParams = searchParams.getAll('reference');
    if (referenceParams.length) {
        try {
            reference = referenceParams.map(ref => address(ref));
        } catch {
            throw new ParseURLError('reference invalid');
        }
    }

    const label = requireSingle(searchParams, 'label', 'label invalid') || undefined;
    const message = requireSingle(searchParams, 'message', 'message invalid') || undefined;
    const memo = requireSingle(searchParams, 'memo', 'memo invalid') || undefined;

    return {
        recipient,
        amount,
        splToken,
        reference,
        label,
        message,
        memo,
    };
}
