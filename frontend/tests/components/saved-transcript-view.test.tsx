import { afterEach, beforeEach, expect, test } from 'bun:test';
import { act, create } from 'react-test-renderer';
import { TooltipProvider } from '../../src/components/ui/tooltip';
import { VirtualizedTranscriptView } from '../../src/components/VirtualizedTranscriptView';
import type { SpeakerAssignment } from '../../src/components/MeetingDetails/SpeakerPassages';
import type { SpeakerText, TranscriptSegmentData, TranscriptWordStart } from '../../src/types';
import { buildSpeakerTurns } from '../../src/components/MeetingDetails/speaker-turns';

const maya = { kind: 'speaker', speaker_id: 's1', label: 'Maya' } as const;
const unknown = { kind: 'unknown', label: 'Unknown' } as const;
const segment = (id: string, text: string, speakerText?: SpeakerText[]): TranscriptSegmentData =>
  ({ id, text, timestamp: 63.875, speakerText });

const globals = ['window', 'document'] as const;
const previous = globals.map(key => Object.getOwnPropertyDescriptor(globalThis, key));
beforeEach(() => {
  const window = Object.assign(new EventTarget(), { clearTimeout });
  Object.defineProperty(globalThis, 'window', { configurable: true, value: window });
  Object.defineProperty(globalThis, 'document', { configurable: true, value: new EventTarget() });
});
afterEach(() => {
  globals.forEach((key, index) => {
    const descriptor = previous[index];
    if (descriptor) Object.defineProperty(globalThis, key, descriptor);
    else Reflect.deleteProperty(globalThis, key);
  });
});

test('an empty saved transcript mentions speech only when the recording exists', async () => {
  let view!: ReturnType<typeof create>;
  await act(async () => { view = create(<VirtualizedTranscriptView savedMeetingLayout hasRecording segments={[]} />); });
  try {
    expect(view.root.findAllByType('p').map(p => p.children.join(''))).toEqual(['This transcript is empty. No speech was captured']);
    await act(async () => view.update(<VirtualizedTranscriptView savedMeetingLayout segments={[]} />));
    expect(view.root.findAllByType('p').map(p => p.children.join(''))).toEqual(['This transcript is empty.']);
    await act(async () => view.update(<VirtualizedTranscriptView segments={[]} />));
    expect(view.root.findAllByType('p').map(p => p.children.join(''))).toEqual(['Welcome to meetily!', 'Start recording to see live transcription']);
  } finally { await act(async () => view.unmount()); }
});

test('saved rows keep canonical text, timing and search targets regardless of attribution', async () => {
  const first = 'Um,  first item.';
  const next = '\nNext item!';
  const text = first + next;
  const cases = [
    [segment('confirmed', text, [{ ...maya, text: first }, { ...maya, label: 'Earlier label', text: next }]), 'Maya'],
    [segment('manual', text, [{ ...maya, manual: true, text }]), 'Maya'],
    [segment('mixed', text, [{ ...maya, text: first }, { ...maya, speaker_id: 's2', text: next }]), 'Multiple speakers'],
    [segment('overlap', text, [{ ...maya, text: first }, { kind: 'overlap', label: 'Overlap', text: next }]), 'Unclear speaker'],
    [segment('suggested', text, [{ ...unknown, suggested_speaker_id: 's1', text }]), 'Unclear speaker'],
    [segment('unknown', text, [{ ...unknown, text }]), 'Unclear speaker'],
    [segment('stale', text, [{ ...maya, text: first }]), 'Unclear speaker'],
    [segment('unlabelled', text), undefined],
  ] as const;
  const edited: TranscriptSegmentData[] = [];
  let view!: ReturnType<typeof create>;
  await act(async () => { view = create(<TooltipProvider><VirtualizedTranscriptView
    savedMeetingLayout segments={cases.map(([row]) => row)} onEdit={row => edited.push(row)}
  /></TooltipProvider>); });
  try {
    for (const [index, [row, label]] of cases.entries()) {
      const anchor = view.root.findByProps({ id: `segment-${row.id}` });
      expect(anchor.findAllByType('p').map(p => p.children.join(''))).toEqual([text]);
      expect(anchor.findAllByType('span').map(span => span.children.join(''))).toEqual(label ? ['[01:03]', label] : ['[01:03]']);
      expect(anchor.findAllByProps({ 'aria-expanded': false })).toHaveLength(row.speakerText ? 1 : 0);
      expect(anchor.findAllByType('select')).toHaveLength(0);
      const edit = anchor.findAllByProps({ 'aria-label': 'Edit transcript at [01:03]' });
      expect(edit).toHaveLength(1);
      edit[0].props.onClick();
      expect(edited[index]).toBe(row);
    }
  } finally { await act(async () => view.unmount()); }
});

