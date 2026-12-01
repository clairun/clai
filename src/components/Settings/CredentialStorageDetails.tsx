import type { CredentialCounts, CredentialMoveReport, CredentialMoveResult, CredentialStorageMode, CredentialStorageStatus } from '../../generated/bindings';
import form from './SettingsForm.module.css';
import styles from './CredentialStorageSettings.module.css';

export const modes = {
  auto: ['Automatic', 'Use the system keyring. Use the CLAI credentials file only when no keyring is available.'],
  keyring: ['Keyring only', 'Save only to the system keyring. Saving requires an available keyring.'],
  file: ['File only', 'Always save to the CLAI credentials file.'],
} satisfies Record<CredentialStorageMode, [string, string]>;

export const stores = { file: 'CLAI credentials file', keyring: 'System keyring' };
export const quantity = (n: number) => `${n} credential${n === 1 ? '' : 's'}`;

export function Counts({ counts }: { counts: CredentialCounts }) {
  return <p>System keyring: {counts.keyring} · CLAI credentials file: {counts.file}{counts.unreadable > 0 && ` · Unknown location: ${counts.unreadable}`}</p>;
}

export function StorageDetails({ status }: { status: CredentialStorageStatus }) {
  const { keyring, mode } = status;
  let keyringDescription = 'Available';
  if (keyring.state === 'unavailable') keyringDescription = `Unavailable — ${keyring.reason}`;
  if (keyring.state === 'error') keyringDescription = `Error — ${keyring.message}`;
  let fileReason = 'Saved or moved here in File only mode, or saved when no system keyring was available.';
  if (mode === 'file') fileReason = 'File only mode uses this file.';
  if (mode === 'auto' && keyring.state === 'unavailable') fileReason = 'Automatic uses this file while the system keyring is unavailable.';
  return <>
    <p>System keyring: {keyringDescription}</p>
    <p>CLAI credentials file: <code className={form.code}>{status.filePath}</code></p>
    <h3>Stored credentials</h3>
    <Counts counts={status.counts} />
    {status.credentials.length === 0 ? <p>No stored credentials.</p> : <ul className={styles.list}>
      {status.credentials.map(({ owner, label, location, error }, index) => <li key={`${owner}/${label}/${index}`}>
        <strong>{owner} — {label}</strong><div>{location ? stores[location] : `Unknown location — ${error ?? 'Could not check this credential.'}`}</div>
        {location === 'file' && <small>{fileReason}</small>}
      </li>)}
    </ul>}
  </>;
}

function outcomeText(result: CredentialMoveResult) {
  switch (result.outcome) {
    case 'moved': return 'Moved.';
    case 'cleared': return 'Cleared the old copy.';
    case 'movedOldCopyKept': return `Moved, but the old copy could not be removed. ${result.reason}`;
    case 'failed': return `Still stored where it was and keeps working. ${result.reason}`;
    case 'unchanged': return null;
  }
}

export function MoveResults({ report }: { report: CredentialMoveReport }) {
  return <section aria-label="Move results">
    <h3>Move results</h3>
    <p role={report.failed ? 'alert' : 'status'} className={report.failed ? form.errorBanner : undefined}>
      {report.moved} moved to {stores[report.target]} · {report.failed} failed
    </p>
    <ul className={styles.list}>{report.results.map((result, index) => {
      const description = outcomeText(result);
      return description && <li key={`${result.owner}/${result.label}/${index}`}><strong>{result.owner} — {result.label}</strong><div>{description}</div></li>;
    })}</ul>
  </section>;
}
