import { useId, useMemo, useState, type ReactNode } from 'react';
import { ChevronRight } from 'lucide-react';
import type { SpeakerText, TranscriptWordStart } from '@/types';
import { buildSpeakerTurns } from './speaker-turns';
import { SpeakerPassages, type SpeakerAssignment, type SpeakerNames } from './SpeakerPassages';

function rowSpeaker(text: string, groups?: SpeakerText[], names?: SpeakerNames['display']) {
  if (!groups?.length) return;

  let first: SpeakerText | undefined;
  let multiple = false;
  let uncertain = false;
  let offset = 0;
  for (const part of groups) {
    // Verify coverage of the canonical text without rebuilding it from passages.
    if (!text.startsWith(part.text, offset)) return { label: 'Unclear speaker' };
    offset += part.text.length;
    if (part.kind !== 'speaker' || !part.speaker_id || part.suggested_speaker_id) {
      uncertain = true;
    } else if (!first) {
      first = part;
    } else if (first.speaker_id !== part.speaker_id) {
      multiple = true;
    }
  }
  if (offset !== text.length) return { label: 'Unclear speaker' };
  if (multiple) return { label: 'Multiple speakers' };
  if (uncertain || !first?.speaker_id) return { label: 'Unclear speaker' };
  return { label: names?.[first.speaker_id] ?? first.label, confirmed: true };
}

export function SavedTranscriptContent({ id, text, groups, assignment, wordStarts, timestamp, renderTimestamp, editControl }: {
  id: string;
  text: string;
  groups?: SpeakerText[];
  assignment?: SpeakerAssignment;
  wordStarts?: TranscriptWordStart[];
  timestamp: ReactNode;
  renderTimestamp: (time: number) => ReactNode;
  editControl?: ReactNode;
}) {
  const [expanded, setExpanded] = useState(false);
  const detailsId = useId();
  const names = assignment?.names.display;
  const turns = useMemo(() => buildSpeakerTurns(text, groups, wordStarts), [text, groups, wordStarts]);
  const speaker = useMemo(() => turns ? undefined : rowSpeaker(text, groups, names), [text, groups, names, turns]);
  const controls = (
    <div className="ml-auto flex flex-wrap items-center gap-x-1">
      {!!groups?.length && (
        <button type="button" aria-expanded={expanded} aria-controls={detailsId}
          onClick={() => setExpanded(open => !open)}
          className="inline-flex items-center gap-0.5 rounded px-1 py-0.5 text-xs text-gray-500 hover:bg-gray-100 hover:text-gray-800 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-blue-500">
          <ChevronRight size={12} aria-hidden="true" className={expanded ? 'rotate-90' : undefined} />
          {turns ? 'Review speakers' : 'Speaker details'}
        </button>
      )}
      {editControl}
    </div>
  );
  const header = 'mb-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5';
  const textClass = 'whitespace-pre-wrap break-words text-base leading-relaxed text-gray-800';

  return (
    <>
      {turns ? (
        <div className="space-y-2.5">
          {turns.map((turn, index) => (
            <div key={index}>
              <div className={header}>
                {renderTimestamp(turn.start)}
                {turn.speaker && <span className="min-w-0 break-words text-sm font-medium text-gray-800">
                  {names?.[turn.speaker.id] ?? turn.speaker.label}
                </span>}
                {index === 0 && controls}
              </div>
              <div className="border-l border-gray-200 pl-2">
                {turn.sentences.map((sentence, i) => <p className={textClass} key={i}>{sentence}</p>)}
              </div>
            </div>
          ))}
        </div>
      ) : (
        <>
          <div className={header}>
            {timestamp}
            {speaker && <span className={`min-w-0 break-words text-sm ${speaker.confirmed ? 'font-medium text-gray-800' : 'text-gray-500'}`}>{speaker.label}</span>}
            {controls}
          </div>
          <p className={textClass}>{text}</p>
        </>
      )}
      {!!groups?.length && (
        <div id={detailsId} hidden={!expanded} className="mt-2 space-y-1 break-words border-l border-gray-200 pl-3">
          {expanded && <SpeakerPassages groups={groups} transcriptId={id} assignment={assignment} />}
        </div>
      )}
    </>
  );
}