test('details mount existing controls only while expanded and send the original passage key', async () => {
  const row = segment('mixed', 'First item. Next item.', [
    { ...maya, text: 'First item.' },
    { ...unknown, text: ' Next item.', passage_key: 'original-range-key' },
  ]);
  const calls: Parameters<SpeakerAssignment['assign']>[] = [];
  const saved = { s1: 'Maya', s2: 'Dev' };
  const assignment: SpeakerAssignment = {
    names: { saved, display: saved }, saving: false,
    assign: async (...args) => { calls.push(args); }, rename: async () => {},
  };
  let view!: ReturnType<typeof create>;
  await act(async () => { view = create(<TooltipProvider><VirtualizedTranscriptView
    savedMeetingLayout segments={[row]} speakerAssignment={assignment}
  /></TooltipProvider>); });
  try {
    const toggle = () => view.root.findAllByType('button').find(button => button.props['aria-controls'])!;
    const details = () => view.root.findByProps({ id: toggle().props['aria-controls'] });
    expect(details().props.hidden).toBe(true);
    expect(details().children).toHaveLength(0);
    await act(async () => toggle().props.onClick());
    expect(toggle().props['aria-expanded']).toBe(true);
    expect(details().props.hidden).toBe(false);
    expect(details().findAllByType('button').map(button => button.props['aria-label'])).toEqual(['Rename Maya']);
    const picker = details().findByType('select');
    expect(picker.props['aria-label']).toBe('Assign speaker to this passage');
    await act(async () => picker.props.onChange({ target: { value: 's2' } }));
    expect(calls).toEqual([['mixed', 's2', 'original-range-key']]);
    await act(async () => toggle().props.onClick());
    expect(details().props.hidden).toBe(true);
    expect(details().children).toHaveLength(0);
    expect(view.root.findByType('p').children.join('')).toBe(row.text);
  } finally { await act(async () => view.unmount()); }
});

test('saved text keeps edits without an edit action while live layout keeps its existing cleanup', async () => {
  const row = segment('edited', 'Um,  corrected.\nSecond line.');
  let view!: ReturnType<typeof create>;
  await act(async () => { view = create(<TooltipProvider><VirtualizedTranscriptView
    savedMeetingLayout segments={[row]}
  /></TooltipProvider>); });
  try {
    expect(view.root.findByType('p').children.join('')).toBe(row.text);
    await act(async () => view.update(<TooltipProvider><VirtualizedTranscriptView
      segments={[row]}
    /></TooltipProvider>));
    const live = view.root.findByProps({ id: 'segment-edited' });
    expect(live.findByType('p').children.join('')).toBe('corrected. Second line.');
    expect(live.findByType('p').parent?.parent?.props.className).toBe('flex items-start gap-2 group');
  } finally { await act(async () => view.unmount()); }
});


test('saved speaker turns preserve whole sentences across short timing gaps', async () => {
  const speakerTwo = { ...maya, speaker_id: 's2', label: 'Dev' };
  const groups: SpeakerText[] = [
    { ...unknown, text: 'Nice ', passage_key: 'opening-1' },
    { ...maya, text: 'work. ' },
    { ...speakerTwo, text: 'The door is open. ' },
    { ...maya, text: 'Is that the red door? ' },
    { ...unknown, text: 'Which one ', passage_key: 'opening-2' },
    { ...maya, text: 'is open? ' },
    { ...speakerTwo, text: 'The left one.' },
  ];
  const text = groups.map(group => group.text).join('');
  const times = [58.44, 59, 61.48, 61.8, 62.36, 62.84, 64.84, 65.03, 65.24, 65.32, 65.64, 66.28, 66.6, 66.76, 67.08, 69.48, 70.28, 70.84];
  const row = {
    ...segment('speaker-turns', text, groups),
    speakerWordStarts: Array.from(text.matchAll(/\S+/g), (word, i): TranscriptWordStart =>
      [word.index!, times[i], [0, 11, 12].includes(i) ? 's1' : null]),
  };
  let view!: ReturnType<typeof create>;
  await act(async () => { view = create(<TooltipProvider><VirtualizedTranscriptView savedMeetingLayout segments={[row]} /></TooltipProvider>); });
  try {
    const reader = view.root.findByProps({ id: 'segment-speaker-turns' });
    const paragraphs = reader.findAllByType('p').map(p => p.children.join(''));
    expect(paragraphs.map(p => p.trim())).toEqual([
      'Nice work.', 'The door is open.', 'Is that the red door?', 'Which one is open?', 'The left one.',
    ]);
    expect(paragraphs.join('')).toBe(text);
    expect(reader.findAllByType('span').map(span => span.children.join(''))).toEqual([
      '[00:58]', 'Maya', '[01:01]', 'Dev', '[01:04]', 'Maya', '[01:09]', 'Dev',
    ]);
    expect(reader.findAllByType('select')).toHaveLength(0);
  } finally { await act(async () => view.unmount()); }
});

