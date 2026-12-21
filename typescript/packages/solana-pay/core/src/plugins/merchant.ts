import type {
    Address,
    GetSignaturesForAddressApi,
    GetTransactionApi,
    Instruction,
    Signature,
    TransactionVersion,
    V1TransactionConfig,
} from '@solana/kit';
import {
    appendTransactionMessageInstructions,
    compileTransaction,
    createTransactionMessage,
    getBase64EncodedWireTransaction,
    isAdvanceNonceAccountInstruction,
    pipe,
    setTransactionMessageComputeUnitLimit,
    setTransactionMessageComputeUnitPrice,
    setTransactionMessageConfig,
    setTransactionMessageFeePayer,
} from '@solana/kit';
import type { ClientWithRpc, ClientWithRpcSubscriptions } from '@solana/plugin-interfaces';
import type { LogsNotificationsApi } from '@solana/rpc-subscriptions-api';

import { COMPUTE_BUDGET_PROGRAM_ADDRESS } from '../constants.js';
import { createQR, createQROptions } from '../createQR.js';
import type { TransactionRequestURLFields, TransferRequestURLFields } from '../encodeURL.js';
import { encodeURL } from '../encodeURL.js';
import type { ConfirmedSignatureInfo, FindReferenceOptions } from '../findReference.js';
import { findReference } from '../findReference.js';
import type { Reference, TransferFields } from '../types.js';
import type { ValidateTransferOptions } from '../validateTransfer.js';
import { validateTransfer } from '../validateTransfer.js';
import type { WatchReferenceOptions, WatchReferenceResult } from '../watchReference.js';
import { watchReference } from '../watchReference.js';

type MerchantRpcApi = GetSignaturesForAddressApi & GetTransactionApi;

type MerchantRpcSubscriptionsApi = LogsNotificationsApi;

type MerchantCompatibleClient = ClientWithRpc<MerchantRpcApi> & ClientWithRpcSubscriptions<MerchantRpcSubscriptionsApi>;

/** Options for {@link SolanaPayMerchantMethods.pay.buildTransaction}. */
export interface BuildTransactionOptions {
    /**
     * Transaction version to build. Defaults to 0.
     *
     * Version 1 transactions budget zero compute units unless `config.computeUnitLimit` is set,
     * so always provide a config when building version 1.
     */
    version?: TransactionVersion;
    /** Message-level resource limits and priority fee. Only valid for version 1. */
    config?: V1TransactionConfig;
    /** Prepend a compute budget to a legacy or v0 payment. Omit when supplying budget instructions directly. */
    computeBudget?: {
        /** Requested compute units, from 1 to 1,400,000. */
        computeUnitLimit: number;
        /** Price per compute unit in micro-lamports. */
        computeUnitPriceMicroLamports: bigint;
    };
}

/** Methods added to a client by the merchant plugin. */
export interface SolanaPayMerchantMethods {
    readonly pay: {
        encodeURL(fields: TransactionRequestURLFields | TransferRequestURLFields): URL;
        createQR(url: URL | string, size?: number, background?: string, color?: string): any;
        createQROptions(
            url: URL | string,
            size?: number,
            background?: string,
            color?: string,
        ): ReturnType<typeof createQROptions>;
        findReference(reference: Reference, options?: FindReferenceOptions): Promise<ConfirmedSignatureInfo>;
        watchReference(reference: Reference, options?: WatchReferenceOptions): Promise<WatchReferenceResult>;
        validateTransfer(
            signature: Signature,
            fields: TransferFields,
            options?: ValidateTransferOptions,
        ): Promise<Awaited<ReturnType<typeof validateTransfer>>>;
        buildTransaction(feePayer: Address, instructions: Instruction[], options?: BuildTransactionOptions): string;
    };
}

/**
 * Merchant plugin for Solana Pay.
 *
 * Adds a `pay` namespace with merchant-side methods: URL encoding,
 * QR code generation, reference lookup, and transfer validation.
 * No payer/signer required — merchant only reads from the network.
 */
