import { afterAll, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const originalCore = { ...await import('@tauri-apps/api/core') };
let supported = false;
const invoke = mock(async (command: string, _args?: unknown) => {
  if (command === 'speaker_memory_supported') return supported;
  if (command === 'speaker_memory_settings') return { paused: false, profiles: [['profile-a', 'Alex'], ['profile-b', 'Alex']] };
  if (command === 'speaker_memory_suggest') return {
    paused: false,
    proposals: [{ id: 'token', group: 'speaker-1', name: 'Alex', examples: [[16000, 72000]] }],
  };
  if (command === 'speaker_memory_review' || command === 'speaker_remember') return;
  throw new Error(`Unexpected IPC: ${command}`);
});
mock.module('@tauri-apps/api/core', () => ({ ...originalCore, invoke }));
afterAll(() => { mock.module('@tauri-apps/api/core', () => originalCore); });
const { RememberedSpeakers, RememberedSpeakerSettings } = await import('../../src/components/MeetingDetails/RememberedSpeakers');

async function mount(names: Record<string, string> = { 'speaker-1': 'Speaker 1' }, confirmed: string[] = []) {
  invoke.mockClear();
  let view!: ReactTestRenderer;
  const render = (currentNames: Record<string, string>, token = 'analysis-a') => <RememberedSpeakers meetingId="example" names={currentNames}
    enrollmentTokens={Object.fromEntries(Object.entries(currentNames).filter(([, name]) => !name.startsWith('Speaker ')).map(([id]) => [id, token]))}
    confirmed={confirmed} disabled={false} aligned button="button" />;
  await act(async () => { view = create(render(names)); });
  const button = (label: string) => view.root.findAllByType('button').find(el => el.children.join('') === label);
  const click = async (label: string) => { await act(async () => button(label)!.props.onClick()); };
  await click('Remembered voices');
  const update = (currentNames: Record<string, string>, token?: string) => act(async () => view.update(render(currentNames, token)));
  return { view, button, click, update };
}

test('finding and opening a suggestion do not confirm a label', async () => {
  const { view, button, click } = await mount();
  try {
    await click('Find name suggestions');
    expect(button('Confirm name for this group')).toBeUndefined();
    await click('Review Alex');
    expect(invoke.mock.calls.map(c => c[0])).toEqual(['speaker_memory_settings', 'speaker_memory_suggest']);
    await click('Confirm name for this group');
    expect(invoke.mock.calls.at(-1)).toEqual(['speaker_memory_review', { meetingId: 'example', action: { kind: 'confirm', id: 'token' } }]);
    expect(button('Review Alex')).toBeUndefined();
  } finally { await act(async () => view.unmount()); }
});

test('dismiss and undo are distinct from confirmation', async () => {
  const { view, click } = await mount({ 'speaker-1': 'Speaker 1', 'speaker-2': 'Morgan' }, ['speaker-2']);
  try {
    await click('Find name suggestions');
    await click('Dismiss');
    expect(invoke.mock.calls.at(-1)).toEqual(['speaker_memory_review', { meetingId: 'example', action: { kind: 'dismiss', id: 'token' } }]);
    await click('Undo confirmed name: Morgan');
    expect(invoke.mock.calls.at(-1)).toEqual(['speaker_memory_review', { meetingId: 'example', action: { kind: 'undo', group: 'speaker-2' } }]);
  } finally { await act(async () => view.unmount()); }
});

test('remember requires an explicitly selected name and consent', async () => {
  const { view, button } = await mount({ 'speaker-1': 'Alex' });
  try {
    const form = view.root.findByType('form');
    const event = { preventDefault() {} };
    await act(async () => view.root.findByType('select').props.onChange({ target: { value: 'speaker-1' } }));
    expect(button('Remember this voice')!.props.disabled).toBe(true);
    await act(async () => form.props.onSubmit(event));
    expect(invoke.mock.calls.some(c => c[0] === 'speaker_remember')).toBe(false);
    await act(async () => view.root.findByType('input').props.onChange({ target: { checked: true } }));
    await act(async () => form.props.onSubmit(event));
    expect(invoke.mock.calls).toContainEqual(['speaker_remember', {
      meetingId: 'example', speakerId: 'speaker-1', displayedName: 'Alex', analysisToken: 'analysis-a', consent: true,
    }]);
  } finally { await act(async () => view.unmount()); }
});

test('same group rename and reanalysis both require renewed consent', async () => {
  const { view, button, update } = await mount({ 'speaker-1': 'Alice' });
  try {
    await act(async () => view.root.findByType('select').props.onChange({ target: { value: 'speaker-1' } }));
    const check = () => act(async () => view.root.findByType('input').props.onChange({ target: { checked: true } }));
    await check();
    expect(button('Remember this voice')!.props.disabled).toBe(false);
    await update({ 'speaker-1': 'Bob' }, 'analysis-b');
    expect(view.root.findByType('input').props.checked).toBe(false);
    await check();
    await update({ 'speaker-1': 'Bob' }, 'analysis-c');
    expect(button('Remember this voice')!.props.disabled).toBe(true);
    await act(async () => view.root.findByType('form').props.onSubmit({ preventDefault() {} }));
    expect(invoke.mock.calls.some(([command]) => command === 'speaker_remember')).toBe(false);
  } finally { await act(async () => view.unmount()); }
});

test('same-name profiles have distinct forget controls', async () => {
  const { view, button, click } = await mount();
  try {
    expect(button('Forget voice: Alex (profile profile-a)')).toBeDefined();
    await click('Forget voice: Alex (profile profile-b)');
    expect(invoke.mock.calls.at(-1)).toEqual(['speaker_memory_settings', { action: { kind: 'forget', id: 'profile-b' } }]);
  } finally { await act(async () => view.unmount()); }
});

test('recording settings render remembered voices only with native support', async () => {
  for (const expected of [false, true]) {
    supported = expected;
    invoke.mockClear();
    let view!: ReactTestRenderer;
    await act(async () => { view = create(<RememberedSpeakerSettings disabled={false} button="button" />); });
    try {
      expect(view.toJSON() !== null).toBe(expected);
      expect(invoke.mock.calls).toEqual([['speaker_memory_supported']]);
    } finally { await act(async () => view.unmount()); }
  }
});