test('the reader preserves confirmed interruptions and leaves ambiguous openings unassigned', () => {
  const speakerTwo = { ...maya, speaker_id: 's2', label: 'Dev' };
  const text = '🚪 Let me finish. Yes, okay.';
  const groups = [
    { ...unknown, text: '🚪 ' },
    { ...maya, text: 'Let me ' },
    { ...speakerTwo, text: 'finish. ' },
    { kind: 'overlap', label: 'Overlap', text: 'Yes, ' },
    { ...speakerTwo, text: 'okay.' },
  ] satisfies SpeakerText[];
  const words = Array.from(text.matchAll(/\S+/g), (word, i): TranscriptWordStart =>
    [word.index!, 3 + 0.2 * i, i === 0 ? 's2' : null]);
  const turns = buildSpeakerTurns(text, groups, words)!;
  expect(turns.map(turn => turn.speaker?.id)).toEqual([undefined, 's2', undefined]);
  expect(turns.map(turn => turn.sentences.join(''))).toEqual(['🚪 Let me ', 'finish. ', 'Yes, okay.']);
  expect(buildSpeakerTurns(text + ' Edited.', groups, words)).toBeUndefined();
});

test('an audio-supported opening starts the next turn during a sentence', () => {
  const speakerTwo = { ...maya, speaker_id: 's2', label: 'Dev' };
  const text = 'I think we need to— yes, exactly.';
  const groups = [
    { ...maya, text: 'I think we need to— ' },
    { ...unknown, text: 'yes, ' },
    { ...speakerTwo, text: 'exactly.' },
  ];
  const times = [0.1, 0.25, 0.4, 0.6, 0.85, 1, 1.2];
  const words = Array.from(text.matchAll(/\S+/g), (word, i): TranscriptWordStart =>
    [word.index!, times[i], i === 5 ? 's2' : null]);
  const turns = buildSpeakerTurns(text, groups, words)!;
  expect(turns.map(turn => [turn.speaker?.id, turn.start, turn.sentences.join('')])).toEqual([
    ['s1', 0.1, 'I think we need to— '],
    ['s2', 1, 'yes, exactly.'],
  ]);
});

test('the speaker reader retains blank lines emitted as whitespace-only sentences', () => {
  const text = 'First.\n\nSecond.';
  const turns = buildSpeakerTurns(text, [{ ...maya, text }], [[0, 1, null], [8, 2, null]])!;
  expect(turns).toHaveLength(1);
  expect(turns[0].sentences).toEqual(['First.\n\n', 'Second.']);
});

test('whitespace from the next speaker cannot erase the preceding speaker label', () => {
  const speakerTwo = { ...maya, speaker_id: 's2', label: 'Dev' };
  const text = 'Can we start? Yes, we can.';
  const groups = [
    { ...maya, text: 'Can we start?' },
    { ...unknown, text: ' Yes,' },
    { ...speakerTwo, text: ' we can.' },
  ];
  const words = Array.from(text.matchAll(/\S+/g), (word, i): TranscriptWordStart =>
    [word.index!, 1 + 0.2 * i, i === 3 ? 's2' : null]);
  const turns = buildSpeakerTurns(text, groups, words)!;
  expect(turns.map(turn => [turn.speaker?.id, turn.sentences.join('')])).toEqual([
    ['s1', 'Can we start? '], ['s2', 'Yes, we can.'],
  ]);
});

test('a separator adjoining overlap preserves the previous sentence attribution', () => {
  const text = 'Good. At once.';
  const turns = buildSpeakerTurns(text, [
    { ...maya, text: 'Good.' },
    { kind: 'overlap', label: 'Overlap', text: ' At once.' },
  ], [[0, 1, null], [6, 2, null], [9, 2.2, null]])!;
  expect(turns.map(turn => [turn.speaker?.id, turn.sentences.join('')])).toEqual([
    ['s1', 'Good. '], [undefined, 'At once.'],
  ]);
});
