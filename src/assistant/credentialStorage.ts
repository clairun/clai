import { invoke } from '@tauri-apps/api/core';
import type { CredentialMoveReport, CredentialStorageMode, CredentialStorageStatus } from '../generated/bindings';

export function getCredentialStorage(): Promise<CredentialStorageStatus> {
  return invoke('credential_storage_status');
}

export function setCredentialStorageMode(mode: CredentialStorageMode): Promise<CredentialStorageStatus> {
  return invoke('credential_storage_set_mode', { mode });
}

export function moveCredentials(): Promise<CredentialMoveReport> {
  return invoke('credential_storage_move');
}
