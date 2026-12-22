import {
    createTransfer,
    encodeURL,
    fetchTransaction,
    findReference,
    FindReferenceError,
    parseURL,
    validateTransfer,
    ValidateTransferError,
} from '@solana/pay';
import { useAccount, useKitTransactionSigner } from '@solana/connector/react';
import type { Address, Blockhash, Rpc, Signature, SolanaRpcApi } from '@solana/kit';
import {
    address,
    createSolanaRpc,
    createTransactionMessage,
    setTransactionMessageFeePayer,
    setTransactionMessageLifetimeUsingBlockhash,
    appendTransactionMessageInstructions,
    compileTransaction,
    generateKeyPairSigner,
    getBase64EncodedWireTransaction,
    getCompiledTransactionMessageDecoder,
} from '@solana/kit';
import { useRouter } from 'next/router';
import React, { FC, ReactNode, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useConfig } from '../../hooks/useConfig';
import { useNavigateWithQuery } from '../../hooks/useNavigateWithQuery';
import { PaymentContext, PaymentStatus } from '../../hooks/usePayment';
import { Confirmations } from '../../types';
import { DEVNET_ENDPOINT } from '../../utils/constants';
import {
    InvoiceCancelledError,
    InvoiceSubmission,
    sendUntilAccepted,
    SignedPayment,
    startSubmission,
} from '../../utils/paymentSubmission';

export interface PaymentProviderProps {
    children: ReactNode;
}

export const PaymentProvider: FC<PaymentProviderProps> = ({ children }) => {
    const { link, recipient, splToken, label, message, requiredConfirmations, connectWallet } = useConfig();
    const { address: walletAddress } = useAccount();
    const { signer: txSigner } = useKitTransactionSigner();

    // Create a direct RPC client for @solana/pay functions
    const rpc = useMemo(() => createSolanaRpc(DEVNET_ENDPOINT), []);

    const router = useRouter();

    const [amount, setAmount] = useState<number | undefined>(() => {
        const { amount } = router.query;
        if (!amount) return undefined;

        const parsed = parseFloat(Array.isArray(amount) ? amount[0] : amount);
        if (isNaN(parsed) || !isFinite(parsed) || parsed <= 0) {
            console.error('Invalid amount', amount);
            return undefined;
        }

        return parsed;
    });

    const [memo, setMemo] = useState<string>();
    const [reference, setReference] = useState<Address>();
    const [signature, setSignature] = useState<Signature>();
    const [submissionError, setSubmissionError] = useState<string>();
    const submissionRef = useRef<InvoiceSubmission>();
    const [status, setStatus] = useState(PaymentStatus.New);
    const [confirmations, setConfirmations] = useState<Confirmations>(0);
    const navigate = useNavigateWithQuery();
    const progress = useMemo(() => confirmations / requiredConfirmations, [confirmations, requiredConfirmations]);

    const url = useMemo(() => {
        if (link) {
            const url = new URL(String(link));

            url.searchParams.append('recipient', recipient);

            if (amount) {
                url.searchParams.append('amount', String(amount));
            }

            if (splToken) {
                url.searchParams.append('spl-token', splToken);
            }

            if (reference) {
                url.searchParams.append('reference', reference);
            }

            if (memo) {
                url.searchParams.append('memo', memo);
            }

            if (label) {
                url.searchParams.append('label', label);
            }

            if (message) {
                url.searchParams.append('message', message);
            }

            return encodeURL({ link: url });
        } else {
            return encodeURL({
                recipient,
                amount,
                splToken,
                reference,
                label,
                message,
                memo,
            });
        }
    }, [link, recipient, amount, splToken, reference, label, message, memo]);

    const reset = useCallback(() => {
        setAmount(undefined);
        setMemo(undefined);
        setReference(undefined);
        setSignature(undefined);
        setSubmissionError(undefined);
        submissionRef.current?.cancel();
        submissionRef.current = undefined;
        setStatus(PaymentStatus.New);
        setConfirmations(0);
        navigate('/new', true);
    }, [navigate]);

    const generate = useCallback(async () => {
        if (status === PaymentStatus.New && !reference) {
            const keypair = await generateKeyPairSigner();
            setReference(keypair.address);
            setStatus(PaymentStatus.Pending);
            navigate('/pending');
        }
    }, [status, reference, navigate]);

    // Leaving the point of sale abandons the invoice, like Cancel does.
    useEffect(() => () => submissionRef.current?.cancel(), []);

    // If there's a connected wallet, have it sign this invoice's payment once, then send those same bytes. The
    // signature is kept across effect restarts, so a re-render, a wallet event or a failed send can never produce a
    // second, different payment for the same invoice.
    useEffect(() => {
        if (!(status === PaymentStatus.Pending && reference && connectWallet && walletAddress && txSigner)) return;
        let cancelled = false;

        if (submissionRef.current?.reference !== reference) {
            submissionRef.current = startSubmission(reference, (isCancelled) =>
                signPayment(rpc, url, address(walletAddress), txSigner, isCancelled),
            );
        }
        const submission = submissionRef.current;

        const run = async () => {
            let payment: SignedPayment;
            try {
                payment = await submission.signed;
            } catch (error) {
                if (error instanceof InvoiceCancelledError) return;
                console.error(error);
                if (!cancelled) setSubmissionError('The wallet did not sign this payment. Start over to try again.');
                return;
            }
            const outcome = await sendUntilAccepted(payment, {
                send: (wire) => rpc.sendTransaction(wire, { encoding: 'base64' }).send(),
                isCancelled: () => cancelled,
                isExpired: (blockhash) => isBlockhashExpired(rpc, blockhash),
                sleep: (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds)),
            });
            if (cancelled) return;
            if (outcome === 'expired') {
                setSubmissionError('This payment expired before the network accepted it. Start over to try again.');
            } else if (outcome === 'gave-up') {
                setSubmissionError(
                    'The network did not accept this payment. Check your wallet before starting another payment.',
                );
            }
        };
        void run();

        return () => {
            cancelled = true;
        };
    }, [status, reference, connectWallet, walletAddress, txSigner, url, rpc]);

    // When the status is pending, poll for the transaction using the reference key
    useEffect(() => {
        if (!(status === PaymentStatus.Pending && reference && !signature)) return;
        let changed = false;

        const interval = setInterval(async () => {
            try {
                const sigInfo = await findReference(rpc, reference);

                if (!changed) {
                    clearInterval(interval);
                    setSignature(sigInfo.signature);
                    setStatus(PaymentStatus.Confirmed);
                    navigate('/confirmed', true);
                }
            } catch (error) {
                if (!(error instanceof FindReferenceError)) {
                    console.error(error);
                }
            }
        }, 250);

        return () => {
            changed = true;
            clearInterval(interval);
        };
    }, [status, reference, signature, rpc, navigate]);

    // When the status is confirmed, validate the transaction against the provided params
    useEffect(() => {
        if (!(status === PaymentStatus.Confirmed && signature && amount)) return;
        let changed = false;

        const run = async () => {
            try {
                await validateTransfer(rpc, signature, { recipient, amount, splToken, reference });

                if (!changed) {
                    setStatus(PaymentStatus.Valid);
                }
            } catch (error) {
                if (
                    error instanceof ValidateTransferError &&
                    (error.message === 'not found' || error.message === 'missing meta')
                ) {
                    console.warn(error);
                    timeout = setTimeout(run, 250);
                    return;
                }

                console.error(error);
                setStatus(PaymentStatus.Invalid);
            }
        };
        let timeout = setTimeout(run, 0);

        return () => {
            changed = true;
            clearTimeout(timeout);
        };
    }, [status, signature, amount, rpc, recipient, splToken, reference]);

    // When the status is valid, poll for confirmations until the transaction is finalized
    useEffect(() => {
        if (!(status === PaymentStatus.Valid && signature)) return;
        let changed = false;

        const interval = setInterval(async () => {
            try {
                const response = await rpc.getSignatureStatuses([signature]).send();
                const sigStatus = response.value[0];
                if (!sigStatus) return;
                if (sigStatus.err) throw sigStatus.err;

                if (!changed) {
                    const confirmations = (sigStatus.confirmations || 0) as Confirmations;
                    setConfirmations(confirmations);

                    if (confirmations >= requiredConfirmations || sigStatus.confirmationStatus === 'finalized') {
                        clearInterval(interval);
                        setStatus(PaymentStatus.Finalized);
                    }
                }
            } catch (error) {
                console.log(error);
            }
        }, 250);

        return () => {
            changed = true;
            clearInterval(interval);
        };
    }, [status, signature, rpc, requiredConfirmations]);

    return (
        <PaymentContext.Provider
            value={{
                amount,
                setAmount,
                memo,
                setMemo,
                reference,
                signature,
                submissionError,
                status,
                confirmations,
                progress,
                url,
                reset,
                generate,
            }}
        >
            {children}
        </PaymentContext.Provider>
    );
};

