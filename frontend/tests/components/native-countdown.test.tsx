import React from 'react';
import { afterAll, expect, mock, spyOn, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import type { CompanionSnapshot } from '../../src/lib/recordingCompanion';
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
let nativeOffer: { recordingId: string; seconds: number } | null = null;
const listeners = new Map<string, (event: { payload: unknown }) => void>();
const calls: { cmd: string; args: unknown }[] = [];

mock.module('next/navigation', () => ({ useRouter: () => ({}) }));
mock.module('@tauri-apps/api/core', () => ({
  isTauri: () => true,
  invoke: async (cmd: string, args: unknown) => {
    if (cmd === 'native_call_activity') {
      return finalSnapshot ?? activity;
    }
    calls.push({ cmd, args });
    if (cmd === 'native_call_end_offer') return nativeOffer;
    return cmd === 'stop_recording' ? 'stopped' : null;
  },
}));
mock.module('@tauri-apps/api/event', () => ({
  listen: async (event: string, callback: (event: { payload: unknown }) => void) => {
    listeners.set(event, callback);
    return () => { listeners.delete(event); };
  },
  emit: async (event: string, args: unknown) => { calls.push({ cmd: event, args }); },
  emitTo: async (_window: string, _event: string, snapshot: CompanionSnapshot) => { delivered = snapshot; },
}));
mock.module('../../src/contexts/RecordingStateContext', () => ({
  useRecordingState: () => activeRecording
    ? { status: RecordingStatus.RECORDING, isRecording: true, isPaused: true }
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

test('a paused companion renders native offers and forwards only explicit actions by recording ID', async () => {
  const globals = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries({
    window: new EventTarget(),
    document: Object.assign(new EventTarget(), { hidden: true, hasFocus: () => false }),
    localStorage: { getItem: () => null },
  })) Object.defineProperty(globalThis, key, { configurable: true, value });
  activeRecording = 'original';
  nativeOffer = { recordingId: 'original', seconds: 5 };
  calls.length = 0;
  let renderer: ReactTestRenderer | undefined;
  try {
    await act(async () => { renderer = create(<RecordingCompanion />); });
    expect(JSON.stringify(renderer!.toJSON())).toContain('Keep recording');
    expect(calls.some(call => call.cmd === 'stop_recording')).toBe(false);
    const click = (text: string) => renderer!.root.findAllByType('button').find(b => b.children.includes(text))!.props.onClick();
    await act(async () => click('Keep recording'));
    expect(calls).toContainEqual({ cmd: 'keep_native_call_recording', args: { recordingId: 'original' } });

    nativeOffer = null;
    await act(async () => window.dispatchEvent(new Event('focus')));
    expect(JSON.stringify(renderer!.toJSON())).not.toContain('Keep recording');
    nativeOffer = { recordingId: 'replacement', seconds: 1 };
    await act(async () => listeners.get('native-call-end-changed')?.({ payload: null }));
    await act(async () => click('Stop and save'));
    expect(calls.filter(call => call.cmd === 'stop_recording')).toEqual([
      { cmd: 'stop_recording', args: { args: { save_path: '', recording_id: 'replacement' } } },
    ]);
    expect(calls.some(call => call.cmd === 'recording-stop-complete')).toBe(false);
  } finally {
    if (renderer) await act(async () => renderer!.unmount());
    activeRecording = undefined;
    nativeOffer = null;
    for (const key of ['window', 'document', 'localStorage'] as const) {
      if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});
