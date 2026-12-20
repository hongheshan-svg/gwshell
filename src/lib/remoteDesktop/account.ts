import type { TranslationKeys } from '../../i18n';
import { deviceErrorKey } from './devices';

/** A computer of the account, as the login server lists it: only a hint. */
export interface Candidate {
  endpoint: string;
  name: string;
}

const ERRORS: Record<string, TranslationKeys> = {
  codes_differ: 'remote_account_err_differ',
  login_not_configured: 'remote_account_err_not_configured',
  login_expired: 'remote_account_err_expired',
  login_signed_out: 'remote_account_err_signed_out',
  login_denied: 'remote_account_err_denied',
  login_timeout: 'remote_account_err_timeout',
  login_busy: 'remote_account_err_busy',
  login_not_found: 'remote_account_err_not_found',
  login_bad_reply: 'remote_account_err_bad_reply',
  bad_server_address: 'remote_servers_bad',
};

/** The text for an error of the backend: the account's own, else the devices'. */
export function accountErrorKey(error: string): TranslationKeys | null {
  const code = error.split(':')[0] ?? error;
  if (code === 'login_unreachable') return 'remote_account_err_unreachable';
  return ERRORS[code] ?? deviceErrorKey(error);
}

/** A short part of an endpoint id, in groups, to tell computers of one name apart. */
export function shortId(endpoint: string): string {
  return (endpoint.slice(0, 16).match(/.{1,4}/g) ?? []).join(' ');
}