export function solanaPayMerchant() {
    return function installMerchant<TClient extends MerchantCompatibleClient>(
        client: TClient,
    ): SolanaPayMerchantMethods & TClient {
        const existingPay = 'pay' in client ? (client as { pay: Record<string, unknown> }).pay : {};
        const pay: SolanaPayMerchantMethods['pay'] = {
            ...existingPay,
            encodeURL(fields: TransactionRequestURLFields | TransferRequestURLFields): URL {
                return encodeURL(fields);
            },
            createQR(url: URL | string, size?: number, background?: string, color?: string): any {
                return createQR(url, size, background, color);
            },
            createQROptions(url: URL | string, size?: number, background?: string, color?: string) {
                return createQROptions(url, size, background, color);
            },
            async findReference(reference: Reference, options?: FindReferenceOptions): Promise<ConfirmedSignatureInfo> {
                return await findReference(client.rpc, reference, options);
            },
            async watchReference(reference: Reference, options?: WatchReferenceOptions): Promise<WatchReferenceResult> {
                return await watchReference(client.rpcSubscriptions, reference, options);
            },
            async validateTransfer(signature: Signature, fields: TransferFields, options?: ValidateTransferOptions) {
                return await validateTransfer(client.rpc, signature, fields, options);
            },
            buildTransaction(
                feePayer: Address,
                instructions: Instruction[],
                options?: BuildTransactionOptions,
            ): string {
                const { version = 0, config, computeBudget } = options ?? {};
                if (config && version !== 1) {
                    throw new Error('buildTransaction config is only valid for version 1 transactions');
                }
                if (version === 1) {
                    if (computeBudget !== undefined) {
                        throw new Error('Use config instead of computeBudget for version 1 transactions');
                    }
                    const tx = pipe(
                        createTransactionMessage({ version: 1 }),
                        m => setTransactionMessageFeePayer(feePayer, m),
                        m => appendTransactionMessageInstructions(instructions, m),
                        m => (config ? setTransactionMessageConfig(config, m) : m),
                    );
                    return getBase64EncodedWireTransaction(compileTransaction(tx));
                }
                let message = setTransactionMessageFeePayer(feePayer, createTransactionMessage({ version }));
                if (computeBudget !== undefined) {
                    const { computeUnitLimit, computeUnitPriceMicroLamports } = computeBudget;
                    if (!Number.isInteger(computeUnitLimit) || computeUnitLimit < 1 || computeUnitLimit > 1_400_000) {
                        throw new RangeError('computeUnitLimit must be an integer between 1 and 1,400,000');
                    }
                    if (
                        typeof computeUnitPriceMicroLamports !== 'bigint' ||
                        computeUnitPriceMicroLamports < 0n ||
                        computeUnitPriceMicroLamports > 0xffff_ffff_ffff_ffffn
                    ) {
                        throw new RangeError('computeUnitPriceMicroLamports must be an unsigned 64-bit bigint');
                    }
                    if (instructions.some(ix => ix.programAddress === COMPUTE_BUDGET_PROGRAM_ADDRESS)) {
                        throw new Error('Cannot combine computeBudget with explicit Compute Budget instructions');
                    }
                    if (instructions[0] && isAdvanceNonceAccountInstruction(instructions[0])) {
                        throw new Error('Cannot prepend computeBudget before a nonce advance');
                    }
                    // Kit appends these instructions. Set both before adding the payment so the transfer stays last.
                    message = setTransactionMessageComputeUnitLimit(computeUnitLimit, message);
                    message = setTransactionMessageComputeUnitPrice(computeUnitPriceMicroLamports, message);
                }
                const tx = appendTransactionMessageInstructions(instructions, message);
                return getBase64EncodedWireTransaction(compileTransaction(tx));
            },
        };

        return Object.freeze({ ...client, pay });
    };
}
