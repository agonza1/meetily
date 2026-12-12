import { expect, test } from 'bun:test';
import { captionSegments } from '../../src/lib/live-captions';

test('revises the same row across a seam without adding a duplicate row', () => {
  const rows = [{ id: '1', text: 'Reference', timestamp: '', caption_continues: false }];
  const tail = { text: 'B', continues: true, epoch: 0, start: 1 };
  expect(captionSegments(rows, tail)).toMatchObject([{ id: '1', text: 'Reference', provisionalText: 'B' }]);
  expect(captionSegments(rows, { ...tail, text: 'B42' })).toMatchObject([{ id: '1', text: 'Reference', provisionalText: 'B42' }]);
  expect(captionSegments([...rows, { ...rows[0], id: '2', text: 'B42', caption_continues: true }], null))
    .toMatchObject([{ id: '1', text: 'Reference B42' }]);
  const committed = [...rows, { ...rows[0], id: '2', text: 'B42', caption_continues: true, sequence_id: 3 }];
  expect(captionSegments(committed, { ...tail, text: 'B42', nextSequence: 3 })[0].provisionalText).toBeUndefined();
});

test('keeps deliberate repeats and new paragraphs', () => {
  const rows = [
    { id: '1', text: 'yes', timestamp: '', caption_continues: false },
    { id: '2', text: 'yes', timestamp: '', caption_continues: true },
    { id: '3', text: 'After the pause', timestamp: '', caption_continues: false },
  ];
  expect(captionSegments(rows, null).map(row => row.text)).toEqual(['yes yes', 'After the pause']);
});
