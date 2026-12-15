import { expect, test } from 'bun:test';
import { renderToStaticMarkup } from 'react-dom/server';
import { SpeakerPassages } from '../../src/components/MeetingDetails/SpeakerPassages';
import { speakerTranscriptText } from '../../src/lib/speaker-transcript';
import type { SpeakerText } from '../../src/types';

test('rendering and export keep renamed speakers and ambiguity groups distinct', () => {
  const groups: SpeakerText[] = [
    { kind: 'speaker', speaker_id: 'speaker-1', label: '[speaker-1] Overlap', text: 'First' },
    { kind: 'overlap', label: 'Overlap', text: ' both' },
    { kind: 'speaker', speaker_id: 'speaker-2', label: '[speaker-2] Overlap', text: ' second' },
    { kind: 'unknown', label: 'Unknown', text: ' last' },
  ];
  const html = renderToStaticMarkup(<SpeakerPassages groups={groups} />);
  expect(html.match(/<p /g)).toHaveLength(4);
  expect(html).toContain('data-attribution="speaker" data-speaker-id="speaker-1"');
  expect(html).toContain('data-attribution="speaker" data-speaker-id="speaker-2"');
  expect(html).toContain('data-attribution="overlap"');
  expect(html).toContain('data-attribution="unknown"');
  expect(speakerTranscriptText({ text: 'First both second last', speaker_text: groups })).toBe(
    '[speaker-1] Overlap: First\nOverlap: both\n[speaker-2] Overlap: second\nUnknown: last',
  );
});

test('Unclear and manually assigned passages expose a picker without replacing neighboring labels', () => {
  const unknown = { kind: 'unknown', label: 'Unknown', text: 'Sample text' } as const;
  const alex = { kind: 'speaker', speaker_id: 'speaker-1', label: 'Alex', text: 'Sample text', manual: true } as const;
  const names = { 'speaker-1': 'Alex', 'speaker-2': 'Speaker 2' };
  const assignment = { names: { saved: names, display: names }, saving: false, assign: async () => {}, rename: async () => {} };
  const render = (groups: SpeakerText[]) =>
    renderToStaticMarkup(<SpeakerPassages groups={groups} transcriptId="saved-row" assignment={assignment} />);

  expect(render([unknown])).toContain('aria-label="Assign speaker to this transcript row"');
  expect(render([unknown])).toContain('<option value="speaker-1">Alex</option>');
  expect(render([unknown])).toContain('>Assign speaker</option>');
  expect(render([alex])).toContain('aria-label="Rename Alex"');
  const known = { ...alex, manual: false };
  const mixed = render([known, { ...unknown, passage_key: 'range-key' }]);
  expect(mixed.match(/<select /g)).toHaveLength(1);
  expect(mixed).toContain('aria-label="Assign speaker to this passage"');
  expect(mixed).toContain('data-attribution="speaker" data-speaker-id="speaker-1"');
  const overlap = render([known, { ...unknown, kind: 'overlap', label: 'Overlap', passage_key: 'overlap-key' }]);
  expect(overlap.match(/<select /g)).toHaveLength(1);
  expect(overlap).toContain('aria-label="Assign speaker to this passage"');
  expect(overlap).toContain('data-attribution="overlap"');
  const saved = render([known, { ...alex, passage_key: 'range-key' }]);
  expect(saved.match(/aria-label="Rename Alex"/g)).toHaveLength(2);

  const suggested: SpeakerText = { ...unknown, suggested_speaker_id: 'speaker-2' };
  expect(render([suggested])).toContain('aria-label="Confirm suggested Speaker 2"');
  expect(render([suggested])).toContain('data-attribution="unknown"');
  expect(speakerTranscriptText({ text: suggested.text, speaker_text: [suggested] })).toBe('Unknown: Sample text');
});
