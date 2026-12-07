import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const originalCore = { ...await import('@tauri-apps/api/core') };
const originalEvent = { ...await import('@tauri-apps/api/event') };
afterAll(() => {
  mock.module('@tauri-apps/api/core', () => originalCore);
  mock.module('@tauri-apps/api/event', () => originalEvent);
});

type Progress = { meeting_id: string; stage: 'queued' | 'analyzing'; current: number };
const queued: Progress = { meeting_id: 'meeting-a', stage: 'queued', current: 0 };
const otherActive: Progress = { meeting_id: 'meeting-b', stage: 'analyzing', current: 1 };
const speakerState = { available: true, installed: true, automatic: true, speakers: {}, turns: [] };
let stateReply: Promise<typeof speakerState & { job?: Progress; automatic_retry?: boolean }>;
const invoke = mock(async (command: string, _args: { meetingId: string }) => {
  if (command === 'speaker_state') return stateReply;
  if (command === 'speaker_cancel') return;
  throw new Error(`Unexpected IPC: ${command}`);
});
const listeners = new Map<string, (event: { payload: Progress }) => void>();
mock.module('@tauri-apps/api/core', () => ({ ...originalCore, invoke }));
mock.module('@tauri-apps/api/event', () => ({
  ...originalEvent,
  listen: async (event: string, callback: (event: { payload: Progress }) => void) => {
    listeners.set(event, callback);
    return () => { listeners.delete(event); };
  },
}));
const { SpeakerControls } = await import('../../src/components/MeetingDetails/SpeakerControls');

let renderer: ReactTestRenderer;
afterEach(async () => {
  await act(async () => renderer.unmount());
  invoke.mockClear();
});

async function mountWithDelayedState() {
  let reply!: (value: typeof speakerState & { job?: Progress }) => void;
  stateReply = new Promise(resolve => { reply = resolve; });
  await act(async () => { renderer = create(<SpeakerControls meetingId="meeting-a" isRecording={false} />); });
  expect(invoke.mock.calls).toEqual([['speaker_state', { meetingId: 'meeting-a' }]]);
  return async (job?: Progress) => { await act(async () => { reply({ ...speakerState, job }); }); };
}

async function progress(payload: Progress) {
  await act(async () => { listeners.get('speaker-progress')!({ payload }); });
}

const status = () => renderer.root.findByProps({ role: 'status' }).children.join('');
const button = (label: string) => renderer.root.findAllByType('button').find(node => node.children.join('') === label);

test('a delayed initial reply exposes queued cancellation despite another meeting analyzing', async () => {
  const reply = await mountWithDelayedState();
  await progress(otherActive);
  await reply(queued);
  await progress({ ...otherActive, current: 2 });

  expect(status()).toBe('Waiting for recording or analysis to finish.');
  const cancel = button('Cancel analysis');
  expect(cancel?.props.disabled).toBe(false);
  await act(async () => { cancel!.props.onClick(); });
  expect(invoke.mock.calls).toContainEqual(['speaker_cancel', { meetingId: 'meeting-a' }]);
});

test('an empty delayed reply does not clear newer unrelated activity', async () => {
  const reply = await mountWithDelayedState();
  await progress(otherActive);
  await reply();

  expect(status()).toBe('A different meeting is being analyzed.');
  expect(button('Identify speakers')?.props.disabled).toBe(true);
});

test('a delayed queued reply cannot roll back newer progress for this meeting', async () => {
  const reply = await mountWithDelayedState();
  await progress({ ...otherActive, meeting_id: 'meeting-a' });
  await progress(otherActive);
  await reply(queued);

  expect(status()).toBe('Analyzing on this Mac (1s elapsed)');
  expect(button('Cancel analysis')?.props.disabled).toBe(false);
});

test('a missing pack offers setup while keeping automatic opt-out accessible', async () => {
  stateReply = Promise.resolve({ ...speakerState, installed: false });
  await act(async () => { renderer = create(<SpeakerControls meetingId="meeting-a" isRecording={false} />); });

  expect(button('Download & identify speakers')).toBeDefined();
  expect(renderer.root.findByType('input').props.checked).toBe(true);
  expect(JSON.stringify(renderer.toJSON())).toContain('Download the 36 MB local speaker pack');
});

test('a new view exposes a saved queue-full reason and retry', async () => {
  stateReply = Promise.resolve({ ...speakerState, automatic_retry: true });
  await act(async () => { renderer = create(<SpeakerControls meetingId="meeting-a" isRecording={false} />); });

  expect(status()).toBe('The speaker analysis queue was full. Try again when Meetily is idle.');
  expect(button('Retry speakers')?.props.disabled).toBe(false);
});
