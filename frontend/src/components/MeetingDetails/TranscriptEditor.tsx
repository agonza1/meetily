"use client";
import { useState } from 'react';
import type { TranscriptSegmentData } from '@/types';

export interface RememberedCorrection {
  heardAs: string;
  corrected: string;
  startByte: number;
}

// Rust regex's Unicode \w includes marks, connector punctuation and join controls.
const word = '[\\p{Alphabetic}\\p{Mark}\\p{Decimal_Number}\\p{Connector_Punctuation}\\p{Join_Control}]';
const startsWithWord = new RegExp(`^${word}`, 'u');
const endsWithWord = new RegExp(`${word}(?![\\s\\S])`, 'u');
const invalidTermCharacter = new RegExp('[\\p{Control}\\p{Surrogate}]', 'u');

export function TranscriptEditor({ segment, onSave, onCancel }: {
  segment: TranscriptSegmentData;
  onSave: (text: string, remember?: RememberedCorrection) => Promise<void>;
  onCancel: () => void;
}) {
  const [draft, setDraft] = useState(segment.text);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const [selection, setSelection] = useState<[number, number]>([0, 0]);
  const [remember, setRemember] = useState(false);
  const [replacement, setReplacement] = useState('');
  const [start, end] = selection;
  const heardAs = segment.text.slice(start, end);
  const prefix = segment.text.slice(0, start);
  const suffix = segment.text.slice(end);
  const canRemember = draft === segment.text && heardAs.length > 0 && heardAs.trim() === heardAs
    && !invalidTermCharacter.test(heardAs)
    && !(startsWithWord.test(heardAs) && endsWithWord.test(prefix))
    && !(endsWithWord.test(heardAs) && startsWithWord.test(suffix));
  const corrected = replacement.trim();

  async function save(text: string, pair?: RememberedCorrection) {
    if (saving || !text.trim()) return;
    if (text === segment.text) { onCancel(); return; }
    setSaving(true); setError('');
    try { await onSave(text, pair); onCancel(); }
    catch (reason) { setError(typeof reason === 'string' ? reason : 'Could not save the transcript. Try again.'); }
    finally { setSaving(false); }
  }

  return <form aria-label="Edit transcript" className="shrink-0 border-t border-gray-200 p-3 space-y-2" onSubmit={async event => {
    event.preventDefault();
    if (!remember) { await save(draft); return; }
    if (!canRemember || !corrected || corrected === heardAs) return;
    await save(prefix + corrected + suffix, {
      heardAs, corrected, startByte: new TextEncoder().encode(prefix).length,
    });
  }}>
    <label className="block text-sm font-semibold" htmlFor="transcript-edit">Edit transcript · {Math.floor(segment.timestamp / 60)}:{Math.floor(segment.timestamp % 60).toString().padStart(2, '0')}</label>
    <textarea id="transcript-edit" aria-label="Transcript text" autoFocus rows={5} value={draft} disabled={saving} readOnly={remember}
      onSelect={event => { if (!remember) setSelection([event.currentTarget.selectionStart, event.currentTarget.selectionEnd]); }}
      onChange={event => { setDraft(event.target.value); setSelection([0, 0]); }}
      className="w-full rounded-lg border p-2 text-sm focus:outline-none focus:ring-2 focus:ring-blue-500" />
    <p className="text-xs text-gray-500">Saving keeps this timestamp and clears saved chat. Regenerate the summary to include corrections.</p>
    {remember ? <fieldset disabled={saving} className="space-y-2 rounded-lg border bg-gray-50 p-3 text-sm">
      <legend className="px-1 font-semibold">Remember for future transcripts</legend>
      <label className="block">Heard as<input className="mt-1 block w-full rounded border bg-white p-2" value={heardAs} readOnly /></label>
      <label className="block">Corrected term<input autoFocus className="mt-1 block w-full rounded border p-2" maxLength={512} value={replacement} onChange={event => setReplacement(event.target.value)} /></label>
      <p className="text-xs text-gray-600">Replace this selection here and store the pair in Settings &gt; Glossary.</p>
    </fieldset> : <p className="text-xs text-gray-500">Ordinary edits only affect this meeting. To remember a correction, select a whole term before editing.</p>}
    {error && <p role="alert" className="text-sm text-red-700">{error}</p>}
    <div className="flex justify-end gap-2">
      <button type="button" disabled={saving} onClick={onCancel} className="rounded-lg border px-3 py-1.5 text-sm">Cancel</button>
      {remember ? <button type="button" disabled={saving} onClick={() => { setRemember(false); setError(''); }} className="rounded-lg border px-3 py-1.5 text-sm">Back to editing</button>
        : <button type="button" disabled={saving || !canRemember} onClick={() => { setRemember(true); setReplacement(''); setError(''); }} className="rounded-lg border px-3 py-1.5 text-sm disabled:opacity-50">Remember for future transcripts</button>}
      <button type="submit" disabled={saving || (remember ? !canRemember || !corrected || corrected === heardAs : !draft.trim())} className="rounded-lg bg-blue-600 px-3 py-1.5 text-sm text-white disabled:opacity-50">{saving ? 'Saving…' : remember ? 'Save and remember' : 'Save transcript'}</button>
    </div>
  </form>;
}
