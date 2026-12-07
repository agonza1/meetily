import { useState } from 'react';
import { toast } from 'sonner';
import { Popover, PopoverContent, PopoverTrigger } from '@/components/ui/popover';
import type { SpeakerText } from '@/types';

export interface SpeakerNames {
  saved: Record<string, string>;
  display: Record<string, string>;
}

export interface SpeakerAssignment {
  names: SpeakerNames;
  saving: boolean;
  assign: (transcriptId: string, speakerId: string | null, passageKey?: string, name?: string) => Promise<void>;
  rename: (speakerId: string, name: string) => Promise<void>;
}

const labelClass = 'mr-2 rounded bg-gray-100 px-1.5 py-0.5 text-xs font-medium text-gray-700';
const editableLabel = `${labelClass} max-w-48 cursor-pointer border border-transparent hover:border-gray-300 focus-visible:ring-2 focus-visible:ring-blue-500 disabled:cursor-wait`;

function SpeakerNameEditor({ label, name, suggested, saving, save, children }: {
  label: string;
  name: string;
  suggested: boolean;
  saving: boolean;
  save: (name: string) => Promise<void>;
  children?: React.ReactNode;
}) {
  const [open, setOpen] = useState(false);
  const [draft, setDraft] = useState(name);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState('');
  return <Popover open={open} onOpenChange={next => {
    if (pending) return;
    if (next) { setDraft(name); setError(''); }
    setOpen(next);
  }}>
    <PopoverTrigger asChild>
      <button type="button" aria-label={suggested ? `Confirm suggested ${label}` : `Rename ${label}`}
        title={suggested ? 'Suggested from audio timing' : 'Rename speaker'}
        disabled={saving}
        className={`${editableLabel} truncate align-baseline ${suggested ? 'border-dashed border-gray-400' : ''}`}>
        {label}
      </button>
    </PopoverTrigger>
    <PopoverContent align="start" className="w-64 p-2">
      <form className="space-y-2" onSubmit={async event => {
        event.preventDefault();
        if (!draft.trim() || pending || saving) return;
        setPending(true);
        setError('');
        try { await save(draft.trim()); setOpen(false); }
        catch (cause) { setError(String(cause)); }
        finally { setPending(false); }
      }}>
        <div className="flex items-center gap-1.5">
          <input aria-label="Speaker name" placeholder="Enter a name" value={draft} maxLength={80}
            onFocus={event => event.target.select()} onChange={event => setDraft(event.target.value)}
            className="min-w-0 flex-1 rounded border border-gray-300 px-2 py-1 text-sm focus-visible:outline-blue-500" />
          <button type="submit" disabled={pending || saving || !draft.trim()}
            className="rounded bg-blue-600 px-2 py-1 text-sm font-medium text-white disabled:opacity-50">Save</button>
        </div>
        {suggested && <p className="text-xs text-gray-600">Save to confirm this speaker on matching sections in this meeting.</p>}
        {error && <p role="alert" className="text-xs text-red-700">{error}</p>}
        {children}
      </form>
    </PopoverContent>
  </Popover>;
}

export function SpeakerPassages({ groups, transcriptId, assignment }: {
  groups: SpeakerText[];
  transcriptId?: string;
  assignment?: SpeakerAssignment;
}) {
  return <div className="text-base text-gray-800 leading-relaxed">
    {groups.map((part, index) => {
      const id = part.speaker_id ?? part.suggested_speaker_id;
      const suggested = part.kind === 'unknown' && !!part.suggested_speaker_id;
      const name = id && assignment?.names.saved[id];
      const canAssign = transcriptId && assignment && (groups.length === 1 || part.passage_key) && (part.kind === 'unknown' || part.manual);
      const picker = canAssign ? <select
        aria-label={part.manual ? 'Change assigned speaker' : part.passage_key ? 'Assign speaker to this passage' : 'Assign speaker to this transcript row'}
        className={editableLabel}
        value={part.manual ? part.speaker_id : ''}
        disabled={assignment.saving}
        onChange={event => void assignment.assign(transcriptId, event.target.value || null, part.passage_key).catch(cause => toast.error(String(cause)))}
      >
        <option value="">{part.manual ? 'Automatic' : suggested ? 'Choose another speaker' : 'Assign speaker'}</option>
        {Object.entries(assignment.names.display).map(([key, label]) => <option key={key} value={key}>{label}</option>)}
      </select> : undefined;
      const editable = id && name && assignment && transcriptId && (part.kind === 'speaker' || suggested);
      return <p key={part.passage_key ?? index} data-attribution={part.kind} data-speaker-id={part.speaker_id}>
        {editable ? <SpeakerNameEditor key={`${id}:${suggested}`} name={name} suggested={suggested}
          label={assignment.names.display[id] ?? part.label} saving={assignment.saving}
          save={newName => suggested ? assignment.assign(transcriptId, id, part.passage_key, newName) : assignment.rename(id, newName)}>
          {picker}
        </SpeakerNameEditor> : picker ?? <span className={labelClass}>{part.label}</span>}
        {part.text.trim()}
      </p>;
    })}
  </div>;
}
