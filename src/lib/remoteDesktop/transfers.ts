// File transfers of one remote session. They live outside React and outlast a
// broken connection: what was running continues once it is back.

import { Channel, invoke } from '@tauri-apps/api/core';

export type Conflict = 'replace' | 'keep_both' | 'skip';

type Job =
  | { kind: 'upload'; localPath: string; remoteDir: string; conflict: Conflict }
  | { kind: 'download'; remotePath: string; localPath: string }
  /** `into` is a folder made for this download. */
  | { kind: 'download_dir'; remotePath: string; into: string };

export interface Transfer {
  id: string;
  name: string;
  upload: boolean;
  done: number;
  total: number | null;
  /** Bytes per second. */
  speed: number;
  status: 'waiting' | 'running' | 'paused' | 'finished' | 'failed';
  error?: string;
  /** Where a download ends up here. */
  savedTo?: string;
}

interface Entry extends Transfer {
  job: Job;
}

/** A free name such as "report (2).txt", ignoring case as most systems do. */
export function freeName(name: string, taken: Iterable<string>): string {
  const used = new Set([...taken].map((n) => n.toLowerCase()));
  if (!used.has(name.toLowerCase())) return name;
  const dot = name.lastIndexOf('.');
  const [stem, extension] = dot > 0 ? [name.slice(0, dot), name.slice(dot)] : [name, ''];
  for (let n = 1; ; n += 1) {
    const candidate = `${stem} (${n})${extension}`;
    if (!used.has(candidate.toLowerCase())) return candidate;
  }
}

/** Speed over the last few seconds, from samples of time and bytes. */
export function speedOf(samples: { at: number; done: number }[]): number {
  const [first, last] = [samples[0], samples[samples.length - 1]];
  if (!first || !last || last.at <= first.at) return 0;
  return Math.max(0, ((last.done - first.done) * 1000) / (last.at - first.at));
}

const SPEED_WINDOW_MS = 3000;
const REPORT_EVERY_MS = 200;

export class Transfers {
  private entries: Entry[] = [];
  private view: Transfer[] = [];
  private readonly subscribers = new Set<() => void>();
  private running = false;

  constructor(
    private readonly tabId: string,
    private readonly connected: () => boolean,
    private readonly onFinished: (transfer: Transfer) => void = () => {},
  ) {}

  subscribe = (notify: () => void) => {
    this.subscribers.add(notify);
    return () => {
      this.subscribers.delete(notify);
    };
  };

  snapshot = () => this.view;

  private changed() {
    this.view = this.entries.map(({ job: _job, ...transfer }) => transfer);
    this.subscribers.forEach((notify) => notify());
  }

  private patch(id: string, change: Partial<Entry>) {
    this.entries = this.entries.map((e) => (e.id === id ? { ...e, ...change } : e));
    this.changed();
  }

  add(name: string, job: Job) {
    const entry: Entry = {
      id: crypto.randomUUID(),
      name,
      upload: job.kind === 'upload',
      done: 0,
      total: null,
      speed: 0,
      status: 'waiting',
      savedTo:
        job.kind === 'upload' ? undefined : job.kind === 'download' ? job.localPath : job.into,
      job,
    };
    this.entries = [...this.entries, entry];
    this.changed();
    void this.pump();
  }

  pause(id: string) {
    const entry = this.entries.find((e) => e.id === id);
    if (entry?.status === 'waiting') this.patch(id, { status: 'paused' });
    else void invoke('remote_file_stop', { tabId: this.tabId, transferId: id, keep: true });
  }

  resume(id: string) {
    this.patch(id, { status: 'waiting', error: undefined });
    void this.pump();
  }

  pauseAll() {
    // Those waiting first, or the next one would start right away.
    const active = this.entries.filter((e) => e.status === 'waiting' || e.status === 'running');
    active.sort((a, b) => Number(a.status === 'running') - Number(b.status === 'running'));
    active.forEach((e) => this.pause(e.id));
  }

  resumeAll() {
    for (const { id, status } of this.entries) {
      if (status === 'paused' || status === 'failed') this.resume(id);
    }
  }

  /** Cancel it, or take a finished one off the list. */
  async remove(id: string) {
    const entry = this.entries.find((e) => e.id === id);
    if (!entry) return;
    const { tabId } = this;
    if (entry.status !== 'running') {
      this.entries = this.entries.filter((e) => e.id !== id);
      this.changed();
    }
    // Also clears what a paused or failed one left behind.
    if (entry.status !== 'finished') {
      await invoke('remote_file_stop', { tabId, transferId: id, keep: false });
    }
  }

  clearFinished() {
    this.entries = this.entries.filter((e) => e.status !== 'finished');
    this.changed();
  }

  /** One at a time: side by side they would only compete with the video. */
  async pump() {
    if (this.running) return;
    this.running = true;
    try {
      for (;;) {
        const next = this.entries.find((e) => e.status === 'waiting');
        if (!next || !this.connected()) return;
        await this.run(next);
      }
    } finally {
      this.running = false;
    }
  }

  private async run({ id, job, name }: Entry) {
    this.patch(id, { status: 'running', speed: 0, error: undefined });
    let samples: { at: number; done: number }[] = [];
    let reported = 0;
    let started = false;
    const progress = new Channel<[number, number | null]>();
    progress.onmessage = ([done, total]) => {
      started = true;
      const at = performance.now();
      samples = [...samples.filter((s) => at - s.at < SPEED_WINDOW_MS), { at, done }];
      if (at - reported < REPORT_EVERY_MS && done !== total) return;
      reported = at;
      this.patch(id, { done, total, speed: speedOf(samples) });
    };
    const common = { tabId: this.tabId, transferId: id, progress };
    try {
      if (job.kind === 'upload') {
        const { localPath, remoteDir, conflict } = job;
        await invoke('remote_file_upload', { ...common, localPath, remoteDir, name, conflict });
      } else if (job.kind === 'download') {
        const { remotePath, localPath } = job;
        await invoke('remote_file_download', { ...common, remotePath, localPath });
      } else {
        const { remotePath, into } = job;
        await invoke('remote_dir_download', { ...common, remotePath, into });
      }
      this.patch(id, { status: 'finished', speed: 0 });
      const finished = this.view.find((x) => x.id === id);
      if (finished) this.onFinished(finished);
    } catch (e) {
      const error = String(e);
      if (error === 'cancelled') {
        this.entries = this.entries.filter((entry) => entry.id !== id);
        this.changed();
        return;
      }
      // What already made it there counts as this transfer's own work now,
      // not as something else with the same name.
      const retry: Job =
        started && job.kind === 'upload' && job.conflict === 'keep_both'
          ? { ...job, conflict: 'skip' }
          : job;
      if (error === 'connection_lost' || error === 'not connected') {
        this.patch(id, { status: 'waiting', speed: 0, job: retry });
        // Until the session says so, it may still look connected.
        await new Promise((done) => setTimeout(done, 2000));
      } else if (error === 'paused') {
        this.patch(id, { status: 'paused', speed: 0, job: retry });
      } else {
        this.patch(id, { status: 'failed', speed: 0, error, job: retry });
      }
    }
  }
}
