/** What `remote_dim_status` answers. */
export interface DimStatus {
  supported: boolean;
  enabled: boolean;
}

/** Only where it can work, and nothing at all otherwise: no nagging. */
export function showDimRow(status: DimStatus | null): boolean {
  return status?.supported === true;
}
