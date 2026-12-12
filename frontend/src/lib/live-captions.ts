import type { Transcript, TranscriptSegmentData } from '@/types';

export interface CaptionTail {
  text: string;
  continues: boolean;
  epoch: number;
  start: number;
  nextSequence?: number;
}

export function captionSegments(transcripts: Transcript[], tail: CaptionTail | null): TranscriptSegmentData[] {
  const rows: TranscriptSegmentData[] = [];
  let lastSequence = -1;
  for (const t of transcripts) {
    lastSequence = Math.max(lastSequence, t.sequence_id ?? -1);
    const last = rows.at(-1);
    if (t.caption_continues && last?.liveCaption && last.text.length < 900) {
      last.text += ` ${t.text}`;
      last.endTime = t.audio_end_time;
    } else {
      rows.push({ id: t.id, timestamp: t.audio_start_time ?? 0, endTime: t.audio_end_time,
        text: t.text, confidence: t.confidence, liveCaption: t.caption_continues !== undefined });
    }
  }
  if (tail?.text && (tail.nextSequence === undefined || lastSequence < tail.nextSequence)) {
    const [first, ...rest] = tail.text.split('\n');
    const last = rows.at(-1);
    if (tail.continues && last?.liveCaption && last.text.length < 900) {
      last.provisionalText = first;
    } else {
      rows.push({ id: 'caption-draft', timestamp: tail.start, text: '', provisionalText: first, liveCaption: true });
    }
    rest.forEach((text, index) => rows.push({ id: `caption-draft-${index}`, timestamp: tail.start,
      text: '', provisionalText: text, liveCaption: true }));
  }
  return rows;
}
