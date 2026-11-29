import type { Transcript } from '@/types';

export function speakerTranscriptText(row: Pick<Transcript, 'text' | 'speaker_text'>): string {
  if (!row.speaker_text?.length || row.speaker_text.map(part => part.text).join('') !== row.text) return row.text;
  return row.speaker_text.map(part => `${part.label}: ${part.text.trim()}`).join('\n');
}
