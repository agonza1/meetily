import React from 'react';
import { afterAll, expect, mock, spyOn, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import { COMPANION_ACTION, type CompanionSnapshot } from '../../src/lib/recordingCompanion';
import { RecordingStatus } from '../../src/contexts/RecordingStateContext';
import { nativeKey } from '../../src/lib/nativeCallDetection';

const paths = ['next/navigation', '@tauri-apps/api/core', '@tauri-apps/api/event',
  '../../src/contexts/RecordingStateContext', '../../src/contexts/ConfigContext', '../../src/hooks/useRecordingStart'];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const activity = [{ family: 11, input: 1, output: 1 }];
let finalSnapshot: Promise<typeof activity> | undefined;
let decision: Promise<boolean> | undefined;
let automaticFamily: number | undefined;
let delivered: CompanionSnapshot | undefined;
const stale = 'Previous recording failed';
let activeRecording: string | undefined;
let manuallyOwned = false;
let paused = false;
let resumePending: Promise<void> | undefined;
let detectorError = false;
let stopResult = 'stopped';
let streams = activity;
let handleCompanion: ((event: { payload: unknown }) => void) | undefined;
const calls: { cmd: string; args: unknown }[] = [];

mock.module('next/navigation', () => ({ useRouter: () => ({}) }));
mock.module('@tauri-apps/api/core', () => ({
  isTauri: () => true,
  invoke: async (cmd: string, args: unknown) => {
    if (cmd === 'native_call_activity') {
      if (detectorError) throw new Error('No audio session metadata');
      return finalSnapshot ?? streams;
    }
    calls.push({ cmd, args });
    if (cmd === 'pause_recording') paused = true;
    if (cmd === 'resume_recording') {
      await resumePending;
      paused = false;
    }
    return cmd === 'stop_recording' ? stopResult : null;
  },
}));
mock.module('@tauri-apps/api/event', () => ({
  listen: async (event: string, callback: (event: { payload: unknown }) => void) => {
    if (event === COMPANION_ACTION) handleCompanion = callback;
    return () => { if (event === COMPANION_ACTION) handleCompanion = undefined; };
  },
  emit: async (event: string, args: unknown) => { calls.push({ cmd: event, args }); },
  emitTo: async (_window: string, _event: string, snapshot: CompanionSnapshot) => { delivered = snapshot; },
}));
mock.module('../../src/contexts/RecordingStateContext', () => ({
  useRecordingState: () => activeRecording
    ? { status: RecordingStatus.RECORDING, isRecording: true, isPaused: paused, automaticCallOwner: manuallyOwned ? undefined : [11, activeRecording] }
    : { status: RecordingStatus.ERROR, statusMessage: stale },
}));
mock.module('../../src/contexts/ConfigContext', () => ({ useConfig: () => ({}) }));
let finishSnapshot: () => void;
mock.module('../../src/hooks/useRecordingStart', () => ({ useRecordingStart: () => ({
  handleRecordingStart: async (family: number | undefined, guard: () => Promise<boolean>) => {
    automaticFamily = family;
    finalSnapshot = new Promise(resolve => { finishSnapshot = () => resolve(activity); });
    decision = guard();
    await decision;
  },
}) }));
const { RecordingCompanion } = await import('../../src/components/RecordingCompanion');

for (const scenario of ['focused', 'blur', 'blur-refocus', 'hide-show', 'manual'] as const) {
  test(`native countdown with stale error and deferred HAL: ${scenario}`, async () => {
    let focused = true;
    const win = new EventTarget();
    const doc = Object.assign(new EventTarget(), { hidden: false, hasFocus: () => focused });
    const storage = { getItem: (key: string) => key === nativeKey ? '{"enabled":true,"autoStart":true}' : null };
    const globals = Object.getOwnPropertyDescriptors(globalThis);
    for (const [key, value] of Object.entries({ window: win, document: doc, localStorage: storage })) {
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    let now = 0;
    let poll: () => void;
    const clock = spyOn(performance, 'now').mockImplementation(() => now);
    const timeout = globalThis.setTimeout;
    const schedule = spyOn(globalThis, 'setTimeout').mockImplementation(((fn: () => void, delay: number) => {
      if (delay !== 1000) return timeout(fn, delay);
      poll = fn;
      return 0;
    }) as typeof setTimeout);
    finalSnapshot = decision = delivered = undefined;
    let renderer: ReactTestRenderer | undefined;
    try {
      await act(async () => { renderer = create(<RecordingCompanion />); });
      const tick = async () => { now += 1000; await act(async () => poll()); };
      for (let i = 0; i < 5; i++) await tick();
      for (let seconds = 8; seconds > 0; seconds--) {
        const countdown = `Recording starts in ${seconds}s.`;
        expect(JSON.stringify(renderer!.toJSON())).toContain(countdown);
        expect(delivered!).toMatchObject({ nativeFamily: 11, nativeStatus: countdown, message: stale });
        expect(decision).toBeUndefined();
        if (scenario === 'manual') {
          await act(async () => renderer!.root.findAllByType('button').find(b => b.children.includes('Start recording'))!.props.onClick());
          break;
        }
        await tick();
      }
      expect(decision).toBeDefined();
      expect(automaticFamily).toBe(scenario === 'manual' ? undefined : 11);
      if (scenario === 'hide-show') {
        doc.hidden = true; doc.dispatchEvent(new Event('visibilitychange'));
        doc.hidden = false; doc.dispatchEvent(new Event('visibilitychange'));
      } else if (scenario !== 'focused') {
        focused = false; win.dispatchEvent(new Event('blur'));
        if (scenario === 'blur-refocus') { focused = true; win.dispatchEvent(new Event('focus')); }
      }
      await act(async () => { finishSnapshot(); expect(await decision).toBe(scenario === 'focused' || scenario === 'manual'); });
    } finally {
      if (renderer) await act(async () => renderer!.unmount());
      schedule.mockRestore(); clock.mockRestore();
      for (const key of ['window', 'document', 'localStorage'] as const) {
        if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
        else Reflect.deleteProperty(globalThis, key);
      }
    }
  });
}

test('the recording companion dismisses the current prompt or saves only its recording', async () => {
  const globals = Object.getOwnPropertyDescriptors(globalThis);
  const storage = { getItem: () => '{"enabled":true,"autoStart":true}' };
  const doc = Object.assign(new EventTarget(), { hidden: false, hasFocus: () => false });
  for (const [key, value] of Object.entries({ window: new EventTarget(), document: doc, localStorage: storage })) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }
  let now = 0;
  let poll: () => void;
  const clock = spyOn(performance, 'now').mockImplementation(() => now);
  const schedule = spyOn(globalThis, 'setTimeout').mockImplementation(((fn: () => void) => {
    poll = fn;
    return 0;
  }) as typeof setTimeout);
  activeRecording = 'first';
  streams = activity;
  finalSnapshot = undefined;
  calls.length = 0;
  let renderer: ReactTestRenderer | undefined;
  const tick = async (rows: typeof activity, seconds = 1) => {
    streams = rows;
    for (let i = 0; i < seconds; i++) {
      now += 1000;
      await act(async () => poll());
    }
  };
  const stopCalls = () => calls.filter(call => call.cmd === 'stop_recording');
  try {
    await act(async () => { renderer = create(<RecordingCompanion />); });
    await tick([], 16);
    expect(delivered?.endOffer).toEqual({ recordingId: 'first', seconds: 5 });
    expect(JSON.stringify(renderer!.toJSON())).toContain('Call may have ended');
    const panelOpens = () => calls.filter(call => call.cmd === 'open_recording_companion').length;
    expect(panelOpens()).toBe(1);

    await tick(activity);
    expect(delivered?.endOffer).toBeNull();
    await tick([], 16);
    expect(delivered?.endOffer).toEqual({ recordingId: 'first', seconds: 5 });
    expect(panelOpens()).toBe(2);

    const keep = renderer!.root.findAllByType('button').find(button => button.children.includes('Keep recording'));
    await act(async () => keep!.props.onClick());
    for (const type of ['pause', 'resume']) {
      await act(async () => handleCompanion!({ payload: { type } }));
    }
    await tick(activity);
    await tick([], 25);
    expect(delivered?.endOffer).toBeNull();
    expect(stopCalls()).toHaveLength(0);
    expect(panelOpens()).toBe(2);

    activeRecording = 'second';
    await act(async () => renderer!.update(<RecordingCompanion />));
    await tick(activity);
    await tick([], 16);
    expect(delivered?.endOffer).toEqual({ recordingId: 'second', seconds: 5 });
    await act(async () => handleCompanion!({ payload: { type: 'native-end', recordingId: 'first', save: true } }));
    expect(stopCalls()).toHaveLength(0);
    await act(async () => handleCompanion!({ payload: { type: 'native-end', recordingId: 'second', save: true } }));
    await tick([], 10);
    expect(stopCalls()).toEqual([{ cmd: 'stop_recording', args: { args: { save_path: '', recording_id: 'second' } } }]);
  } finally {
    if (renderer) await act(async () => renderer!.unmount());
    activeRecording = undefined;
    paused = false;
    streams = activity;
    schedule.mockRestore();
    clock.mockRestore();
    for (const key of ['window', 'document', 'localStorage'] as const) {
      if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});

for (const scenario of ['hang-up', 'paused', 'resume-at-expiry', 'resumed', 'one-direction', 'manual', 'detect-only', 'error', 'unknown', 'sample-gap', 'disabled', 'takeover', 'replacement', 'racing-stop'] as const) {
  test(`automatic call end through Stop and save IPC: ${scenario}`, async () => {
    let settings = JSON.stringify({ enabled: true, autoStart: scenario !== 'detect-only' });
    const globals = Object.getOwnPropertyDescriptors(globalThis);
    const win = new EventTarget();
    const doc = Object.assign(new EventTarget(), { hidden: true, hasFocus: () => false });
    const storage = { getItem: () => settings };
    for (const [key, value] of Object.entries({ window: win, document: doc, localStorage: storage })) {
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    let now = 0;
    let poll: () => void;
    const clock = spyOn(performance, 'now').mockImplementation(() => now);
    const timeout = globalThis.setTimeout;
    const schedule = spyOn(globalThis, 'setTimeout').mockImplementation(((fn: () => void, delay: number) => {
      if (delay !== 1000) return timeout(fn, delay);
      poll = fn;
      return 0;
    }) as typeof setTimeout);
    const tick = async (seconds: number) => {
      for (let i = 0; i < seconds; i++) {
        now += 1000;
        await act(async () => { void poll(); });
      }
    };
    let renderer: ReactTestRenderer | undefined;
    activeRecording = 'owned';
    manuallyOwned = scenario === 'manual';
    streams = activity;
    stopResult = scenario === 'racing-stop' ? 'already_stopping' : 'stopped';
    calls.length = 0;
    try {
      // The separate floating panel is never mounted and the main window is unfocused.
      await act(async () => { renderer = create(<RecordingCompanion />); });
      streams = scenario === 'one-direction' ? [{ ...activity[0], input: 0 }] : [{ ...activity[0], family: 22 }];
      await tick(15);
      expect(delivered?.endOffer).toBeNull();
      await tick(1);
      if (['one-direction', 'manual', 'detect-only'].includes(scenario)) {
        expect(delivered?.endOffer).toBeNull();
      } else {
        expect(delivered?.endOffer).toEqual({ recordingId: 'owned', seconds: 5 });
        if (scenario === 'paused' || scenario === 'resume-at-expiry') {
          await act(async () => handleCompanion!({ payload: { type: 'pause' } }));
          expect(delivered?.phase).toBe('paused');
        }
        await tick(4);
        expect(delivered?.endOffer?.seconds).toBe(1);
      }
      expect(calls.filter(call => call.cmd === 'stop_recording')).toHaveLength(0);

      if (scenario === 'resume-at-expiry') {
        let finishResume = () => {};
        resumePending = new Promise(resolve => { finishResume = resolve; });
        await act(async () => handleCompanion!({ payload: { type: 'resume' } }));
        await tick(1);
        expect(calls.filter(call => call.cmd === 'stop_recording')).toHaveLength(0);
        await act(async () => finishResume());
        expect(delivered?.phase).toBe('recording');
        expect(calls.filter(call => call.cmd === 'stop_recording')).toHaveLength(0);
      }

      if (scenario === 'resumed') streams = activity;
      if (scenario === 'error') detectorError = true;
      if (scenario === 'unknown') streams = [{ ...activity[0], family: 0 }];
      if (scenario === 'sample-gap') now += 3000;
      if (scenario === 'disabled') {
        settings = '{"enabled":false}';
        await act(async () => win.dispatchEvent(new Event(nativeKey)));
      }
      if (scenario === 'takeover' || scenario === 'replacement') {
        // Change ownership while the expiry snapshot is in flight.
        let finish: (rows: typeof activity) => void = () => {};
        finalSnapshot = new Promise(resolve => { finish = resolve; });
        await tick(1);
        if (scenario === 'takeover') manuallyOwned = true;
        else activeRecording = 'different';
        await act(async () => renderer!.update(<RecordingCompanion />));
        await act(async () => finish([]));
        finalSnapshot = undefined;
      }
      // Disabled detection removes the polling timer.
      if (scenario !== 'disabled') await tick(8);
      expect(delivered?.endOffer).toBeNull();
      const saves = calls.filter(call => call.cmd === 'stop_recording');
      const shouldSave = ['hang-up', 'paused', 'resume-at-expiry'].includes(scenario);
      expect(saves).toEqual(shouldSave || scenario === 'racing-stop'
        ? [{ cmd: 'stop_recording', args: { args: { save_path: '', recording_id: 'owned' } } }]
        : []);
      expect(calls.filter(call => call.cmd === 'recording-stop-complete')).toHaveLength(shouldSave ? 1 : 0);
    } finally {
      if (renderer) await act(async () => renderer!.unmount());
      activeRecording = undefined;
      manuallyOwned = detectorError = false;
      paused = false;
      resumePending = undefined;
      finalSnapshot = undefined;
      streams = activity;
      stopResult = 'stopped';
      schedule.mockRestore();
      clock.mockRestore();
      for (const key of ['window', 'document', 'localStorage'] as const) {
        if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
        else Reflect.deleteProperty(globalThis, key);
      }
    }
  });
}
