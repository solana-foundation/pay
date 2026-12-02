import type {
    AccountMeta,
    Address,
    Base64EncodedDataResponse,
    GetTransactionApi,
    Instruction,
    InstructionWithAccounts,
    InstructionWithData,
    Lamports,
    ReadonlyUint8Array,
    Rpc,
    Signature,
    TokenBalance,
} from '@solana/kit';
import {
    address,
    decodeTransactionFromRpcResponse,
    getAccountMetasFromCompiledTransactionMessage,
    getInstructionsFromCompiledTransactionMessage,
    MAX_SUPPORTED_TRANSACTION_VERSION,
} from '@solana/kit';
import { parseAddMemoInstruction, SUPPORTED_MEMO_PROGRAM_ADDRESSES } from '@solana-program/memo';
import {
    identifySystemInstruction,
    parseTransferSolInstruction,
    SYSTEM_PROGRAM_ADDRESS,
    SystemInstruction,
} from '@solana-program/system';
import {
    findAssociatedTokenPda,
    identifyTokenInstruction,
    parseTransferCheckedInstruction,
    parseTransferInstruction,
    TOKEN_PROGRAM_ADDRESS,
    TokenInstruction,
} from '@solana-program/token';

import { SOL_DECIMALS, TOKEN_2022_PROGRAM_ADDRESS } from './constants.js';
import type { Finality, Reference, TransferFields } from './types.js';
import { amountToBaseUnits } from './utils/amount.js';
import { normalizeReferences } from './utils/reference.js';

/**
 * Thrown when a transaction doesn't contain a valid Solana Pay transfer.
 */
export class ValidateTransferError extends Error {
    name = 'ValidateTransferError';
}

/**
 * Compute Budget instructions are transaction-level metadata: they take no
 * accounts and cannot move tokens. Wallets may append them after the transfer
 * (for example Solflare adds `SetComputeUnitLimit` + `SetComputeUnitPrice`) or
 * insert them around it when signing a transaction request, so they must not be
 * mistaken for the transfer or memo instruction.
 */
const COMPUTE_BUDGET_PROGRAM_ADDRESS = address('ComputeBudget111111111111111111111111111111');

/** A decompiled instruction with accounts and data present. */
type DecompiledInstruction = Instruction &
    InstructionWithAccounts<readonly AccountMeta[]> &
    InstructionWithData<ReadonlyUint8Array>;

/** Balance change result from validation helpers. */
interface BalanceChange {
    pre: bigint;
    post: bigint;
    decimals: number;
}

/** Meta from a base64-encoded getTransaction response. */
type TransactionMeta = {
    err: unknown;
    preBalances: readonly Lamports[];
    postBalances: readonly Lamports[];
    preTokenBalances?: readonly TokenBalance[];
    postTokenBalances?: readonly TokenBalance[];
    loadedAddresses?: {
        writable: readonly Address[];
        readonly: readonly Address[];
    };
};

function validateAmount(amount: number): void {
    if (!Number.isFinite(amount) || amount < 0) {
        throw new ValidateTransferError('amount invalid');
    }
}

function parseTransaction(response: { transaction: Base64EncodedDataResponse; meta: TransactionMeta }) {
    const { compiledMessage, loadedAddresses } = decodeTransactionFromRpcResponse(response);
    if (compiledMessage.version === 0 && compiledMessage.addressTableLookups?.length) {
        const lookups = compiledMessage.addressTableLookups;
        if (
            !response.meta.loadedAddresses ||
            loadedAddresses.writable.length !==
                lookups.reduce((total, lookup) => total + lookup.writableIndexes.length, 0) ||
            loadedAddresses.readonly.length !==
                lookups.reduce((total, lookup) => total + lookup.readonlyIndexes.length, 0)
        ) {
            throw new ValidateTransferError('missing or invalid loaded addresses');
        }
    }
    const instructions = getInstructionsFromCompiledTransactionMessage(compiledMessage, loadedAddresses);
    const accountKeys = getAccountMetasFromCompiledTransactionMessage(compiledMessage, loadedAddresses).map(
        meta => meta.address,
    );
    return { instructions, accountKeys };
}

