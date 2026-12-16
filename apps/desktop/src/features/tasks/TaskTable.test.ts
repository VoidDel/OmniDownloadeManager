import { describe, expect, it } from 'vitest';

import type { Task } from '../../lib/types';
import { doubleClickAction } from './TaskTable';

const task = (kind: Task['kind'], status: Task['status']) => ({ kind, status });

describe('doubleClickAction', () => {
  it('toggles pause and resume for active and paused downloads across lists', () => {
    for (const filter of ['active', 'all', 'torrent', 'cat:video'] as const) {
      expect(doubleClickAction(task('http', 'downloading'), filter, false)).toBe('pause');
      expect(doubleClickAction(task('http', 'probing'), filter, false)).toBe('pause');
      expect(doubleClickAction(task('torrent', 'queued'), filter, false)).toBe('pause');
      expect(doubleClickAction(task('http', 'paused'), filter, false)).toBe('resume');
      expect(doubleClickAction(task('torrent', 'failed'), filter, false)).toBe('resume');
    }
  });

  it('toggles stop seeding and start seeding for torrents in the torrent and all lists', () => {
    for (const filter of ['torrent', 'all'] as const) {
      expect(doubleClickAction(task('torrent', 'seeding'), filter, false)).toBe('pause');
      expect(doubleClickAction(task('torrent', 'completed'), filter, false)).toBe('seed');
      // Missing torrent files fall through to open (which prompts to redownload).
      expect(doubleClickAction(task('torrent', 'completed'), filter, true)).toBe('open');
    }
    // Non-torrent completed tasks still open in the all list.
    expect(doubleClickAction(task('http', 'completed'), 'all', false)).toBe('open');
    expect(doubleClickAction(task('ftp', 'completed'), 'all', false)).toBe('open');
  });

  it('opens finished and seeding files in the completed list', () => {
    expect(doubleClickAction(task('http', 'completed'), 'done', false)).toBe('open');
    expect(doubleClickAction(task('torrent', 'completed'), 'done', false)).toBe('open');
    expect(doubleClickAction(task('torrent', 'seeding'), 'done', false)).toBe('open');
  });

  it('restores tasks in the recycle bin', () => {
    expect(doubleClickAction(task('http', 'removed'), 'trash', false)).toBe('restore');
    expect(doubleClickAction(task('torrent', 'removed'), 'trash', false)).toBe('restore');
  });
});
