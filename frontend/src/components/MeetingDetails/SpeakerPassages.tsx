import type { SpeakerText } from '@/types';

export interface SpeakerAssignment {
  names: Record<string, string>;
  saving: boolean;
  assign: (transcriptId: string, speakerId: string | null, passageKey?: string) => void;
}

const labelClass = 'mr-2 rounded bg-gray-100 px-1.5 py-0.5 text-xs font-medium text-gray-700';

export function SpeakerPassages({ groups, transcriptId, assignment }: {
  groups: SpeakerText[];
  transcriptId?: string;
  assignment?: SpeakerAssignment;
}) {
  return <div className="text-base text-gray-800 leading-relaxed">
    {groups.map((part, index) => (
      <p key={index} data-attribution={part.kind} data-speaker-id={part.speaker_id}>
        {transcriptId && assignment && (groups.length === 1 || part.passage_key) && (part.kind === 'unknown' || part.manual) ? (
          <select
            aria-label={part.manual ? 'Change assigned speaker' : part.passage_key ? 'Assign speaker to this passage' : 'Assign speaker to this transcript row'}
            className={`${labelClass} max-w-48 cursor-pointer border border-transparent hover:border-gray-300 focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-wait`}
            value={part.manual ? part.speaker_id : ''}
            disabled={assignment.saving}
            onChange={event => assignment.assign(transcriptId, event.target.value || null, part.passage_key)}
          >
            <option value="">{part.manual ? 'Automatic' : 'Unknown'}</option>
            {Object.entries(assignment.names).map(([id, name]) => <option key={id} value={id}>{name}</option>)}
          </select>
        ) : <span className={labelClass}>{part.label}</span>}
        {part.text.trim()}
      </p>
    ))}
  </div>;
}
