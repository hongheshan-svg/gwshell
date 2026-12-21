// What can go wrong in a remote session, in the user's words.

import type { TFunction } from 'i18next';
import type { TranslationKeys } from '../../i18n';

const ERROR_KEYS: Record<string, TranslationKeys> = {
  wrong_password: 'remote_err_wrong_password',
  too_many_attempts: 'remote_err_too_many_attempts',
  busy: 'remote_err_busy',
  declined: 'remote_err_declined',
  no_answer: 'remote_err_no_answer',
  taken_over: 'remote_err_taken_over',
  idle: 'remote_err_idle',
  watch_refused: 'remote_err_watch_refused',
  watch_full: 'remote_err_watch_full',
  notes_full: 'remote_err_notes_full',
  device_not_found: 'remote_err_not_found',
  lookup_timeout: 'remote_err_lookup',
  host_unverified: 'remote_err_host_unverified',
  not_member: 'remote_err_not_member',
  member_unknown: 'remote_err_member_unknown',
  no_direct_path: 'remote_err_no_direct_path',
  bad_direct_address: 'remote_address_invalid',
  password_required: 'remote_err_password_required',
  clipboard_files_too_large: 'remote_err_clipboard_files',
  no_gamepad_driver: 'remote_err_gamepad_driver',
  no_gamepad_permission: 'remote_err_gamepad_permission',
  no_gamepad_support: 'remote_err_gamepad_support',
  password_not_saved: 'remote_err_password_not_saved',
  being_controlled: 'remote_err_presence_controlled',
  presence_failed: 'remote_err_presence',
  needs_unattended: 'remote_locked_stuck',
  sas_unattended: 'remote_err_sas_unattended',
  sas_forbidden: 'remote_err_sas_forbidden',
  no_silence: 'remote_err_silence',
  shell_disabled: 'remote_err_shell',
  apps_disabled: 'remote_err_apps',
  apps_locked: 'remote_err_apps_locked',
  app_unknown: 'remote_err_app_unknown',
  no_privacy_screen: 'remote_err_privacy',
  wayland_declined: 'remote_err_wayland_declined',
  wayland_timeout: 'remote_err_wayland_timeout',
  wayland_failed: 'remote_err_wayland_failed',
  wayland_pipewire: 'remote_err_wayland_failed',
  wayland_format: 'remote_err_wayland_failed',
  wayland_dmabuf: 'remote_err_wayland_failed',
  wayland_closed: 'remote_err_wayland_closed',
  wayland_no_portal: 'remote_err_wayland_portal',
  wayland_no_pipewire: 'remote_err_wayland_pipewire',
  wayland_no_input: 'remote_err_wayland_input',
  no_decoder: 'remote_err_no_decoder',
  slow_decoder: 'remote_slow_decoder',
  weak_network: 'remote_weak_network',
  mic_denied: 'remote_mic_denied',
  mic_failed: 'remote_mic_failed',
  no_extra_screen_driver: 'remote_extra_screen_missing',
  extra_screen_failed: 'remote_extra_screen_failed',
};

/** The text for an error or notice of a session. */
export function remoteErrorText(t: TFunction, code: string): string {
  if (ERROR_KEYS[code]) return t(ERROR_KEYS[code]);
  // Some carry a reason after a colon, which only the log needs.
  const wayland = code.startsWith('wayland_') ? ERROR_KEYS[code.split(':')[0]] : undefined;
  if (wayland) return t(wayland);
  if (code.startsWith('lookup_failed')) return `${t('remote_err_lookup')} (${code.slice(15)})`;
  if (code.startsWith('power_failed')) return t('remote_err_power', { reason: code.slice(14) });
  if (code.startsWith('resolution_failed')) return t('remote_error_resolution');
  return code;
}
