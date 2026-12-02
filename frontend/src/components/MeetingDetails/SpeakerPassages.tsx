import type { SpeakerText } from '@/types';

export function SpeakerPassages({ groups }: { groups: SpeakerText[] }) {
  return <div className="text-base text-gray-800 leading-relaxed">
    {groups.map((part, index) => (
      <p key={index} data-attribution={part.kind} data-speaker-id={part.speaker_id}>
        <span className="mr-2 rounded bg-gray-100 px-1.5 py-0.5 text-xs font-medium text-gray-700">{part.label}</span>{part.text.trim()}
      </p>
    ))}
  </div>;
}
