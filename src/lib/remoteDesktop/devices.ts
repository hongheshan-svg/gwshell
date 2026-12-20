import type { TranslationKeys } from '../../i18n';

/** What the host of a saved device of "My devices" starts with. */
export const MEMBER_PREFIX = 'member:';

/** The group the backend puts them in, shown in the user's language. */
export const MEMBER_GROUP = 'My devices';

/** Digits in a pairing code: the device code, then a secret good once. */
export const PAIRING_DIGITS = 20;

export interface Device {
  member: string;
  name: string;
  code: string;
  added_at: number;
  /** The name of the device that took it in. */
  added_by: string;
  me: boolean;
  last_seen: number | null;
}

export function isMemberHost(host: string | null | undefined): boolean {
  return typeof host === 'string' && host.startsWith(MEMBER_PREFIX);
}

/** Only the digits, as many as a code has: spaces and dashes are ignored. */
export function pairingDigits(input: string): string {
  return input.replace(/\D/g, '').slice(0, PAIRING_DIGITS);
}

/** Four digits at a time, as they are read out. */
export function groupPairing(input: string): string {
  return (pairingDigits(input).match(/.{1,4}/g) ?? []).join(' ');
}

export function pairingComplete(input: string): boolean {
  return pairingDigits(input).length === PAIRING_DIGITS;
}

/** The devices that this one took in: they may be as untrustworthy as it is. */
export function addedBy(devices: Device[], name: string): Device[] {
  return devices.filter((device) => !device.me && device.added_by === name);
}

const ERRORS: Record<string, TranslationKeys> = {
  wrong_secret: 'remote_devices_err_wrong_secret',
  pairing_void: 'remote_devices_err_pairing_void',
  pairing_busy: 'remote_devices_err_pairing_busy',
  declined: 'remote_devices_err_declined',
  already_in_group: 'remote_devices_err_already_in_group',
  group_full: 'remote_devices_err_group_full',
  group_invalid: 'remote_devices_err_group_invalid',
  pairing_code_invalid: 'remote_devices_err_code_invalid',
  host_unverified: 'remote_err_host_unverified',
  no_keyring: 'remote_devices_err_no_keyring',
  pairing_service: 'remote_devices_err_service',
  pairing_self: 'remote_devices_err_self',
  being_controlled: 'remote_host_guarded',
  device_not_found: 'remote_err_not_found',
  lookup_timeout: 'remote_err_lookup',
  member_unknown: 'remote_err_member_unknown',
  not_in_group: 'remote_devices_err_not_in_group',
};

/** The text for an error of the backend, if it is a known one. */
export function deviceErrorKey(error: string): TranslationKeys | null {
  return ERRORS[error] ?? null;
}
