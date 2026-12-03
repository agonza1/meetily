import React, { useEffect, useState } from 'react';
import { afterAll, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import type { MeetingMetadata } from '../../src/services/indexedDBService';

const paths = [
  'next/navigation', '@tauri-apps/api/core', '@tauri-apps/api/event', 'sonner',
  '../../src/contexts/ConfigContext', '../../src/contexts/RecordingStateContext',
  '../../src/components/Sidebar/SidebarProvider', '../../src/hooks/useRecordingStop',
  '../../src/services/indexedDBService', '../../src/lib/summary-language-preferences',
  '../../src/hooks/usePaginatedTranscripts', '../../src/app/meeting-details/page-content',
  '../../src/lib/analytics',
];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const meeting = { id: 'saved-meeting', title: 'Synthetic meeting' };
const transcripts = [{ text: 'Synthetic transcript' }];
const pagination = { metadata: meeting, transcripts, isLoading: false };
const receipt = { recordingId: 'old-recording', meetingId: meeting.id };
let receipts: { recordingId: string; meetingId: string | null }[];
let autoSummary: boolean;
let active: boolean;
let pinned: string | null;
let loseAck: boolean;
let search: URLSearchParams;
let viewMeeting: () => void;
let lookupRecordingName: () => string | Promise<string> = () => 'Synthetic current recording';
const listeners = new Map<string, (event?: { payload: unknown }) => void>();
const push = mock((_url: string) => {});
const router = { push };
const refetch = mock(async () => {});
const setCurrentMeeting = () => {};
const legacyStop = mock(() => {});
const recover = mock(async (_id: string, _options?: { requireCommit: boolean }) => {});
const recovery = originals[8][1].indexedDBService as typeof import('../../src/services/indexedDBService').indexedDBService;
const pinLanguage = mock(async (_id: string) => pinned);
const detectLanguage = mock(async (_id: string, _texts: string[]) => {});
const success = mock((_message: string, options: { action: { onClick: () => void } }) => {
  viewMeeting = options.action.onClick;
});
const failure = mock(() => {});
const invoke = mock(async (cmd: string, args?: { recordingId: string }) => {
  switch (cmd) {
    case 'native_call_end_completions': return [...receipts];
    case 'acknowledge_native_call_end':
      if (loseAck) { loseAck = false; throw new Error('Synthetic lost acknowledgment'); }
      receipts = receipts.filter(row => row.recordingId !== args?.recordingId);
      return;
    case 'get_recording_state': return { is_recording: active };
    case 'get_recording_meeting_name': return lookupRecordingName();
    case 'get_meeting_folder_path': return '/synthetic/current';
    case 'api_get_meeting': return { transcripts };
    case 'api_get_summary': return { status: 'idle', data: null };
    case 'chatgpt_plan_status': return null;
    case 'api_get_model_config': return { provider: 'ollama', model: 'synthetic' };
    default: throw new Error(`Unexpected IPC: ${cmd}`);
  }
});
mock.module('next/navigation', () => ({ useRouter: () => router, useSearchParams: () => search }));
mock.module('@tauri-apps/api/core', () => ({ ...originals[1][1], invoke, isTauri: () => true }));
mock.module('@tauri-apps/api/event', () => ({ ...originals[2][1], listen: async (event: string, callback: (event?: { payload: unknown }) => void) => {
  listeners.set(event, callback);
  return () => { listeners.delete(event); };
} }));
mock.module('sonner', () => ({ toast: { success, error: failure } }));
mock.module('../../src/lib/analytics', () => ({ default: { trackPageView: () => {} } }));
mock.module('../../src/contexts/ConfigContext', () => ({ useConfig: () => ({ isAutoSummary: autoSummary }) }));
mock.module('../../src/contexts/RecordingStateContext', () => ({
  ...originals[5][1], useRecordingState: () => ({ isStartingRecording: false, isProcessing: false, isSaving: false }),
}));
mock.module('../../src/components/Sidebar/SidebarProvider', () => ({ useSidebar: () => ({ refetchMeetings: refetch, setCurrentMeeting }) }));
mock.module('../../src/hooks/useRecordingStop', () => ({ useRecordingStop: () => ({ handleRecordingStop: legacyStop }) }));
mock.module('../../src/services/indexedDBService', () => ({ indexedDBService: {
  markMeetingSaved: recover,
  init: recovery.init.bind(recovery),
  saveMeetingMetadata: recovery.saveMeetingMetadata.bind(recovery),
  getMeetingMetadata: recovery.getMeetingMetadata.bind(recovery),
  updateMeetingFolder: recovery.updateMeetingFolder.bind(recovery),
} }));
mock.module('../../src/lib/summary-language-preferences', () => ({ applyPinnedSummaryLanguageToMeeting: pinLanguage, detectAndCacheSummaryLanguage: detectLanguage }));
mock.module('../../src/hooks/usePaginatedTranscripts', () => ({ usePaginatedTranscripts: () => {
  const [loading, setLoading] = useState(true);
  useEffect(() => { setLoading(false); }, []);
  return { ...pagination, isLoading: loading };
} }));
mock.module('../../src/app/meeting-details/page-content', () => ({
  default: ({ shouldAutoGenerate }: { shouldAutoGenerate: boolean }) => <output data-auto={shouldAutoGenerate} />,
}));

const { RecordingPostProcessingProvider } = await import('../../src/contexts/RecordingPostProcessingProvider');
const { TranscriptProvider } = await import('../../src/contexts/TranscriptContext');
const { default: MeetingDetails } = await import('../../src/app/meeting-details/page');

for (const scenario of ['on', 'off', 'newer recording'] as const) {
  test(`native completion follow-up: ${scenario}`, async () => {
    for (const fn of [invoke, push, refetch, success, legacyStop, recover, pinLanguage, detectLanguage]) fn.mockClear();
    receipts = [receipt];
    autoSummary = scenario === 'on';
    active = scenario === 'newer recording';
    pinned = autoSummary ? null : 'en';
    loseAck = autoSummary;
    const win = Object.assign(new EventTarget(), { sessionStorage: { removeItem: mock(() => {}) } });
    const doc = Object.assign(new EventTarget(), { hidden: autoSummary });
    const globals = Object.getOwnPropertyDescriptors(globalThis);
    for (const [key, value] of Object.entries({ window: win, document: doc, sessionStorage: win.sessionStorage })) {
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    let renderer: ReactTestRenderer | undefined;
    try {
      await act(async () => { renderer = create(<RecordingPostProcessingProvider>{null}</RecordingPostProcessingProvider>); });
      if (autoSummary) {
        expect(push).not.toHaveBeenCalled();
        expect(receipts).toEqual([receipt]);
        doc.hidden = false;
        await act(async () => { doc.dispatchEvent(new Event('visibilitychange')); });
      }
      await act(async () => { listeners.get('native-call-end-completed')?.(); win.dispatchEvent(new Event('focus')); });
      expect(receipts).toEqual([]);
      expect(success).toHaveBeenCalledTimes(1);
      expect(recover.mock.calls).toEqual([['meeting-old-recording', { requireCommit: true }]]);
      expect(win.sessionStorage.removeItem).not.toHaveBeenCalled();
      expect(legacyStop).not.toHaveBeenCalled();
      expect(pinLanguage.mock.calls).toEqual([[meeting.id]]);
      expect(detectLanguage.mock.calls).toEqual(autoSummary ? [[meeting.id, ['Synthetic transcript']]] : []);
      if (active) {
        expect(push).not.toHaveBeenCalled();
        viewMeeting();
      }
      expect(push.mock.calls).toEqual([['/meeting-details?id=saved-meeting&source=recording']]);
      search = new URL(push.mock.calls[0][0], 'https://synthetic.invalid').searchParams;
      await act(async () => { renderer!.update(<MeetingDetails />); });
      expect(renderer!.root.findByType('output').props['data-auto']).toBe(autoSummary);
      expect(invoke.mock.calls.filter(([cmd]) => cmd === 'api_get_model_config')).toHaveLength(autoSummary ? 1 : 0);
      expect(invoke.mock.calls.some(([cmd]) => ['api_save_transcript', 'api_process_transcript'].includes(cmd))).toBe(false);
      viewMeeting();
      expect(push).toHaveBeenLastCalledWith('/meeting-details?id=saved-meeting');
    } finally {
      if (renderer) await act(async () => { renderer!.unmount(); });
      for (const key of ['window', 'document', 'sessionStorage']) {
        if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
        else Reflect.deleteProperty(globalThis, key);
      }
    }
  });
}

function recoveryDatabase(...initial: MeetingMetadata[]) {
  const rows = new Map(initial.map(row => [row.meetingId, structuredClone(row)]));
  const transactions: (() => void)[] = [];
  let holdNextWrite = false;
  let finishWrite: ((commit: boolean) => void) | undefined;
  let failNextRead = false;
  const runNext = () => {
    transactions[0]();
  };
  const advance = () => {
    transactions.shift();
    if (transactions.length) queueMicrotask(runNext);
  };
  const db = {
    transaction(_stores: string[], mode: IDBTransactionMode) {
      const requests: (() => void)[] = [];
      const staged = new Map<string, MeetingMetadata>();
      const hold = mode === 'readwrite' && holdNextWrite;
      if (hold) holdNextWrite = false;
      const request = <T,>(operation: () => T) => {
        const result = { result: undefined as T | undefined, onsuccess: () => {} };
        requests.push(() => {
          result.result = operation();
          result.onsuccess();
        });
        return result;
      };
      const tx = {
        oncomplete: () => {},
        onabort: () => {},
        objectStore: () => ({
          get: (id: string) => {
            if (failNextRead) {
              failNextRead = false;
              throw new Error('Synthetic IndexedDB read failure');
            }
            return request(() => structuredClone(rows.get(id)));
          },
          getAll: () => request(() => structuredClone([...rows.values()])),
          put: (row: MeetingMetadata) => {
            if (mode !== 'readwrite') throw new Error('Read-only transaction');
            const snapshot = structuredClone(row);
            return request(() => staged.set(snapshot.meetingId, snapshot));
          },
        }),
      };
      // A get success handler can queue a put within its transaction, ahead of
      // other writers. A new transaction would queue behind those writers.
      transactions.push(() => {
        for (const run of requests) run();
        const finish = (commit: boolean) => {
          if (commit) {
            for (const [id, row] of staged) rows.set(id, row);
            tx.oncomplete();
          } else {
            tx.onabort();
          }
          advance();
        };
        if (hold) finishWrite = finish;
        else finish(true);
      });
      if (transactions.length === 1) queueMicrotask(runNext);
      return tx;
    },
  };
  return {
    db, rows,
    failNextRead: () => { failNextRead = true; },
    holdNextWrite: () => { holdNextWrite = true; },
    finishWrite: (commit: boolean) => {
      const finish = finishWrite!;
      finishWrite = undefined;
      finish(commit);
    },
  };
}

test('native completion retains the receipt until its recovery marker commits', async () => {
  for (const fn of [invoke, push, refetch, success, failure, pinLanguage, detectLanguage]) fn.mockClear();
  receipts = [receipt];
  active = false;
  pinned = 'en';
  loseAck = false;
  const stopped: MeetingMetadata = {
    meetingId: 'meeting-old-recording', title: 'Synthetic stopped recording',
    startTime: 1, lastUpdated: 2, transcriptCount: 3, savedToSQLite: false,
  };
  const database = recoveryDatabase(stopped);
  const previousDB = Reflect.get(recovery, 'db');
  Reflect.set(recovery, 'db', database.db);
  recover.mockImplementation(recovery.markMeetingSaved.bind(recovery));
  const timers = new Set<() => void>();
  const win = Object.assign(new EventTarget(), {
    setTimeout: (fn: () => void) => { timers.add(fn); return fn; },
    clearTimeout: (fn: () => void) => { timers.delete(fn); },
  });
  const globals = Object.getOwnPropertyDescriptors(globalThis);
  const doc = Object.assign(new EventTarget(), { hidden: false });
  for (const [key, value] of Object.entries({ window: win, document: doc })) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }
  let renderer: ReactTestRenderer | undefined;
  const acknowledgments = () => invoke.mock.calls.filter(([cmd]) => cmd === 'acknowledge_native_call_end');
  const expectPending = () => {
    expect(receipts).toEqual([receipt]);
    expect(acknowledgments()).not.toContainEqual(['acknowledge_native_call_end', { recordingId: receipt.recordingId }]);
    for (const fn of [success, push, refetch, pinLanguage, detectLanguage]) expect(fn).not.toHaveBeenCalled();
  };
  try {
    database.holdNextWrite();
    await act(async () => { renderer = create(<RecordingPostProcessingProvider>{null}</RecordingPostProcessingProvider>); });
    expectPending();
    await act(async () => { database.finishWrite(false); });
    expectPending();
    expect(failure).not.toHaveBeenCalled();
    expect(await recovery.getAllMeetings()).toEqual([stopped]);

    expect(timers.size).toBe(1);
    database.holdNextWrite();
    const failed = { recordingId: 'newer-recording', meetingId: null };
    receipts.push(failed);
    await act(async () => { for (const retry of [...timers]) { timers.delete(retry); retry(); } });
    await act(async () => { database.finishWrite(false); });
    expect(failure).toHaveBeenCalledTimes(1);
    expectPending();
    expect(timers.size).toBe(0);

    database.holdNextWrite();
    await act(async () => { win.dispatchEvent(new Event('focus')); });
    expectPending();
    await act(async () => { database.finishWrite(true); });
    await act(async () => { win.dispatchEvent(new Event('focus')); });
    expect(receipts).toEqual([]);
    expect(acknowledgments()).toEqual([failed, receipt].map(({ recordingId }) => ['acknowledge_native_call_end', { recordingId }]));
    expect(database.rows.get(stopped.meetingId)).toMatchObject({ savedToSQLite: true });
    expect(await recovery.getAllMeetings()).toEqual([]);
    for (const fn of [success, push, refetch, pinLanguage]) expect(fn).toHaveBeenCalledTimes(1);
    expect(invoke.mock.calls.some(([cmd]) => ['api_save_transcript', 'api_process_transcript'].includes(cmd))).toBe(false);

    receipts = [{ recordingId: 'pending-at-unmount', meetingId: 'another-saved-meeting' }];
    database.failNextRead();
    await act(async () => { listeners.get('native-call-end-completed')?.(); });
    expect(timers.size).toBe(1);
  } finally {
    if (renderer) await act(async () => { renderer!.unmount(); });
    recover.mockImplementation(async () => {});
    Reflect.set(recovery, 'db', previousDB);
    for (const key of ['window', 'document']) {
      if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
  expect(timers.size).toBe(0);
});

for (const order of ['delayed start', 'completion before start', 'initialized first', 'failed save during delayed start'] as const) {
  test(`native completion with ${order}`, async () => {
    for (const fn of [invoke, success, failure]) fn.mockClear();
    receipts = [];
    active = false;
    pinned = 'en';
    loseAck = false;
    const saved = order !== 'failed save during delayed start';
    const completion = { ...receipt, meetingId: saved ? receipt.meetingId : null };
    const id = `meeting-${receipt.recordingId}`;
    const other: MeetingMetadata = {
      meetingId: 'meeting-other', title: 'Unrelated recovery',
      startTime: 1, lastUpdated: 2, transcriptCount: 3, savedToSQLite: false,
    };
    const database = recoveryDatabase(other);
    const previousDB = Reflect.get(recovery, 'db');
    Reflect.set(recovery, 'db', database.db);
    recover.mockImplementation(recovery.markMeetingSaved.bind(recovery));
    let finishLookup!: (name: string) => void;
    const name = new Promise<string>(resolve => { finishLookup = resolve; });
    lookupRecordingName = () => name;
    const win = new EventTarget();
    const doc = Object.assign(new EventTarget(), { hidden: true });
    const sessionStorage = { setItem: mock(() => {}) };
    const globals = Object.getOwnPropertyDescriptors(globalThis);
    for (const [key, value] of Object.entries({ window: win, document: doc, sessionStorage })) {
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    const start = () => listeners.get('recording-started')!({ payload: { automatic_call_id: receipt.recordingId } });
    const acknowledgments = () => invoke.mock.calls.filter(([cmd]) => cmd === 'acknowledge_native_call_end');
    let renderer: ReactTestRenderer | undefined;
    try {
      await act(async () => {
        renderer = create(<TranscriptProvider><RecordingPostProcessingProvider>{null}</RecordingPostProcessingProvider></TranscriptProvider>);
      });
      if (order !== 'completion before start') {
        await act(async () => { start(); });
        expect(sessionStorage.setItem).toHaveBeenCalledWith('indexeddb_current_meeting_id', id);
        expect(invoke).toHaveBeenCalledWith('get_recording_meeting_name');
      }
      if (order === 'initialized first') await act(async () => { finishLookup('Synthetic delayed title'); });
      const initialized = database.rows.get(id);
      if (order === 'initialized first') expect(initialized).toMatchObject({ savedToSQLite: false });
      else expect(initialized).toBeUndefined();
      receipts = [completion];
      await act(async () => { listeners.get('native-call-end-completed')!(); });
      expect(acknowledgments()).toEqual([]);
      doc.hidden = false;
      await act(async () => { doc.dispatchEvent(new Event('visibilitychange')); });
      expect(receipts).toEqual([]);
      expect(acknowledgments()).toEqual([['acknowledge_native_call_end', { recordingId: receipt.recordingId }]]);

      if (order === 'completion before start') await act(async () => { start(); });
      if (order !== 'initialized first') await act(async () => { finishLookup('Synthetic delayed title'); });
      await act(async () => { win.dispatchEvent(new Event('focus')); });
      const unsaved = await recovery.getAllMeetings();
      if (saved) {
        expect(unsaved).toEqual([other]);
        expect(database.rows.get(id)).toMatchObject({ savedToSQLite: true });
        if (initialized) expect(database.rows.get(id)).toEqual({
          ...initialized, savedToSQLite: true, lastUpdated: expect.any(Number),
        });
      } else {
        expect(unsaved).toEqual([expect.objectContaining({
          meetingId: id, title: 'Synthetic delayed title', folderPath: '/synthetic/current',
          transcriptCount: 0, savedToSQLite: false,
        }), other]);
      }
      expect(acknowledgments()).toHaveLength(1);
      expect(success).toHaveBeenCalledTimes(saved ? 1 : 0);
      expect(failure).toHaveBeenCalledTimes(saved ? 0 : 1);
    } finally {
      if (renderer) await act(async () => { renderer!.unmount(); });
      lookupRecordingName = () => 'Synthetic current recording';
      recover.mockImplementation(async () => {});
      Reflect.set(recovery, 'db', previousDB);
      for (const key of ['window', 'document', 'sessionStorage']) {
        if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
        else Reflect.deleteProperty(globalThis, key);
      }
    }
  });
}

test('strict recovery marker rejects init, read and abort failures before committing a missing marker', async () => {
  const service = new (recovery.constructor as new () => typeof recovery)();
  const database = recoveryDatabase();
  const previous = Object.getOwnPropertyDescriptor(globalThis, 'indexedDB');
  let failOpen = true;
  Object.defineProperty(globalThis, 'indexedDB', { configurable: true, value: { open: () => {
    if (failOpen) throw new Error('Synthetic IndexedDB init failure');
    const request = { result: database.db, onsuccess: () => {} };
    queueMicrotask(() => request.onsuccess());
    return request;
  } } });
  const mark = () => service.markMeetingSaved('meeting-absent', { requireCommit: true });
  try {
    await expect(mark()).rejects.toThrow('Synthetic IndexedDB init failure');
    failOpen = false;
    database.failNextRead();
    await expect(mark()).rejects.toThrow('Synthetic IndexedDB read failure');
    await service.markMeetingSaved('meeting-absent');
    expect(database.rows.size).toBe(0);
    database.holdNextWrite();
    const pending = mark();
    await Promise.resolve();
    expect(database.rows.size).toBe(0);
    database.finishWrite(false);
    await expect(pending).rejects.toThrow('Meeting metadata transaction aborted');
    expect(database.rows.size).toBe(0);
    await mark();
    expect([...database.rows.values()]).toEqual([expect.objectContaining({
      meetingId: 'meeting-absent', savedToSQLite: true, lastUpdated: expect.any(Number),
    })]);
    expect(await service.getAllMeetings()).toEqual([]);
  } finally {
    if (previous) Object.defineProperty(globalThis, 'indexedDB', previous);
    else Reflect.deleteProperty(globalThis, 'indexedDB');
  }
});

for (const first of ['stop folder', 'saved marker'] as const) {
  test(`recovery metadata preserves both updates: ${first} first`, async () => {
    const stopped: MeetingMetadata = {
      meetingId: 'meeting-old-recording', title: 'Synthetic stopped recording',
      startTime: 1, lastUpdated: 2, transcriptCount: 3, savedToSQLite: false,
    };
    const { db, rows } = recoveryDatabase(stopped);
    const previousDB = Reflect.get(recovery, 'db');
    const session = Object.getOwnPropertyDescriptor(globalThis, 'sessionStorage');
    Reflect.set(recovery, 'db', db);
    Object.defineProperty(globalThis, 'sessionStorage', { configurable: true, value: { setItem: () => {} } });
    let renderer: ReactTestRenderer | undefined;
    const emit = (event: string, payload: unknown) => listeners.get(event)!({ payload });
    try {
      await act(async () => { renderer = create(<TranscriptProvider>{null}</TranscriptProvider>); });
      await act(async () => { emit('recording-started', { automatic_call_id: 'current' }); });
      const other = rows.get('meeting-current')!;
      expect(other.folderPath).toBe('/synthetic/current');

      const folder = '/synthetic/stopped';
      const nativeStop = (id: string | null, path = folder) => emit('recording-stopped', {
        message: 'Recording stopped', saved_natively: true, automatic_call_id: id, folder_path: path,
      });
      // A native SQLite save failure still records the exact folder for recovery.
      await act(async () => { nativeStop('old-recording', '/synthetic/recoverable'); });
      expect(await recovery.getAllMeetings()).toContainEqual({ ...stopped, folderPath: '/synthetic/recoverable' });
      await act(async () => {
        if (first === 'stop folder') nativeStop('old-recording');
        const marked = recovery.markMeetingSaved(stopped.meetingId);
        if (first === 'saved marker') nativeStop('old-recording');
        await marked;
      });
      expect(rows.get(stopped.meetingId)).toEqual({
        ...stopped, folderPath: folder, savedToSQLite: true, lastUpdated: expect.any(Number),
      });
      expect(await recovery.getAllMeetings()).toEqual([other]);
      await act(async () => { nativeStop(null); nativeStop('absent'); });
      await recovery.markMeetingSaved('meeting-absent');
      expect(rows.size).toBe(2);
      expect(rows.get('meeting-current')).toEqual(other);

      await act(async () => {
        emit('recording-stopped', { message: 'Recording stopped', saved_natively: false,
          automatic_call_id: null, folder_path: '/synthetic/manual' });
      });
      expect(rows.get('meeting-current')).toEqual({ ...other, folderPath: '/synthetic/manual' });
    } finally {
      if (renderer) await act(async () => { renderer!.unmount(); });
      Reflect.set(recovery, 'db', previousDB);
      if (session) Object.defineProperty(globalThis, 'sessionStorage', session);
      else Reflect.deleteProperty(globalThis, 'sessionStorage');
    }
  });
}
