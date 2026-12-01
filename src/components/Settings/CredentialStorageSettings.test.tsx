import { invoke } from '@tauri-apps/api/core';
import { act, render, screen, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { CredentialMoveReport, CredentialStorageStatus } from '../../generated/bindings';
import CredentialStorageSettings from './CredentialStorageSettings';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
const ipc = vi.mocked(invoke);
const status: CredentialStorageStatus = {
  mode: 'auto', target: 'keyring', keyring: { state: 'available' }, filePath: '/test/credentials',
  credentials: [
    { owner: 'Provider A', label: 'API key', location: 'keyring', error: null },
    { owner: 'Server B', label: 'OAuth sign-in', location: 'file', error: null },
    { owner: 'Provider C', label: 'Environment variable', location: null, error: 'Access denied' },
  ], counts: { file: 1, keyring: 1, unreadable: 1 },
};
const report: CredentialMoveReport = {
  target: 'file', moved: 2, failed: 1, results: [
    { owner: 'Provider A', label: 'API key', outcome: 'failed', reason: 'Locked' },
    { owner: 'Server B', label: 'OAuth sign-in', outcome: 'movedOldCopyKept', reason: 'Removal denied' },
    { owner: 'Provider D', label: 'API key', outcome: 'moved' },
    { owner: 'Provider E', label: 'API key', outcome: 'cleared' },
  ],
};
const button = (name: string | RegExp) => screen.getByRole('button', { name });
async function open(overrides: Partial<CredentialStorageStatus> = {}) {
  ipc.mockResolvedValueOnce({ ...status, ...overrides });
  render(<CredentialStorageSettings />);
  await screen.findByRole('radio', { name: 'Automatic' });
  return userEvent.setup();
}

beforeEach(() => {
  ipc.mockReset();
  // Older jsdom versions lack native modal dialog methods.
  HTMLDialogElement.prototype.showModal ??= function () { this.open = true; };
  HTMLDialogElement.prototype.close ??= function () { this.open = false; };
});

describe('Credential storage', () => {
  it('shows store health, path, counts and each credential location or lookup error', async () => {
    await open();
    expect(screen.getByRole('radio', { name: 'Automatic' })).toBeChecked();
    expect(screen.getByText('System keyring: Available')).toBeVisible();
    expect(screen.getByText(status.filePath)).toBeVisible();
    expect(screen.getByText(/System keyring: 1 · CLAI credentials file: 1 · Unknown location: 1/)).toBeVisible();
    const rows = screen.getAllByRole('listitem');
    expect(rows[0]).toHaveTextContent('Provider A — API keySystem keyring');
    expect(rows[1]).toHaveTextContent('Server B — OAuth sign-inCLAI credentials file');
    expect(rows[2]).toHaveTextContent('Access denied');
  });

  it('retries a failed status load and shows an empty inventory', async () => {
    ipc.mockRejectedValueOnce('Could not read settings').mockResolvedValueOnce({ ...status, credentials: [], counts: { keyring: 0, file: 0, unreadable: 0 } });
    render(<CredentialStorageSettings />);
    expect(await screen.findByRole('alert')).toHaveTextContent('Could not read settings');
    await userEvent.click(button('Retry'));
    expect(await screen.findByText('No stored credentials.')).toBeVisible();
  });

  it('cancels without saving or moving', async () => {
    const user = await open();
    await user.click(screen.getByRole('radio', { name: 'File only' }));
    const dialog = within(screen.getByRole('dialog', { name: 'Switch to File only?' }));
    expect(dialog.getByText(/System keyring: 1 · CLAI credentials file: 1/)).toBeVisible();
    await user.click(dialog.getByRole('button', { name: 'Cancel' }));
    expect(screen.getByRole('radio', { name: 'Automatic' })).toBeChecked();
    expect(ipc.mock.calls).toEqual([['credential_storage_status']]);
  });

  it('confirms a switch with zero to move and leaves existing credentials in place', async () => {
    const user = await open({ counts: { ...status.counts, keyring: 0 } });
    await user.click(screen.getByRole('radio', { name: 'File only' }));
    expect(screen.queryByRole('button', { name: /Switch and move/ })).toBeNull();
    ipc.mockResolvedValueOnce({ ...status, mode: 'file' });
    await user.click(button('Switch without moving'));
    expect(screen.getByRole('radio', { name: 'File only' })).toBeChecked();
    expect(screen.getByRole('status')).toHaveTextContent('Existing credentials stay where they are and keep working.');
    expect(ipc.mock.calls.slice(1)).toEqual([['credential_storage_set_mode', { mode: 'file' }]]);
  });

  it('saves before moving, refreshes inventory, and identifies each move outcome', async () => {
    const user = await open();
    await user.click(screen.getByRole('radio', { name: 'File only' }));
    const updated = { ...status, mode: 'file' };
    ipc.mockResolvedValueOnce(updated).mockResolvedValueOnce(report).mockResolvedValueOnce({ ...updated, filePath: '/refreshed' });
    await user.click(button('Switch and move 1 credential'));
    expect(ipc.mock.calls.slice(1)).toEqual([['credential_storage_set_mode', { mode: 'file' }], ['credential_storage_move'], ['credential_storage_status']]);
    expect(screen.getByText('/refreshed')).toBeVisible();
    const results = within(screen.getByRole('region', { name: 'Move results' }));
    expect(results.getByRole('alert')).toHaveTextContent('2 moved to CLAI credentials file · 1 failed');
    const rows = results.getAllByRole('listitem');
    expect(rows[0]).toHaveTextContent('Provider A — API keyStill stored where it was and keeps working. Locked');
    expect(rows[1]).toHaveTextContent('old copy could not be removed. Removal denied');
    expect(rows[2]).toHaveTextContent('Moved.');
    expect(rows[3]).toHaveTextContent('Cleared');
  });

  it('keeps the previous mode when saving fails', async () => {
    const user = await open();
    await user.click(screen.getByRole('radio', { name: 'File only' }));
    ipc.mockRejectedValueOnce('Read-only settings');
    await user.click(button('Switch and move 1 credential'));
    expect(screen.getByRole('alert')).toHaveTextContent('Read-only settings');
    expect(screen.getByRole('radio', { name: 'Automatic' })).toBeChecked();
    expect(ipc.mock.calls.slice(1)).toEqual([['credential_storage_set_mode', { mode: 'file' }]]);
  });

  it.each([['Keyring only', /Saving credentials will fail/], ['Automatic', /New saves will go to the CLAI credentials file/]] as const)('warns before selecting %s with no keyring', async (mode, warning) => {
    const user = await open({ mode: 'file', keyring: { state: 'unavailable', reason: 'No service' } });
    expect(screen.getByText(/Unavailable — No service/)).toBeVisible();
    await user.click(screen.getByRole('radio', { name: mode }));
    expect(screen.getByText(warning)).toBeVisible();
    expect(screen.queryByRole('button', { name: /Switch and move/ })).toBeNull();
  });

  it.each<Partial<CredentialStorageStatus>>([
    { mode: 'file' }, { mode: 'keyring' }, { counts: { ...status.counts, file: 0 } },
    { keyring: { state: 'unavailable', reason: 'No service' } }, { keyring: { state: 'error', message: 'Locked' } },
  ])('hides the automatic move offer when ineligible', async overrides => {
    await open(overrides);
    expect(screen.queryByRole('button', { name: /Move to keyring/ })).toBeNull();
    if (overrides.keyring?.state === 'error') expect(screen.getByText(/Error — Locked/)).toBeVisible();
  });

  it('confirms a direct move, disables controls while busy and refreshes after rejection', async () => {
    const user = await open();
    await user.click(button('Move to keyring (1 credential)'));
    expect(ipc).toHaveBeenCalledTimes(1);
    let rejectMove!: (reason: string) => void;
    const pending = new Promise<never>((_, reject) => { rejectMove = reject; });
    ipc.mockReturnValueOnce(pending).mockResolvedValueOnce(status);
    await user.click(button('Move 1 credential'));
    expect(button('Move 1 credential')).toBeDisabled();
    expect(button('Cancel')).toBeDisabled();
    expect(screen.getByRole('radio', { name: 'Automatic', hidden: true })).toBeDisabled();
    await user.click(button('Move 1 credential'));
    await act(async () => rejectMove('Move interrupted'));
    expect(screen.getByRole('alert')).toHaveTextContent('Move interrupted');
    expect(ipc.mock.calls.slice(1)).toEqual([['credential_storage_move'], ['credential_storage_status']]);
  });
});
