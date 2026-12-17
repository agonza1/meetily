import React from 'react';
import { afterAll, expect, mock, spyOn, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import { COMPANION_ACTION, COMPANION_SNAPSHOT, COMPANION_VISIBLE_CALL, type CompanionSnapshot } from '../../src/lib/recordingCompanion';
import { RecordingStatus } from '../../src/contexts/RecordingStateContext';
import { nativeKey } from '../../src/lib/nativeCallDetection';

const paths = ['next/navigation', '@tauri-apps/api/core', '@tauri-apps/api/event', '@tauri-apps/api/window', '../../src/hooks/usePlatform',
  '../../src/contexts/RecordingStateContext', '../../src/contexts/ConfigContext', '../../src/hooks/useRecordingStart'];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const activity = [{ family: 11, input: 1, output: 0 }, { family: 11, input: 0, output: 1 }];
let platform = 'linux';
let panelShown = false;
let starts = 0;
let finalSnapshot: Promise<typeof activity> | undefined;
let decision: Promise<boolean> | undefined;
let automaticFamily: number | undefined;
let automaticPermit: string | undefined;
let nativeStartup: Promise<void> | undefined;
let delivered: CompanionSnapshot | undefined;
const stale = 'Previous recording failed';
let activeRecording: string | undefined;
let saving = false;
let offerActivity = { rows: activity, occupied: false, claim: null as [string, number] | null };
let nativeOffer: { recordingId: string; seconds: number } | null = null;
const listeners = new Map<string, (event: { payload: unknown }) => void>();
const calls: { cmd: string; args: unknown }[] = [];

mock.module('next/navigation', () => ({ useRouter: () => ({}) }));
mock.module('../../src/hooks/usePlatform', () => ({ usePlatform: () => platform }));
mock.module('@tauri-apps/api/window', () => ({ Window: { getByLabel: async () => ({
  isVisible: async () => panelShown, isFocused: async () => false,
}) } }));
mock.module('@tauri-apps/api/core', () => ({
  isTauri: () => true,
  invoke: async (cmd: string, args: unknown) => {
    if (cmd === 'native_call_offer_activity') return offerActivity;
    if (cmd === 'native_call_activity') {
      return finalSnapshot ?? activity;
    }
    calls.push({ cmd, args });
    if (cmd === 'prepare_native_call_start') return 'test-permit';
    if (cmd === 'native_call_end_offer') return nativeOffer;
    if (cmd === 'get_recording_audio_levels') return [0.3, 0];
    return cmd === 'stop_recording' ? 'stopped' : null;
  },
}));
mock.module('@tauri-apps/api/event', () => ({
  listen: async (event: string, callback: (event: { payload: unknown }) => void) => {
    listeners.set(event, callback);
    return () => { listeners.delete(event); };
  },
  emit: async (event: string, args: unknown) => { calls.push({ cmd: event, args }); },
  emitTo: async (_window: string, event: string, payload: unknown) => {
    if (event === COMPANION_SNAPSHOT) delivered = payload as CompanionSnapshot;
    else calls.push({ cmd: event, args: payload });
  },
}));
mock.module('../../src/contexts/RecordingStateContext', () => ({
  useRecordingState: () => activeRecording
    ? { status: RecordingStatus.RECORDING, isRecording: true, isPaused: true }
    : saving ? { status: RecordingStatus.SAVING, isSaving: true } : { status: RecordingStatus.ERROR, statusMessage: stale },
}));
mock.module('../../src/contexts/ConfigContext', () => ({ useConfig: () => ({}) }));
let finishSnapshot: (rows?: typeof activity) => void;
mock.module('../../src/hooks/useRecordingStart', () => ({ useRecordingStart: () => ({
  handleRecordingStart: async (family: number | undefined, guard: () => Promise<boolean>, permit?: string) => {
    starts++;
    automaticFamily = family;
    automaticPermit = permit;
    finalSnapshot = new Promise(resolve => { finishSnapshot = (rows = activity) => resolve(rows); });
    decision = guard();
    if (await decision) await nativeStartup;
  },
}) }));
const { RecordingCompanion } = await import('../../src/components/RecordingCompanion');
const { default: RecordingCompanionPage } = await import('../../src/app/recording-panel/page');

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

for (const scenario of ['automatic', 'cancel', 'detect-only', 'disabled', 'hidden-during-preflight', 'late-cancel', 'cancel-during-native-preparation'] as const) {
  test(`background macOS companion: ${scenario}`, async () => {
    platform = 'macos';
    panelShown = false;
    const globals = Object.getOwnPropertyDescriptors(globalThis);
    for (const [key, value] of Object.entries({
      window: new EventTarget(),
      document: Object.assign(new EventTarget(), { hidden: true, hasFocus: () => false }),
      localStorage: { getItem: () => JSON.stringify({ enabled: scenario !== 'disabled', autoStart: scenario !== 'detect-only' }) },
    })) Object.defineProperty(globalThis, key, { configurable: true, value });
    let now = 0;
    let poll: (() => Promise<void>) | undefined;
    const clock = spyOn(performance, 'now').mockImplementation(() => now);
    const timeout = globalThis.setTimeout;
    const schedule = spyOn(globalThis, 'setTimeout').mockImplementation(((fn: () => Promise<void>, delay: number) => {
      if (delay !== 1000) return timeout(fn, delay);
      poll = fn;
      return 0;
    }) as typeof setTimeout);
    finalSnapshot = decision = delivered = undefined;
    calls.length = starts = 0;
    let renderer: ReactTestRenderer | undefined;
    const tick = async (n: number) => { for (let i = 0; i < n; i++) { now += 1000; await act(async () => poll?.()); } };
    const report = (payload: number | null) => act(async () => listeners.get(COMPANION_VISIBLE_CALL)?.({ payload }));
    const cancel = () => act(async () => listeners.get(COMPANION_ACTION)?.({ payload: { type: 'native-offer', family: 11, record: false } }));
    try {
      await act(async () => { renderer = create(<RecordingCompanion />); });
      await tick(5);
      if (scenario === 'disabled') {
        expect(delivered!).toMatchObject({ nativeFamily: null });
        expect(starts).toBe(0);
        expect(calls.some(call => call.cmd === 'open_recording_companion')).toBe(false);
        return;
      }
      expect(delivered!).toMatchObject({ nativeFamily: 11 });
      expect(calls.filter(call => call.cmd === 'open_recording_companion')).toEqual([
        { cmd: 'open_recording_companion', args: { focus: false } },
      ]);
      expect(calls.some(call => call.cmd === 'open_recording_companion_settings')).toBe(false);
      if (scenario === 'detect-only') {
        expect(delivered!).toMatchObject({ nativeStatus: expect.stringContaining('Start recording') });
        await tick(10);
        expect(starts).toBe(0);
        return;
      }
      panelShown = true;
      await tick(10); // A native window alone does not prove the offer rendered.
      expect(starts).toBe(0);
      await report(11);
      await tick(1);
      expect(delivered!).toMatchObject({ nativeStatus: 'Recording starts in 8s.' });
      if (scenario === 'cancel') {
        await cancel();
        await tick(10);
        expect(starts).toBe(0);
        expect(delivered!).toMatchObject({ nativeFamily: null });
        return;
      }
      await tick(4);
      await report(null);
      await report(11);
      await tick(1);
      expect(delivered!).toMatchObject({ nativeStatus: 'Recording starts in 8s.' });
      await tick(7);
      expect(starts).toBe(0);
      let finishNativeStartup: (() => void) | undefined;
      if (scenario === 'cancel-during-native-preparation') {
        nativeStartup = new Promise(resolve => { finishNativeStartup = resolve; });
      }
      await tick(1);
      expect(starts).toBe(1);
      expect(automaticFamily).toBe(11);
      expect(automaticPermit).toBe('test-permit');
      if (scenario === 'hidden-during-preflight') panelShown = false;
      if (scenario === 'late-cancel') await cancel();
      await act(async () => {
        finishSnapshot();
        expect(await decision).toBe(scenario === 'automatic' || scenario === 'cancel-during-native-preparation');
      });
      const completeNativeStartup = finishNativeStartup;
      if (completeNativeStartup) {
        await cancel();
        expect(calls).toContainEqual({ cmd: 'cancel_native_call_start', args: { permit: 'test-permit' } });
        await act(async () => completeNativeStartup());
      }
      await tick(10);
      expect(starts).toBe(1);
    } finally {
      if (renderer) await act(async () => renderer!.unmount());
      platform = 'linux';
      finalSnapshot = nativeStartup = undefined;
      schedule.mockRestore(); clock.mockRestore();
      for (const key of ['window', 'document', 'localStorage'] as const) {
        if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
        else Reflect.deleteProperty(globalThis, key);
      }
    }
  });
}

test('the recording panel acknowledges a rendered offer while another app is focused', async () => {
  const win = Object.assign(new EventTarget(), { setTimeout, clearTimeout });
  const doc = Object.assign(new EventTarget(), { hidden: false, hasFocus: () => false });
  const globals = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries({ window: win, document: doc })) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }
  calls.length = 0;
  let renderer: ReactTestRenderer | undefined;
  try {
    await act(async () => { renderer = create(<RecordingCompanionPage />); });
    const snapshot: CompanionSnapshot = {
      phase: 'idle', elapsedSeconds: 0, microphone: 'Default', systemAudio: 'Default',
      native: { enabled: true, autoStart: true, autoStop: true }, nativeFamily: 11,
      nativeStatus: 'Recording starts in 8s.', busy: false,
    };
    await act(async () => listeners.get(COMPANION_SNAPSHOT)?.({ payload: snapshot }));
    expect(JSON.stringify(renderer!.toJSON())).toContain('Recording starts in 8s.');
    expect(JSON.stringify(renderer!.toJSON())).not.toContain('15 seconds');
    expect(calls.filter(call => call.cmd === COMPANION_VISIBLE_CALL)).toEqual([
      { cmd: COMPANION_VISIBLE_CALL, args: 11 },
    ]);
    await act(async () => { doc.hidden = true; doc.dispatchEvent(new Event('visibilitychange')); });
    expect(calls.filter(call => call.cmd === COMPANION_VISIBLE_CALL).at(-1)?.args).toBeNull();
  } finally {
    if (renderer) await act(async () => renderer!.unmount());
    for (const key of ['window', 'document'] as const) {
      if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});

test('a separate call waits for finalization and then a fresh visible countdown', async () => {
  const globals = Object.getOwnPropertyDescriptors(globalThis);
  platform = 'macos';
  panelShown = true;
  saving = true;
  const next = { family: 12, input: 1, output: 1 };
  offerActivity = { rows: [...activity, next, { family: 0, input: 0, output: 1 }], occupied: true, claim: ['recording-a', 11] };
  finalSnapshot = decision = delivered = undefined;
  calls.length = starts = 0;
  for (const [key, value] of Object.entries({
    window: new EventTarget(),
    document: Object.assign(new EventTarget(), { hidden: true, hasFocus: () => false }),
    localStorage: { getItem: () => '{"enabled":true,"autoStart":true}' },
  })) Object.defineProperty(globalThis, key, { configurable: true, value });
  let now = 0;
  let poll: (() => Promise<void>) | undefined;
  const clock = spyOn(performance, 'now').mockImplementation(() => now);
  const timeout = globalThis.setTimeout;
  const schedule = spyOn(globalThis, 'setTimeout').mockImplementation(((fn: () => Promise<void>, delay: number) => {
    if (delay !== 1000) return timeout(fn, delay);
    poll = fn;
    return 0;
  }) as typeof setTimeout);
  let renderer: ReactTestRenderer | undefined;
  const tick = async (n: number) => { for (let i = 0; i < n; i++) { now += 1000; await act(async () => poll?.()); } };
  try {
    await act(async () => { renderer = create(<RecordingCompanion />); });
    expect(calls).toContainEqual({ cmd: 'set_native_call_end_enabled', args: { detect: true, autoStart: true, enabled: true } });
    await tick(12);
    expect(delivered!).toMatchObject({ phase: 'saving', nativeFamily: null });
    expect(starts).toBe(0);
    saving = false;
    await act(async () => renderer!.update(<RecordingCompanion />));
    await tick(2); // Native still finalizing, even though the UI is idle.
    expect(delivered!).toMatchObject({ nativeFamily: null });
    offerActivity.occupied = false;
    await tick(1);
    expect(delivered!).toMatchObject({ nativeFamily: 12, nativeStatus: 'Waiting for the recording panel…' });
    await tick(10);
    expect(starts).toBe(0);
    await act(async () => listeners.get(COMPANION_VISIBLE_CALL)?.({ payload: 12 }));
    await tick(8);
    expect(starts).toBe(0);
    await tick(1);
    expect(starts).toBe(1);
    expect(automaticFamily).toBe(12);
    await act(async () => { finishSnapshot([next]); expect(await decision).toBe(true); });
    await tick(12);
    expect(starts).toBe(1);
    expect(delivered!).toMatchObject({ nativeFamily: null });
  } finally {
    if (renderer) await act(async () => renderer!.unmount());
    saving = panelShown = false;
    platform = 'linux';
    finalSnapshot = undefined;
    offerActivity = { rows: activity, occupied: false, claim: null };
    schedule.mockRestore(); clock.mockRestore();
    for (const key of ['window', 'document', 'localStorage'] as const) {
      if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});

test('the recording panel shows individual capture levels and clears them when paused', async () => {
  const globals = Object.getOwnPropertyDescriptors(globalThis);
  for (const [key, value] of Object.entries({
    window: Object.assign(new EventTarget(), { setTimeout, clearTimeout }),
    document: Object.assign(new EventTarget(), { hidden: false }),
  })) {
    Object.defineProperty(globalThis, key, { configurable: true, value });
  }
  let renderer: ReactTestRenderer | undefined;
  try {
    await act(async () => { renderer = create(<RecordingCompanionPage />); });
    const snapshot: CompanionSnapshot = {
      phase: 'recording', elapsedSeconds: 1, microphone: 'Default', systemAudio: 'Default',
      native: { enabled: false, autoStart: false, autoStop: false }, nativeFamily: null, nativeStatus: '', busy: false,
      microphoneAvailable: true, systemAvailable: true,
    };
    await act(async () => listeners.get(COMPANION_SNAPSHOT)?.({ payload: snapshot }));
    const level = (label: string) => renderer!.root.findByProps({ 'aria-label': label }).props['aria-valuenow'];
    expect(level('Microphone level')).toBeGreaterThan(0);
    expect(level('System audio level')).toBe(0);
    expect(JSON.stringify(renderer!.toJSON())).toContain('Receiving audio');

    await act(async () => listeners.get(COMPANION_SNAPSHOT)?.({ payload: { ...snapshot, phase: 'paused' } }));
    expect(level('Microphone level')).toBe(0);
    expect(level('System audio level')).toBe(0);
  } finally {
    if (renderer) await act(async () => renderer!.unmount());
    for (const key of ['window', 'document'] as const) {
      if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});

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
    await act(async () => { window.dispatchEvent(new Event('focus')); });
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
