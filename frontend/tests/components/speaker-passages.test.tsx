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
