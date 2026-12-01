import { expect, test } from 'bun:test';
import { act, create } from 'react-test-renderer';
import { TranscriptEditor } from '../../src/components/MeetingDetails/TranscriptEditor';

const segment = { id: 'A-1', text: 'Maya ships Monday.', timestamp: 70 };
test('editing retains a failed draft, prevents blank saves and persists only on Save', async () => {
  const saved: string[] = [];
  let fail = true;
  let cancelled = 0;
  let view!: ReturnType<typeof create>;
  await act(async () => { view = create(<TranscriptEditor segment={segment} onCancel={() => { cancelled++; }} onSave={async text => {
    if (fail) throw 'Transcript changed. Reload the meeting.';
    saved.push(text);
  }} />); });
  try {
    const textarea = () => view.root.findByType('textarea');
    const save = () => view.root.findByType('form').props.onSubmit({ preventDefault() {} });
    expect(textarea().props.value).toBe(segment.text);
    await act(async () => textarea().props.onChange({ target: { value: ' ' } }));
    await act(async () => save());
    expect(saved).toHaveLength(0);
    await act(async () => textarea().props.onChange({ target: { value: 'Maya ships Friday.' } }));
    await act(async () => save());
    expect(textarea().props.value).toBe('Maya ships Friday.');
    expect(view.root.findByProps({ role: 'alert' }).children.join('')).toContain('Transcript changed');
    expect(cancelled).toBe(0);
    fail = false;
    await act(async () => save());
    expect(saved).toEqual(['Maya ships Friday.']);
    expect(cancelled).toBe(1);
  } finally { await act(async () => view.unmount()); }
});

test('Cancel discards a correction without saving, and a keyed meeting change starts with its own text', async () => {
  let saved = 0;
  let cancelled = 0;
  const props = { onSave: async () => { saved++; }, onCancel: () => { cancelled++; } };
  let view!: ReturnType<typeof create>;
  await act(async () => { view = create(<TranscriptEditor key="A-1" segment={segment} {...props} />); });
  try {
    await act(async () => view.root.findByType('textarea').props.onChange({ target: { value: 'Unsaved A' } }));
    await act(async () => view.root.findAllByType('button').find(b => b.props.type === 'button')!.props.onClick());
    expect(saved).toBe(0);
    expect(cancelled).toBe(1);
    await act(async () => view.update(<TranscriptEditor key="B-1" segment={{ id: 'B-1', text: 'B original', timestamp: 15 }} {...props} />));
    expect(view.root.findByType('textarea').props.value).toBe('B original');
  } finally { await act(async () => view.unmount()); }
});

test('remember shows and saves exactly the selected pair, never a freeform edit', async () => {
  const original = { ...segment, text: '\u{1f3a4} maya ships Monday; maya agrees.' };
  const saved: unknown[][] = [];
  let view!: ReturnType<typeof create>;
  await act(async () => {
    view = create(<TranscriptEditor segment={original} onCancel={() => {}} onSave={async (text, pair) => { saved.push([text, pair]); }} />);
  });
  try {
    const textarea = () => view.root.findByType('textarea');
    const remember = () => view.root.findAllByType('button').find(button => button.children.includes('Remember for future transcripts'))!;
    const select = () => textarea().props.onSelect({ currentTarget: { selectionStart: 3, selectionEnd: 7 } });
    const submit = () => view.root.findByType('form').props.onSubmit({ preventDefault() {} });
    expect(remember().props.disabled).toBe(true);
    await act(async () => select());
    expect(remember().props.disabled).toBe(false);
    await act(async () => remember().props.onClick());
    expect(saved).toEqual([]);
    const [heardAs, corrected] = view.root.findAllByType('input');
    expect(heardAs.props.value).toBe('maya');
    await act(async () => corrected.props.onChange({ target: { value: 'Maya' } }));
    await act(async () => submit());
    expect(saved).toEqual([['\u{1f3a4} Maya ships Monday; maya agrees.', { heardAs: 'maya', corrected: 'Maya', startByte: 5 }]]);

    await act(async () => view.root.findAllByType('button').find(button => button.children.includes('Back to editing'))!.props.onClick());
    const multiChange = '\u{1f3a4} Maya ships Friday; maya agrees.';
    await act(async () => textarea().props.onChange({ target: { value: multiChange } }));
    await act(async () => select());
    expect(remember().props.disabled).toBe(true);
    await act(async () => submit());
    expect(saved[1]).toEqual([multiChange, undefined]);
  } finally { await act(async () => view.unmount()); }
});

test('partial words cannot be remembered but can be edited for this meeting', async () => {
  const original = { ...segment, text: 'postgress shipped; e\u0301lan; c++17' };
  const saved: unknown[][] = [];
  let view!: ReturnType<typeof create>;
  await act(async () => {
    view = create(<TranscriptEditor segment={original} onCancel={() => {}} onSave={async (text, pair) => { saved.push([text, pair]); }} />);
  });
  try {
    const textarea = () => view.root.findByType('textarea');
    const remember = () => view.root.findAllByType('button').find(button => button.children.includes('Remember for future transcripts'))!;
    const select = (selectionStart: number, selectionEnd: number) => act(async () => textarea().props.onSelect({ currentTarget: { selectionStart, selectionEnd } }));
    await select(8, 9); // final s of postgress
    expect(remember().props.disabled).toBe(true);
    await select(19, 20); // e without its combining mark
    expect(remember().props.disabled).toBe(true);
    await select(26, 29); // c++ does not require a trailing boundary
    expect(remember().props.disabled).toBe(false);

    await act(async () => textarea().props.onChange({ target: { value: 'postgresq shipped; e\u0301lan; c++17' } }));
    await act(async () => view.root.findByType('form').props.onSubmit({ preventDefault() {} }));
    expect(saved).toEqual([['postgresq shipped; e\u0301lan; c++17', undefined]]);
  } finally { await act(async () => view.unmount()); }
});
