import { useEffect, useId, useRef } from 'react';
import type { CredentialStorageMode, CredentialStorageStatus } from '../../generated/bindings';
import { useOverlayLayer } from '../../hooks/useOverlayLayer';
import { Counts, modes, quantity, stores } from './CredentialStorageDetails';
import form from './SettingsForm.module.css';
import styles from './CredentialStorageSettings.module.css';

interface Props {
  status: CredentialStorageStatus;
  mode: CredentialStorageMode;
  switching: boolean;
  busy: boolean;
  onCancel: () => void;
  onConfirm: (move: boolean) => void;
}

export function CredentialStorageConfirmation({ status, mode, switching, busy, onCancel, onConfirm }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const titleId = useId();
  useOverlayLayer(true, () => { if (!busy) onCancel(); });
  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);
  const target = mode === 'file' ? 'file' : 'keyring';
  const outside = status.counts[target === 'file' ? 'keyring' : 'file'];
  const unavailable = target === 'keyring' && status.keyring.state !== 'available';
  let warning;
  if (unavailable) {
    if (mode === 'keyring') warning = 'Saving credentials will fail until the system keyring is available.';
    else if (status.keyring.state === 'error') warning = 'CLAI could not check the system keyring. Saving may fail until the error is resolved.';
    else warning = 'New saves will go to the CLAI credentials file while the system keyring is unavailable.';
  }
  return <dialog ref={dialog} aria-labelledby={titleId} className={styles.dialog} onCancel={event => { event.preventDefault(); if (!busy) onCancel(); }}>
    <h3 id={titleId}>{switching ? `Switch to ${modes[mode][0]}?` : 'Move to keyring?'}</h3>
    <Counts counts={status.counts} />
    <p>{quantity(outside)} known to be outside the {stores[target]}.</p>
    {warning && <p className={form.hintWarning}>{warning}</p>}
    <div className={styles.actions}>
      <button autoFocus disabled={busy} className={form.secondaryButton} onClick={onCancel}>Cancel</button>
      {switching && <button disabled={busy} className={form.secondaryButton} onClick={() => onConfirm(false)}>Switch without moving</button>}
      {outside > 0 && !unavailable && <button disabled={busy} className={form.primaryButton} onClick={() => onConfirm(true)}>
        {switching ? 'Switch and move' : 'Move'} {quantity(outside)}
      </button>}
    </div>
    {busy && <p role="status">Working…</p>}
  </dialog>;
}
