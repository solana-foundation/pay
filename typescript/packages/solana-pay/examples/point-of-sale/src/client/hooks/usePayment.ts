import type { Address, Signature } from '@solana/kit';
import { createContext, useContext } from 'react';
import { Confirmations } from '../types';

export enum PaymentStatus {
    New = 'New',
    Pending = 'Pending',
    Confirmed = 'Confirmed',
    Valid = 'Valid',
    Invalid = 'Invalid',
    Finalized = 'Finalized',
}

export interface PaymentContextState {
    amount: number | undefined;
    setAmount(amount: number | undefined): void;
    memo: string | undefined;
    setMemo(memo: string | undefined): void;
    reference: Address | undefined;
    signature: Signature | undefined;
    /** Why this invoice's payment stopped, shown to the customer. */
    submissionError: string | undefined;
    status: PaymentStatus;
    confirmations: Confirmations;
    progress: number;
    url: URL;
    reset(): void;
    generate(): void;
}

export const PaymentContext = createContext<PaymentContextState>({} as PaymentContextState);

export function usePayment(): PaymentContextState {
    return useContext(PaymentContext);
}