function stringifyTransactionError(err: unknown): string {
    return JSON.stringify(err, (_key: string, value: unknown): unknown =>
        typeof value === 'bigint' ? value.toString() : value,
    );
}

function getMeta(meta: TransactionMeta | null) {
    if (!meta) throw new ValidateTransferError('missing meta');
    if (meta.err) throw new ValidateTransferError(stringifyTransactionError(meta.err));
    return meta;
}

function validateInstruction(instruction: Instruction | undefined): asserts instruction is DecompiledInstruction {
    if (!instruction) {
        throw new ValidateTransferError('missing instruction');
    }

    if (!instruction.accounts) {
        throw new ValidateTransferError('missing instruction accounts');
    }

    if (!instruction.data) {
        throw new ValidateTransferError('missing instruction data');
    }
}

/**
 * Check that a given transaction contains a valid Solana Pay transfer.
 *
 * @param rpc - An RPC client supporting `getTransaction`.
 * @param signature - The signature of the transaction to validate.
 * @param fields - Fields of a Solana Pay transfer request to validate.
 * @param options - Options for `getTransaction`.
 *
 * @throws {ValidateTransferError}
 */
export async function validateTransfer(
    rpc: Rpc<GetTransactionApi>,
    signature: Signature,
    { recipient, amount, splToken, reference, memo }: TransferFields,
    options?: { commitment?: Finality },
) {
    validateAmount(amount);
    const refs = normalizeReferences(reference);

    const response = await rpc
        .getTransaction(signature, {
            commitment: options?.commitment ?? 'confirmed',
            maxSupportedTransactionVersion: MAX_SUPPORTED_TRANSACTION_VERSION,
            encoding: 'base64',
        })
        .send();

    if (!response) throw new ValidateTransferError('not found');

    const meta = getMeta(response.meta);
    const { instructions, accountKeys } = parseTransaction({ transaction: response.transaction, meta });

    // Compute Budget instructions are transaction-level metadata: they take no
    // accounts and cannot move tokens. Wallets may append them after the
    // transfer (Solflare) or insert them around it when signing a transaction
    // request, so drop them before locating the transfer and memo.
    const coreInstructions = instructions.filter(
        instruction => instruction.programAddress !== COMPUTE_BUDGET_PROGRAM_ADDRESS,
    );

    // Transfer instruction must be the last remaining instruction
    const instruction = coreInstructions.pop();
    validateInstruction(instruction);

    const { pre, post, decimals } = splToken
        ? await validateSPLTokenTransfer(instruction, accountKeys, meta, recipient, splToken, refs)
        : validateSystemTransfer(instruction, accountKeys, meta, recipient, refs);

    const expected = amountToBaseUnits(amount, decimals);
    if (post - pre < expected) throw new ValidateTransferError('amount not transferred');

    if (memo !== undefined) {
        validateMemo(coreInstructions.pop(), memo);
    }

    return response;
}

function validateMemo(instruction: Instruction | undefined, memo: string): void {
    if (!instruction) throw new ValidateTransferError('missing memo instruction');
    if (!(SUPPORTED_MEMO_PROGRAM_ADDRESSES as readonly Address[]).includes(instruction.programAddress)) {
        throw new ValidateTransferError('invalid memo program');
    }
    if (!instruction.data) throw new ValidateTransferError('invalid memo');

    const parsed = parseAddMemoInstruction(instruction as Instruction & InstructionWithData<ReadonlyUint8Array>);
    if (parsed.data.memo !== memo) throw new ValidateTransferError('invalid memo');
}

function validateProgram(instruction: DecompiledInstruction, validPrograms: readonly Address[]): void {
    if (!validPrograms.includes(instruction.programAddress)) {
        throw new ValidateTransferError('invalid transfer');
    }
}

