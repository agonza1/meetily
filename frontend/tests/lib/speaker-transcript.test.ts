import { expect, test } from 'bun:test';
import { speakerTranscriptText } from '../../src/lib/speaker-transcript';

test('copy, export and summary input use current names and retain ambiguous speech', () => {
  const row = { text: 'First then both finally.', speaker_text: [
    { label: 'Alex', text: 'First' },
    { label: 'Overlap', text: ' then both' },
    { label: 'Unknown', text: ' finally.' },
  ] };
  expect(speakerTranscriptText(row)).toBe('Alex: First\nOverlap: then both\nUnknown: finally.');
  expect(speakerTranscriptText({ ...row, text: 'User correction' })).toBe('User correction');
  expect(speakerTranscriptText({ text: 'Unlabeled meeting' })).toBe('Unlabeled meeting');
});
