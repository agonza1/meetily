import type { SpeakerText, TranscriptWordStart } from '@/types';

type Speaker = { id: string; label: string };
type Span = { start: number; end: number; speaker?: Speaker; overlap: boolean };
type Turn = { speaker?: Speaker; start: number; end: number; sentences: string[] };

const sentenceSegmenter = typeof Intl.Segmenter === 'function'
  ? new Intl.Segmenter(undefined, { granularity: 'sentence' })
  : undefined;
const MAX_UNCERTAIN_OPENING_WORDS = 2;
const MAX_UNCERTAIN_OPENING_SECONDS = 0.65;
const MAX_TURN_PAUSE_SECONDS = 1.2;

function speakerSpans(text: string, groups: SpeakerText[]): Span[] | undefined {
  let offset = 0;
  const spans: Span[] = [];
  for (const group of groups) {
    if (!text.startsWith(group.text, offset)) return;
    const end = offset + group.text.length;
    if (end !== offset) {
      const speaker = group.kind === 'speaker' && group.speaker_id && !group.suggested_speaker_id
        ? { id: group.speaker_id, label: group.label }
        : undefined;
      spans.push({ start: offset, end, speaker, overlap: group.kind === 'overlap' });
    }
    offset = end;
  }
  if (offset === text.length) return spans;
}

function canAttachOpening(start: number, end: number, speakerId: string, words: TranscriptWordStart[]): boolean {
  const opening = words.filter(([offset]) => start <= offset && offset < end);
  const firstKnownWord = words.find(([offset]) => offset >= end);
  return opening.length > 0 && opening.length <= MAX_UNCERTAIN_OPENING_WORDS
    && !!firstKnownWord && firstKnownWord[1] - opening[0][1] <= MAX_UNCERTAIN_OPENING_SECONDS
    && opening.every(([, , boundarySpeaker]) => boundarySpeaker === speakerId);
}

function hasText(text: string, span: Span): boolean {
  return text.slice(span.start, span.end).trim().length > 0;
}

function sentencePieces(text: string, start: number, end: number, spans: Span[], words: TranscriptWordStart[]): Span[][] {
  const pieces: Span[][] = [];
  let knownSpeaker: string | undefined;
  let current: Span[] = [];
  for (const span of spans) {
    if (span.end <= start) continue;
    if (span.start >= end) break;
    const clipped = { ...span, start: Math.max(start, span.start), end: Math.min(end, span.end) };
    if (span.speaker && hasText(text, clipped)) {
      if (knownSpeaker && knownSpeaker !== span.speaker.id) {
        const opening = current.findLastIndex(prior => (prior.speaker || prior.overlap) && hasText(text, prior)) + 1;
        if (opening < current.length && canAttachOpening(current[opening].start, span.start, span.speaker.id, words)) {
          const prefix = current.splice(opening);
          pieces.push(current);
          current = prefix;
        } else {
          pieces.push(current);
          current = [];
        }
      }
      knownSpeaker = span.speaker.id;
    }
    current.push(clipped);
  }
  if (current.length) pieces.push(current);
  return pieces;
}

function speakerFor(text: string, pieces: Span[], words: TranscriptWordStart[]): Speaker | undefined {
  // A separator may be stored with the following word even when it closes this sentence in the reader.
  const spans = pieces.filter(span => hasText(text, span));
  const firstKnown = spans.findIndex(span => span.speaker);
  if (firstKnown === -1 || spans.some(span => span.overlap)) return;
  const known = spans[firstKnown];
  const speaker = known.speaker!;
  if (spans.slice(firstKnown).some(span => !span.speaker)) return;
  if (firstKnown === 0 || canAttachOpening(spans[0].start, known.start, speaker.id, words)) {
    return speaker;
  }
}

export function buildSpeakerTurns(text: string, groups?: SpeakerText[], wordStarts?: TranscriptWordStart[]): Turn[] | undefined {
  if (!sentenceSegmenter || !groups?.length || !wordStarts?.length) return;
  const spans = speakerSpans(text, groups);
  if (!spans?.length) return;

  const turns: Turn[] = [];
  let wordIndex = 0;
  let leadingWhitespace = '';
  for (const { segment, index } of sentenceSegmenter.segment(text)) {
    const sentenceEnd = index + segment.length;
    const firstWord = wordIndex;
    while (wordIndex < wordStarts.length && wordStarts[wordIndex][0] < sentenceEnd) wordIndex += 1;
    const sentenceWords = wordStarts.slice(firstWord, wordIndex);
    for (const piece of sentencePieces(text, index, sentenceEnd, spans, sentenceWords)) {
      const start = piece[0].start;
      const end = piece[piece.length - 1].end;
      const words = sentenceWords.filter(([offset]) => start <= offset && offset < end);
      const sentence = leadingWhitespace + text.slice(start, end);
      const previous = turns[turns.length - 1];
      if (!sentence.trim()) {
        if (previous) previous.sentences[previous.sentences.length - 1] += sentence;
        else leadingWhitespace = sentence;
        continue;
      }
      if (!words.length) return;
      leadingWhitespace = '';

      const speaker = speakerFor(text, piece, words);
      const startTime = words[0][1];
      const lastWordTime = words[words.length - 1][1];
      if (previous && speaker && previous.speaker?.id === speaker.id && startTime - previous.end <= MAX_TURN_PAUSE_SECONDS) {
        previous.sentences.push(sentence);
        previous.end = lastWordTime;
      } else {
        turns.push({ speaker, start: startTime, end: lastWordTime, sentences: [sentence] });
      }
    }
  }
  if (turns.length) return turns;
}
