import { expect, test } from 'bun:test';
import { NativeCallEnd, NativeSessions, parseNative, type Activity } from '../../src/lib/nativeCallDetection';

const mic = { family: 10, input: 1, output: 0 };
const speaker = { family: 10, input: 0, output: 1 };
const both = [mic, speaker];
const prefs = { enabled: true, autoStart: true };
function setup() {
  const tracker = new NativeSessions();
  let time = 0;
  const tick = (rows: Activity[], occupied = false, visible: number | null = null, consent = prefs) =>
    tracker.sample(rows, time += 1000, consent, occupied, visible);
  return { tick, tracker };
}

test('native opt-in is independent, off by default, and gates snapshots', () => {
  const off = parseNative(null);
  expect(parseNative('{"autoStart":true}')).toEqual(off);
  const { tick } = setup();
  for (let n = 0; n < 15; n++) expect(tick(both, false, 10, off)).toBeNull();
});

test('single directions, unrelated families and transient duplex never offer', () => {
  const { tick } = setup();
  for (const rows of [[mic], [speaker], [mic, { ...speaker, family: 11 }]])
    for (let n = 0; n < 10; n++) expect(tick(rows)).toBeNull();
  for (let n = 0; n < 4; n++) expect(tick(both)).toBeNull();
  expect(tick([])).toBeNull();
});

test('countdown requires sustained family and visible offer; cancellation consumes session', () => {
  const { tick, tracker } = setup();
  for (let n = 0; n < 4; n++) expect(tick(both)).toBeNull();
  expect(tick(both)).toEqual({ family: 10, seconds: null });
  expect(tick(both, false, 10)?.seconds).toBe(8);
  expect(tick(both, false, 10)?.seconds).toBe(7);
  tracker.disarm();
  expect(tick(both, false, 10)?.seconds).toBe(8);
  expect(tracker.claim(10)).toBe(true);
  expect(tracker.claim(10)).toBe(false);
  for (let n = 0; n < 20; n++) expect(tick(n < 10 ? [mic] : both)).toBeNull();
  for (let n = 0; n < 10; n++) tick([]);
  for (let n = 0; n < 4; n++) tick(both);
  expect(tick(both)?.family).toBe(10);
});

test('a manual recording owns the session even after stopping', () => {
  const { tick } = setup();
  tick(both, true);
  for (let n = 0; n < 20; n++) expect(tick(both, false, 10)).toBeNull();
});

const owner = [10, 'automatic-recording'] as const;

test('call end waits for both streams to stop in consecutive snapshots', () => {
  const end = new NativeCallEnd();
  expect(end.sample(both, 0, owner)).toBeNull();
  for (let second = 1; second <= 30; second++) {
    expect(end.sample(second < 16 ? [speaker] : [mic], second * 1000, owner)).toBeNull();
  }
  for (let second = 31; second < 46; second++) {
    expect(end.sample([], second * 1000, owner)).toBeNull();
  }
  expect(end.sample([], 46000, owner)).toEqual({ recordingId: owner[1], seconds: 5 });
  expect(end.sample([mic], 47000, owner)).toBeNull();
});

test('failed reads and suspended polling reset the call-end grace period', () => {
  const end = new NativeCallEnd();
  end.sample(both, 0, owner);
  for (let second = 1; second < 16; second++) end.sample([], second * 1000, owner);
  expect(end.sample([], 41000, owner)).toBeNull();
  for (let second = 42; second < 56; second++) end.sample([], second * 1000, owner);
  end.unknown();
  expect(end.sample([], 56000, owner)).toBeNull();
  for (let second = 57; second < 71; second++) {
    expect(end.sample([], second * 1000, owner)).toBeNull();
  }
  expect(end.sample([], 71000, owner)).toEqual({ recordingId: owner[1], seconds: 5 });
});

test('a call that ends during recorder startup still prompts after the grace period', () => {
  const end = new NativeCallEnd();
  for (let second = 0; second < 15; second++) {
    expect(end.sample([], second * 1000, owner)).toBeNull();
  }
  expect(end.sample([], 15000, owner)).toEqual({ recordingId: owner[1], seconds: 5 });
});

test('manual recordings do not prompt, and Keep recording only dismisses the current capture', () => {
  const end = new NativeCallEnd();
  for (let second = 0; second < 20; second++) expect(end.sample([], second * 1000)).toBeNull();
  end.sample(both, 20000, owner);
  for (let second = 21; second < 36; second++) end.sample([], second * 1000, owner);
  expect(end.sample([], 36000, owner)).toEqual({ recordingId: owner[1], seconds: 5 });
  end.dismiss('stale-recording');
  expect(end.sample([], 37000, owner)).toEqual({ recordingId: owner[1], seconds: 4 });
  end.dismiss(owner[1]);
  expect(end.sample(both, 38000, owner)).toBeNull();
  for (let second = 39; second <= 60; second++) expect(end.sample([], second * 1000, owner)).toBeNull();
  expect(end.sample([], 61000)).toBeNull();
  const next = [10, 'next-automatic-recording'] as const;
  end.sample(both, 62000, next);
  for (let second = 63; second < 78; second++) end.sample([], second * 1000, next);
  expect(end.sample([], 78000, next)).toEqual({ recordingId: next[1], seconds: 5 });
});