type WalletSigner = NonNullable<ReturnType<typeof useKitTransactionSigner>['signer']>;

/** Build the invoice's transaction and have the connected wallet sign it. */
async function signPayment(
    rpc: Rpc<SolanaRpcApi>,
    url: URL,
    walletAddress: Address,
    signer: WalletSigner,
    isCancelled: () => boolean,
): Promise<SignedPayment> {
    const request = parseURL(url);
    let compiled: ReturnType<typeof compileTransaction>;
    if ('link' in request) {
        compiled = await fetchTransaction(rpc, walletAddress, request.link);
    } else {
        const { recipient, amount, splToken, reference, memo } = request;
        if (!amount) throw new Error('A transfer request needs an amount before it can be paid');

        const instructions = await createTransfer(rpc, signer, { recipient, amount, splToken, reference, memo });
        const { value: latestBlockhash } = await rpc.getLatestBlockhash().send();
        compiled = compileTransaction(
            appendTransactionMessageInstructions(
                instructions,
                setTransactionMessageLifetimeUsingBlockhash(
                    latestBlockhash,
                    setTransactionMessageFeePayer(walletAddress, createTransactionMessage({ version: 0 })),
                ),
            ),
        );
    }
    // Preparation awaits the network; the customer may have cancelled meanwhile.
    if (isCancelled()) throw new InvoiceCancelledError('The invoice was cancelled before signing');
    const [signed] = await signer.modifyAndSignTransactions([compiled]);
    const { lifetimeToken } = getCompiledTransactionMessageDecoder().decode(signed.messageBytes);
    return { wire: getBase64EncodedWireTransaction(signed), blockhash: lifetimeToken };
}

/** Whether a blockhash can no longer land a transaction. */
async function isBlockhashExpired(rpc: Rpc<SolanaRpcApi>, blockhash: string): Promise<boolean> {
    try {
        const { value: isValid } = await rpc
            .isBlockhashValid(blockhash as Blockhash, { commitment: 'processed' })
            .send();
        return !isValid;
    } catch (error) {
        // An unreachable node cannot confirm expiry, so sending continues until RESEND_ATTEMPTS_MAX.
        console.warn('Could not check the blockhash', error);
        return false;
    }
}
