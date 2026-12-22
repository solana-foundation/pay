const U64_MAX = 2n ** 64n - 1n;
const NOISE_BASE_UNIT_FRACTION = 1e-3;
const NOISE_ULPS = 64;
/**
 * A `number` holds every decimal of up to 15 significant digits exactly, so an amount whose shortest form is that short
 * is the decimal that was written. Float arithmetic noise shows up as 16 or 17 digits.
 *
 * @internal
 */
export const EXACT_SIGNIFICANT_DIGITS_MAX = 15;

/** @internal */
export class AmountError extends Error {
    name = 'AmountError';

    constructor(
        readonly reason: 'decimals' | 'invalid',
        message: string,
    ) {
        super(message);
    }
}

/**
 * An exact, non-negative decimal amount of "user" units (e.g. SOL, not lamports), stored as a scaled integer
 * that fits in a u64 at its own scale.
 *
 * @internal
 */
export class DecimalAmount {
    private constructor(
        private readonly units: bigint,
        /** Number of fractional digits, as written for an amount parsed from a string. */
        readonly scale: number,
    ) {
        if (units > U64_MAX * 10n ** BigInt(scale)) throw new AmountError('invalid', 'Amount exceeds u64');
    }

    /** The decimal a `number` represents: the shortest one that converts back to the same `number`. */
    static fromNumber(n: number): DecimalAmount {
        if (!Number.isFinite(n) || n < 0) throw new AmountError('invalid', `Invalid amount: ${n}`);

        const [mantissa, exponent = '0'] = String(n).split('e');
        const [whole, fraction = ''] = mantissa.split('.');
        const units = BigInt(whole + fraction);
        const shift = Number(exponent) - fraction.length;
        return shift >= 0 ? new DecimalAmount(units * 10n ** BigInt(shift), 0) : new DecimalAmount(units, -shift);
    }

    /**
     * The decimal a `number` represents, with at most `decimals` fractional digits.
     *
     * Digits past `decimals` are rounded away only when they are float arithmetic noise (`0.1 * 3`, `100.1 - 100`):
     * within a thousandth of a base unit, or within a few ULPs of the value where a `number` can't resolve that.
     * Anything larger is real precision the token can't hold, so it throws instead of changing the amount, as does
     * a positive amount that would round to zero.
     *
     * A `number` holds about 15 significant digits, so on a large enough amount (roughly 33,000 SOL, or 33 million
     * of a 6-decimal token) noise reaches half a base unit and can't be told apart from real precision. Digits past
     * `decimals` on those amounts round to the nearest base unit.
     */
    static fromNumberAt(n: number, decimals: number): DecimalAmount {
        const amount = DecimalAmount.fromNumber(n);
        if (amount.scale <= decimals) return amount;

        const divisor = 10n ** BigInt(amount.scale - decimals);
        const rounded = new DecimalAmount((amount.units + divisor / 2n) / divisor, decimals);
        const ulp = 2 ** (Math.floor(Math.log2(n)) - 52);
        const tolerance = Math.max(10 ** -decimals * NOISE_BASE_UNIT_FRACTION, NOISE_ULPS * ulp);
        if (rounded.units === 0n || Math.abs(n - rounded.toNumber()) > tolerance) {
            throw new AmountError('decimals', `Amount ${n} has more than ${decimals} decimal places`);
        }
        return rounded;
    }

    /** Parse a spec-formatted amount string. Rejects values that don't survive conversion to a `number`. */
    static fromString(s: string): DecimalAmount {
        const match = /^(\d+)(?:\.(\d+))?$/.exec(s);
        if (!match) throw new AmountError('invalid', `Invalid amount: ${s}`);

        const [, whole, fraction = ''] = match;
        const amount = new DecimalAmount(BigInt(whole + fraction), fraction.length);
        if (DecimalAmount.fromNumber(Number(s)).toString() !== amount.toString()) {
            throw new AmountError('invalid', 'Amount is not exactly representable as a number');
        }
        return amount;
    }

    /** Convert to integer base units. Never rounds: throws if the amount has more than `decimals` decimal places. */
    toBaseUnits(decimals: number): bigint {
        if (this.scale > decimals) {
            throw new AmountError('decimals', `Amount has more than ${decimals} decimal places`);
        }

        const baseUnits = this.units * 10n ** BigInt(decimals - this.scale);
        if (baseUnits > U64_MAX) throw new AmountError('invalid', 'Amount exceeds u64');
        return baseUnits;
    }

    /** Digits from the first to the last non-zero one: `0.30000000000000004` has 17, `1000` has 1. */
    significantDigits(): number {
        return this.units.toString().replace(/^0+/, '').replace(/0+$/, '').length;
    }

    toNumber(): number {
        return Number(this.toString());
    }

    /** The spec-formatted amount: no exponent, a leading `0` below 1, and no trailing zeros. */
    toString(): string {
        const digits = this.units.toString().padStart(this.scale + 1, '0');
        const whole = digits.slice(0, digits.length - this.scale);
        let end = digits.length;
        while (end > whole.length && digits[end - 1] === '0') end--;
        const fraction = digits.slice(whole.length, end);
        return fraction ? `${whole}.${fraction}` : whole;
    }
}

/**
 * The error message an SDK function throws for a failed amount conversion.
 *
 * @internal
 */
export function amountErrorMessage(error: unknown): 'amount decimals invalid' | 'amount invalid' {
    return error instanceof AmountError && error.reason === 'decimals' ? 'amount decimals invalid' : 'amount invalid';
}

/**
 * Convert a `number` amount to base units of a token with `decimals` decimal places.
 *
 * @internal
 */
export function amountToBaseUnits(amount: number, decimals: number): bigint {
    return DecimalAmount.fromNumberAt(amount, decimals).toBaseUnits(decimals);
}
