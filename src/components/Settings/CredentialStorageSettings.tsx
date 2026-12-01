import { useEffect, useState } from 'react';
import { getCredentialStorage, moveCredentials, setCredentialStorageMode } from '../../assistant/credentialStorage';
import type { CredentialMoveReport, CredentialStorageMode, CredentialStorageStatus } from '../../generated/bindings';
import { CredentialStorageConfirmation } from './CredentialStorageConfirmation';
import { modes, MoveResults, quantity, StorageDetails } from './CredentialStorageDetails';
import form from './SettingsForm.module.css';
import styles from './CredentialStorageSettings.module.css';

export default function CredentialStorageSettings() {
  const [status, setStatus] = useState<CredentialStorageStatus | null>(null);
  const [loadError, setLoadError] = useState('');
  const [attempt, setAttempt] = useState(0);
  const [pending, setPending] = useState<{ mode: CredentialStorageMode; before: CredentialStorageStatus } | null>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const [error, setError] = useState('');
  const [report, setReport] = useState<CredentialMoveReport | null>(null);

  useEffect(() => {
    let active = true;
    getCredentialStorage().then(value => { if (active) setStatus(value); }, reason => {
      if (active) setLoadError(String(reason));
    });
    return () => { active = false; };
  }, [attempt]);

  async function confirm(move: boolean) {
    if (!pending || !status || busy) return;
    setBusy(true);
    setError('');
    setReport(null);
    setMessage('');
    try {
      if (pending.mode !== status.mode) {
        const updated = await setCredentialStorageMode(pending.mode);
        setStatus(updated);
        setMessage(move ? `Switched to ${modes[pending.mode][0]}.` : `Switched to ${modes[pending.mode][0]}. Existing credentials stay where they are and keep working.`);
      }
      if (move) {
        try {
          setReport(await moveCredentials());
        } finally {
          try {
            setStatus(await getCredentialStorage());
          } catch (reason) {
            setStatus(null);
            setLoadError(String(reason));
          }
        }
      }
    } catch (reason) {
      setError(String(reason));
    } finally {
      setBusy(false);
      setPending(null);
    }
  }

  return <div className={styles.page}>
    {message && <p role="status">{message}</p>}
    {error && <p role="alert" className={form.errorBanner}>{error}</p>}
    {report && <MoveResults report={report} />}
    {loadError && <>
      <p role="alert" className={form.errorBanner}>Could not load credential storage. {loadError}</p>
      <button className={form.secondaryButton} disabled={busy} onClick={() => { setLoadError(''); setAttempt(n => n + 1); }}>Retry</button>
    </>}
    {!status && !loadError && <p role="status">Loading credential storage…</p>}
    {status && <>
      <fieldset disabled={busy || pending !== null} className={styles.choices}>
        <legend>Where to save new credentials</legend>
        {(Object.keys(modes) as CredentialStorageMode[]).map(mode => <label key={mode}>
          <input type="radio" name="credential-storage-mode" checked={status.mode === mode} onChange={() => setPending({ mode, before: status })} aria-label={modes[mode][0]} aria-describedby={`credential-mode-${mode}`} />
          <span>{modes[mode][0]}<small id={`credential-mode-${mode}`}>{modes[mode][1]}</small></span>
        </label>)}
      </fieldset>
      <StorageDetails status={status} />
      {status.mode === 'auto' && status.keyring.state === 'available' && status.counts.file > 0 && <button className={form.secondaryButton} disabled={busy || pending !== null} onClick={() => setPending({ mode: 'auto', before: status })}>
        Move to keyring ({quantity(status.counts.file)})
      </button>}
      {pending && <CredentialStorageConfirmation status={pending.before} mode={pending.mode} switching={pending.mode !== pending.before.mode} busy={busy} onCancel={() => setPending(null)} onConfirm={confirm} />}
    </>}
  </div>;
}
