import { invoke } from '@tauri-apps/api/core';
import { enqueue, type RemoteMessage } from './input';

/** Held back while only watching. */
export const CONTROLLING = new Set<RemoteMessage['t']>([
  'mouse_move',
  'mouse_delta',
  'mouse_button',
  'scroll',
  'key',
  'text',
  'gamepad',
]);

/** Sends right away if idle; otherwise batches whatever piles up meanwhile. */
export class Outbox {
  private queue: RemoteMessage[] = [];
  private sending = false;

  constructor(private readonly tabId: string) {}

  send(message: RemoteMessage) {
    enqueue(this.queue, message);
    if (!this.sending) void this.flush();
  }

  clear() {
    this.queue = [];
  }

  private async flush() {
    this.sending = true;
    try {
      while (this.queue.length > 0) {
        const messages = this.queue;
        this.queue = [];
        await invoke('remote_send', { tabId: this.tabId, messages });
      }
    } catch {
      // The exit event reports the lost connection.
      this.queue = [];
    } finally {
      this.sending = false;
    }
  }
}