function validateReferences(
    instruction: DecompiledInstruction,
    requiredAccounts: number,
    references?: Reference[],
): void {
    if (!references) return;
    const extraAccounts = instruction.accounts.slice(requiredAccounts);
    if (extraAccounts.length !== references.length) throw new ValidateTransferError('invalid references');

    for (let i = 0; i < extraAccounts.length; i++) {
        if (extraAccounts[i].address !== references[i]) throw new ValidateTransferError(`invalid reference ${i}`);
    }
}

function validateSystemTransfer(
    instruction: DecompiledInstruction,
    accountKeys: readonly Address[],
    meta: TransactionMeta,
    recipient: Address,
    references?: Reference[],
): BalanceChange {
    validateProgram(instruction, [SYSTEM_PROGRAM_ADDRESS]);

    const instructionType = identifySystemInstruction(instruction);
    if (instructionType !== SystemInstruction.TransferSol) {
        throw new ValidateTransferError('invalid transfer');
    }

    const parsed = parseTransferSolInstruction(instruction);
    if (parsed.accounts.destination.address !== recipient) {
        throw new ValidateTransferError('invalid transfer');
    }

    validateReferences(instruction, Object.keys(parsed.accounts).length, references);

    const accountIndex = accountKeys.indexOf(recipient);
    if (accountIndex === -1) throw new ValidateTransferError('recipient not found');

    const pre = meta.preBalances[accountIndex];
    const post = meta.postBalances[accountIndex];
    if (pre === undefined || post === undefined) throw new ValidateTransferError('missing balance data');
    return { pre, post, decimals: SOL_DECIMALS };
}

async function validateSPLTokenTransfer(
    instruction: DecompiledInstruction,
    accountKeys: readonly Address[],
    meta: TransactionMeta,
    recipient: Address,
    splToken: Address,
    references?: Reference[],
): Promise<BalanceChange> {
    validateProgram(instruction, [TOKEN_PROGRAM_ADDRESS, TOKEN_2022_PROGRAM_ADDRESS]);

    const instructionType = identifyTokenInstruction(instruction);

    const [recipientATA] = await findAssociatedTokenPda({
        owner: recipient,
        tokenProgram: instruction.programAddress,
        mint: splToken,
    });

    let requiredAccounts: number;
    switch (instructionType) {
        case TokenInstruction.TransferChecked: {
            const parsed = parseTransferCheckedInstruction(instruction);
            if (parsed.accounts.destination.address !== recipientATA) {
                throw new ValidateTransferError('invalid transfer');
            }
            if (parsed.accounts.mint.address !== splToken) {
                throw new ValidateTransferError('invalid transfer');
            }
            requiredAccounts = Object.keys(parsed.accounts).length;
            break;
        }
        case TokenInstruction.Transfer: {
            const parsed = parseTransferInstruction(instruction);
            if (parsed.accounts.destination.address !== recipientATA) {
                throw new ValidateTransferError('invalid transfer');
            }
            requiredAccounts = Object.keys(parsed.accounts).length;
            break;
        }
        default:
            throw new ValidateTransferError('invalid transfer instruction');
    }

    validateReferences(instruction, requiredAccounts, references);

    const accountIndex = accountKeys.indexOf(recipientATA);
    if (accountIndex === -1) throw new ValidateTransferError('recipient not found');

    if (!meta.preTokenBalances || !meta.postTokenBalances) throw new ValidateTransferError('missing balance data');
    const preBalance = meta.preTokenBalances.find(x => x.accountIndex === accountIndex);
    const postBalance = meta.postTokenBalances.find(x => x.accountIndex === accountIndex);
    if (!postBalance) throw new ValidateTransferError('missing balance data');

    return {
        // An account created in this transaction has no pre-token-balance entry.
        pre: preBalance ? BigInt(preBalance.uiTokenAmount.amount) : 0n,
        post: BigInt(postBalance.uiTokenAmount.amount),
        decimals: postBalance.uiTokenAmount.decimals,
    };
}
