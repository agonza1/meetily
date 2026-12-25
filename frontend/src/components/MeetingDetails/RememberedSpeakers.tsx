'use client';

import { invoke } from '@tauri-apps/api/core';
import { useEffect, useRef, useState } from 'react';

type Names = Record<string, string>;
type Proposal = { id: string; group: string; name: string; examples: [number, number][] };
type Settings = { paused: boolean; profiles: [string, string][] };
type SettingAction = { kind: 'pause'; paused: boolean } | { kind: 'forget'; id: string } | { kind: 'forget_all' };
type ReviewAction = { kind: 'confirm' | 'dismiss'; id: string } | { kind: 'undo'; group: string };

function clock(samples: number) {
  const s = Math.floor(samples / 16000);
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
}

export function RememberedSpeakerSettings(props: { disabled: boolean; button: string }) {
  const [supported, setSupported] = useState(false);
  useEffect(() => {
    let mounted = true;
    void invoke<boolean>('speaker_memory_supported').then(value => {
      if (mounted) setSupported(value === true);
    }).catch(() => {});
    return () => { mounted = false; };
  }, []);
  return supported ? <RememberedSpeakers {...props} /> : null;
}

export function RememberedSpeakers({ meetingId, names = {}, displayNames = names, enrollmentTokens = {}, disabled, aligned = false, confirmed = [], button }: {
  meetingId?: string;
  names?: Names;
  displayNames?: Names;
  enrollmentTokens?: Record<string, string>;
  disabled: boolean;
  aligned?: boolean;
  confirmed?: string[];
  button: string;
}) {
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [speaker, setSpeaker] = useState('');
  const [consentedScope, setConsentedScope] = useState<string>();
  const [settings, setSettings] = useState<Settings>();
  const [suggestions, setSuggestions] = useState<Proposal[]>([]);
  const [review, setReview] = useState<string>();
  const inFlight = useRef(false);
  const blocked = disabled || busy;
  const eligible = Object.entries(names).filter(([id]) => enrollmentTokens[id]);
  const displayedName = displayNames[speaker] ?? names[speaker];
  const analysisToken = enrollmentTokens[speaker];
  const scope = meetingId && aligned && analysisToken && displayedName && eligible.some(([id]) => id === speaker)
    ? JSON.stringify([meetingId, speaker, displayedName, analysisToken]) : undefined;
  const consent = scope !== undefined && consentedScope === scope;
  useEffect(() => { setConsentedScope(undefined); }, [scope]);
  const current = suggestions.find(p => p.id === review);

  async function perform(action: () => Promise<void>) {
    if (disabled || inFlight.current) return;
    inFlight.current = true;
    setBusy(true);
    setError('');
    setNotice('');
    try { await action(); }
    catch (cause) { setError(String(cause)); }
    finally { inFlight.current = false; setBusy(false); }
  }

  async function configure(action?: SettingAction) {
    const result = await invoke<Settings>('speaker_memory_settings', { action });
    setSettings(result);
    if (action) { setSuggestions([]); setReview(undefined); }
  }

  async function decide(action: ReviewAction) {
    await invoke('speaker_memory_review', { meetingId, action });
    if ('id' in action) setSuggestions(items => items.filter(p => p.id !== action.id));
    setReview(undefined);
    setNotice(action.kind === 'confirm' ? 'Name confirmed for this group only.' : action.kind === 'dismiss' ? 'Suggestion dismissed. No labels changed.' : 'Confirmation undone.');
  }

  return <div className="mt-3 border-t border-gray-200 pt-2 text-xs">
    <button type="button" className="font-medium underline" aria-expanded={open} onClick={() => {
      setOpen(!open);
      if (!open && !settings && !disabled) void perform(() => configure());
    }}>Remembered voices</button>
    {open && <div className="mt-2 space-y-2">
      <p>Voice profiles stay in this Mac&apos;s Keychain. Only a name you confirm is applied, and only to the reviewed group in this meeting.</p>
      {meetingId && (aligned ? <>
        {eligible.length > 0 && <form className="rounded border border-gray-200 bg-white p-2" onSubmit={event => {
          event.preventDefault();
          if (!consent || !scope) return;
          void perform(async () => {
            await invoke('speaker_remember', { meetingId, speakerId: speaker, displayedName, analysisToken, consent: true });
            setConsentedScope(undefined);
            setSpeaker('');
            setSuggestions([]);
            setReview(undefined);
            await configure();
            setNotice('Voice remembered. No transcript labels changed.');
          });
        }}>
          <label className="block">Speaker to remember <select className="rounded border p-1" value={speaker} disabled={blocked} onChange={event => {
            setSpeaker(event.target.value);
            setConsentedScope(undefined);
          }}>
            <option value="">Select a manually named speaker</option>
            {eligible.map(([id, name]) => <option key={id} value={id}>{displayNames[id] ?? name}</option>)}
          </select></label>
          <label className="mt-1 block"><input type="checkbox" checked={consent} disabled={blocked || !scope} onChange={e => setConsentedScope(e.target.checked ? scope : undefined)} /> I have {displayedName ? `${displayedName}'s` : "this speaker's"} consent to remember their voice on this Mac.</label>
          <p className="mt-1 text-gray-600">First use may download the 30 MB voice model. Audio is never sent.</p>
          <button type="submit" className={button} disabled={blocked || !consent || !speaker}>Remember this voice</button>
        </form>}
        <button type="button" className={button} disabled={blocked || settings?.paused || settings?.profiles.length === 0} onClick={() => void perform(async () => {
          setSuggestions([]);
          setReview(undefined);
          const result = await invoke<{ proposals: Proposal[]; paused: boolean }>('speaker_memory_suggest', { meetingId });
          setSuggestions(result.proposals);
          setNotice(result.paused ? 'Voice suggestions are paused.' : result.proposals.length === 0 ? 'No reliable matches. You can name speakers manually.' : 'Review each suggestion before assigning a name.');
        })}>Find name suggestions</button>
        {suggestions.map((proposal) => <div key={proposal.id} className="flex flex-wrap items-center gap-2 rounded border border-gray-200 bg-white p-2">
          <span>{names[proposal.group]}: Suggested {proposal.name}</span>
          <button type="button" className={button} disabled={blocked} onClick={() => setReview(proposal.id)}>Review {proposal.name}</button>
          <button type="button" className={button} disabled={blocked} onClick={() => void perform(() => decide({ kind: 'dismiss', id: proposal.id }))}>Dismiss</button>
        </div>)}
        {current && <section aria-label="Review a suggested speaker" className="rounded border border-gray-300 bg-white p-2">
          <p className="font-medium">Use {current.name} for {names[current.group]}?</p>
          <p>Check the recording at {current.examples.map(([start, end]) => `${clock(start)} to ${clock(end)}`).join(', ')}. Groups may include speech from other people.</p>
          <div className="mt-2 flex flex-wrap gap-2">
            <button type="button" className={button} disabled={blocked} onClick={() => void perform(() => decide({ kind: 'confirm', id: current.id }))}>Confirm name for this group</button>
            <button type="button" className={button} disabled={blocked} onClick={() => void perform(() => decide({ kind: 'dismiss', id: current.id }))}>Reject suggestion</button>
            <button type="button" className={button} onClick={() => setReview(undefined)}>Cancel review</button>
          </div>
          <p className="mt-1">To use a different name, dismiss the suggestion and rename the group in Local speakers.</p>
        </section>}
        {confirmed.map(group => <button key={group} type="button" className={button} disabled={blocked} onClick={() => void perform(() => decide({ kind: 'undo', group }))}>Undo confirmed name: {names[group]}</button>)}
      </> : <p>Analyze this saved meeting with verified audio timing before remembering or reviewing voices.</p>)}
      {settings && <div className="flex flex-wrap items-center gap-2">
        <button type="button" className={button} disabled={blocked} onClick={() => void perform(() => configure({ kind: 'pause', paused: !settings.paused }))}>{settings.paused ? 'Resume voice suggestions' : 'Pause voice suggestions'}</button>
        {settings.profiles.map(([id, name]) => {
          const sameName = settings.profiles.filter(([, other]) => other === name);
          const prefix = id.slice(0, 8);
          const label = sameName.length === 1 ? name : `${name} (profile ${sameName.filter(([other]) => other.startsWith(prefix)).length === 1 ? prefix : id})`;
          return <button key={id} type="button" className={button} disabled={blocked} onClick={() => void perform(() => configure({ kind: 'forget', id }))}>Forget voice: {label}</button>;
        })}
      </div>}
      {!meetingId && error && !settings && <button type="button" className={button} disabled={blocked} onClick={() => {
        if (window.confirm('Delete all remembered voice profiles on this Mac? Existing confirmed transcript labels will stay.')) {
          void perform(() => configure({ kind: 'forget_all' }));
        }
      }}>Forget all saved voices</button>}
      {busy && <p role="status">Working locally...</p>}
      {notice && <p role="status">{notice}</p>}
      {error && <p role="alert" className="text-red-700">{error}</p>}
    </div>}
  </div>;
}
