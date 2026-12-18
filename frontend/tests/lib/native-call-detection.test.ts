import { expect, test } from 'bun:test';
import { NativeSessions, parseNative, type Activity } from '../../src/lib/nativeCallDetection';

const mic = { family: 10, input: 1, output: 0 };
const speaker = { family: 10, input: 0, output: 1 };
const both = [mic, speaker];
const prefs = { enabled: true, autoStart: true, autoStop: true };
function setup() {
  const tracker = new NativeSessions();
  let time = 0;
  const tick = (rows: Activity[], occupied = false, visible: number | null = null, consent = prefs) =>
    tracker.sample(rows, time += 1000, consent, occupied, visible);
  return { tick, tracker };
}

test('native opt-in is independent, off by default, and gates snapshots', () => {
  const off = parseNative(null);
  expect(off).toEqual({ enabled: false, autoStart: false, autoStop: false });
  expect(parseNative('{"autoStart":true,"autoStop":true}')).toEqual(off);
  expect(parseNative('{"enabled":true,"autoStart":true}')).toEqual(prefs);
  expect(parseNative('{"enabled":true,"autoStart":true,"autoStop":false}')).toEqual({ ...prefs, autoStop: false });
  expect(parseNative('{"enabled":true,"autoStop":true}')).toEqual({ ...prefs, autoStart: false });
  expect(parseNative('{"enabled":true}')).toEqual({ enabled: true, autoStart: false, autoStop: false });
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
  expect(tick(both, false, 10)?.seconds).toBe(4);
  expect(tick(both, false, 10)?.seconds).toBe(3);
  tracker.disarm();
  expect(tick(both, false, 10)?.seconds).toBe(4);
  for (const seconds of [3, 2, 1, 0]) expect(tick(both, false, 10)?.seconds).toBe(seconds);
  expect(tracker.claim(10)).toBe(true);
  expect(tracker.claim(10)).toBe(false);
  for (let n = 0; n < 20; n++) expect(tick(n < 10 ? [mic] : both)).toBeNull();
  for (let n = 0; n < 10; n++) tick([]);
  for (let n = 0; n < 4; n++) tick(both);
  expect(tick(both)?.family).toBe(10);
});

test('a recorded family stays claimed across save, one-sided activity, and unknown snapshots', () => {
  const { tick, tracker } = setup();
  tracker.claimRecording(10, 0);
  const next = { family: 11, input: 1, output: 1 };
  const unknown = { family: 0, input: 0, output: 1 };
  for (let n = 0; n < 12; n++) expect(tick([next, unknown], true, 11)).toBeNull();
  expect(tick([next, unknown], false)).toEqual({ family: 11, seconds: null });
  expect(tick([next, unknown], false, 11)?.seconds).toBe(4);
  expect(tracker.claim(11)).toBe(true);
  for (let n = 0; n < 12; n++) expect(tick(n % 2 ? [speaker] : [unknown])).toBeNull();
  for (let n = 0; n < 20; n++) expect(tick(both, false, 10)).toBeNull();
  for (let n = 0; n < 9; n++) expect(tick([])).toBeNull();
  for (let n = 0; n < 4; n++) expect(tick(both)).toBeNull();
  expect(tick(both)).toEqual({ family: 10, seconds: null });
});
