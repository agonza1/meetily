'use client';

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { useCallback, useEffect, useRef, useState } from 'react';
import { ChevronRight, UsersRound } from 'lucide-react';
import { speakerTranscriptText } from '@/lib/speaker-transcript';
import { RememberedSpeakers } from './RememberedSpeakers';
import type { SpeakerNames } from './SpeakerPassages';
import type { PaginatedTranscriptsResponse, Transcript } from '@/types';

type Progress = {
  meeting_id: string;
  stage: 'queued' | 'preparing' | 'downloading' | 'decoding' | 'analyzing' | 'complete' | 'failed' | 'cancelled' | 'skipped';
  current: number;
  total?: number;
  error?: string;
};
type SpeakerState = {
  available: boolean;
  installed: boolean;
  automatic: boolean;
  automatic_retry?: boolean;
  aligned: boolean;
  alignment_notice?: string;
  speakers: Record<string, string>;
  display_names?: Record<string, string>;
  turns: { speaker: string; start: number; end: number }[];
  confirmed_voice_groups?: string[];
  voice_enrollment_tokens?: Record<string, string>;
  job?: Progress;
};

const working = (job?: Progress) => !!job && !['complete', 'failed', 'cancelled', 'skipped'].includes(job.stage);
const button = 'rounded border border-gray-300 bg-white px-2.5 py-1.5 font-medium hover:bg-gray-100 disabled:opacity-50';
function clock(sample: number) {
  const seconds = Math.floor(sample / 16000);
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
}

export function SpeakerControls({ meetingId, isRecording, onLabelsChanged, onSpeakerNamesChanged }: {
  meetingId: string;
  isRecording: boolean;
  onLabelsChanged?: () => Promise<void>;
  onSpeakerNamesChanged?: (names: SpeakerNames) => void;
}) {
  const [state, setState] = useState<SpeakerState>();
  const [job, setJob] = useState<Progress>();
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const [rename, setRename] = useState<{ id: string; name: string }>();
  const [showTurns, setShowTurns] = useState(false);
  const [turnLimit, setTurnLimit] = useState(30);
  const refreshRows = useRef(onLabelsChanged);
  refreshRows.current = onLabelsChanged;
  const load = useCallback(() => invoke<SpeakerState>('speaker_state', { meetingId }), [meetingId]);

  useEffect(() => {
    let disposed = false;
    let revision = 0;
    let queueRevision = 0;
    const refresh = () => {
      const requestedAt = revision;
      return load().then(value => {
        if (disposed) return;
        setState(value);
        // A different meeting's active progress can coexist with this meeting's queued job.
        const ownQueue = value.job?.meeting_id === meetingId && value.job.stage === 'queued';
        if (requestedAt === revision || (ownQueue && requestedAt >= queueRevision)) setJob(value.job);
      });
    };
    const subscription = listen<Progress>('speaker-progress', ({ payload }) => {
      if (disposed) return;
      if (payload.stage === 'queued' && payload.meeting_id !== meetingId) return;
      revision++;
      if (payload.meeting_id === meetingId || !working(payload)) queueRevision = revision;
      if (payload.stage === 'queued' || !working(payload)) {
        if (payload.meeting_id === meetingId && !working(payload)) {
          setCancelling(false);
          setJob(payload);
        }
        void refresh().catch(() => {});
        if (payload.meeting_id === meetingId && payload.stage === 'complete') {
          void refreshRows.current?.().catch(() => { if (!disposed) setError('Labels saved. Reopen the meeting to refresh the transcript.'); });
        }
      } else {
        setJob(previous => working(previous) && previous?.meeting_id === meetingId && payload.meeting_id !== meetingId ? previous : payload);
      }
    });
    const labels = listen<string>('speaker-labels-changed', ({ payload }) => {
      if (disposed || payload !== meetingId) return;
      const refreshNames = load().then(value => { if (!disposed) setState(value); });
      void Promise.all([refreshNames, refreshRows.current?.()])
        .catch(() => { if (!disposed) setError('Name saved. Reopen the meeting to refresh the transcript.'); });
    });
    void Promise.all([subscription, labels]).then(refresh).catch(() => {}); // Older builds and other platforms do not expose this command.
    return () => {
      disposed = true;
      for (const pending of [subscription, labels]) void pending.then(unlisten => unlisten()).catch(() => {});
    };
  }, [load, meetingId]);

  useEffect(() => {
    if (state) onSpeakerNamesChanged?.({ saved: state.speakers, display: state.display_names ?? state.speakers });
  }, [state, onSpeakerNamesChanged]);

  async function perform(action: () => Promise<void>) {
    setSaving(true);
    setError('');
    try { await action(); }
    catch (cause) { setError(String(cause)); }
    finally { setSaving(false); }
  }

  async function exportTranscript() {
    const rows: Transcript[] = [];
    for (;;) {
      const page = await invoke<PaginatedTranscriptsResponse>('api_get_meeting_transcripts', { meetingId, limit: 500, offset: rows.length });
      rows.push(...page.transcripts);
      if (!page.has_more || !page.transcripts.length) break;
    }
    if (!rows.length) throw new Error('There is no transcript to export.');
    const text = rows.map(row => `[${row.audio_start_time == null ? row.timestamp : clock(row.audio_start_time * 16000)}] ${speakerTranscriptText(row)}`).join('\n');
    const url = URL.createObjectURL(new Blob([text], { type: 'text/plain;charset=utf-8' }));
    const link = document.createElement('a');
    link.href = url;
    link.download = 'transcript-with-speakers.txt';
    document.body.appendChild(link);
    link.click();
    link.remove();
    window.setTimeout(() => URL.revokeObjectURL(url), 30_000);
  }

  if (!state) return null;
  const ownJob = job?.meeting_id === meetingId ? job : undefined;
  const busy = working(job);
  const names = Object.entries(state.speakers);
  const status = ownJob?.stage === 'downloading'
    ? `Downloading local speaker pack (${Math.floor(100 * ownJob.current / (ownJob.total || 1))}%)`
    : ownJob?.stage === 'queued' ? 'Waiting for recording or analysis to finish.'
    : ownJob?.stage === 'decoding' ? `Preparing saved audio (${ownJob.current}s)`
    : ownJob?.stage === 'analyzing' ? `Analyzing on this Mac (${ownJob.current}s elapsed)`
    : ownJob?.stage === 'preparing' ? 'Preparing local speaker analysis'
    : ownJob?.stage === 'cancelled' ? 'Cancelled. Existing text and labels were kept.'
    : ownJob?.stage === 'failed' ? ownJob.error
    : state.automatic_retry ? 'The speaker analysis queue was full. Try again when Meetily is idle.'
    : ownJob?.stage === 'complete' ? 'Speaker analysis saved.' : '';

  return (
    <details className="group mt-3 rounded-lg border border-gray-200 bg-gray-50 px-3 py-2 text-sm text-gray-800">
      <summary className="flex cursor-pointer list-none items-center justify-between gap-2 rounded font-medium focus-visible:outline-blue-500 [&::-webkit-details-marker]:hidden">
        <span className="inline-flex items-center gap-1.5"><UsersRound size={15} aria-hidden /> Local speakers</span>
        <ChevronRight size={15} aria-hidden className="text-gray-500 group-open:rotate-90" />
      </summary>
      <div className="mt-2 flex flex-wrap items-center gap-2">
        {state.available ? working(ownJob) ? (
          <button className={button} disabled={cancelling} onClick={() => {
            setCancelling(true);
            void invoke('speaker_cancel', { meetingId }).catch(cause => { setCancelling(false); setError(String(cause)); });
          }}>{cancelling ? 'Cancelling' : 'Cancel analysis'}</button>
        ) : (
          <button className={button} disabled={isRecording || busy || saving} onClick={() => void perform(async () => {
            setJob({ meeting_id: meetingId, stage: 'preparing', current: 0 });
            try { await invoke('speaker_start', { meetingId }); }
            catch (cause) { setJob(undefined); throw cause; }
          })}>{ownJob?.stage === 'failed' || ownJob?.stage === 'cancelled' || (state.automatic_retry && state.installed) ? 'Retry speakers' : names.length ? 'Analyze again' : state.installed ? 'Identify speakers' : 'Download & identify speakers'}</button>
        ) : <span className="text-gray-600">No saved audio available</span>}
        {names.length > 0 && <button className={button} disabled={saving} onClick={() => void perform(exportTranscript)}>Export transcript</button>}
      </div>
      {!state.installed && state.available && <p className="mt-1 text-xs text-gray-600">Download the 36 MB local speaker pack to enable analysis. Only the model and helper are downloaded; audio stays on this Mac.</p>}
      <label className="mt-2 inline-flex items-center gap-1.5 text-xs">
        <input type="checkbox" checked={state.automatic} disabled={saving} onChange={event => {
          const enabled = event.target.checked;
          void perform(async () => { await invoke('speaker_set_automatic', { enabled }); setState(await load()); });
        }} /> Analyze after transcription finishes
      </label>
      {(status || (busy && !ownJob)) && <p role="status" className="mt-1 text-xs">{status || 'A different meeting is being analyzed.'}</p>}
      {error && <p role="alert" className="mt-1 text-xs text-red-700">{error}</p>}
      {names.length > 0 && <div className="mt-2 flex max-h-24 flex-wrap gap-1.5 overflow-auto">
        {names.map(([id, name]) => <button key={id} className={button} title={`Rename ${state.display_names?.[id] ?? name}`} onClick={() => setRename({ id, name })}>{state.display_names?.[id] ?? name}</button>)}
      </div>}
      {rename && <form className="mt-2 flex flex-wrap items-center gap-2" onSubmit={event => {
        event.preventDefault();
        void perform(async () => {
          await invoke('speaker_rename', { meetingId, speakerId: rename.id, name: rename.name });
          setRename(undefined);
        });
      }}>
        <label>Speaker name <input className="rounded border px-2 py-1" value={rename.name} maxLength={80} onChange={event => setRename({ ...rename, name: event.target.value })} /></label>
        <button className={button} disabled={saving || !rename.name.trim()}>Save name</button>
        <button type="button" className={button} onClick={() => setRename(undefined)}>Cancel rename</button>
      </form>}
      {state.alignment_notice && <p className="mt-2 text-xs text-gray-600">{state.alignment_notice}</p>}
      {!isRecording && (state.turns.length > 0 || state.aligned) && <RememberedSpeakers meetingId={meetingId}
        names={state.speakers} displayNames={state.display_names} enrollmentTokens={state.voice_enrollment_tokens}
        disabled={busy || saving} aligned={state.aligned} confirmed={state.confirmed_voice_groups ?? []} button={button} />}
      {state.turns.length > 0 && <div className="mt-2 text-xs">
        <button type="button" className="underline" aria-expanded={showTurns} onClick={() => setShowTurns(!showTurns)}>{showTurns ? 'Hide audio timeline' : 'Show audio timeline'}</button>
        {showTurns && <div className="mt-1 max-h-28 overflow-auto">
          <p>Intersecting times indicate overlapping speech.</p>
          <ol>{state.turns.slice(0, turnLimit).map((turn, i) => <li key={i}>{clock(turn.start)}–{clock(turn.end)}: {state.display_names?.[turn.speaker] ?? state.speakers[turn.speaker]}</li>)}</ol>
          {turnLimit < state.turns.length && <button type="button" className="underline" onClick={() => setTurnLimit(turnLimit + 30)}>Show more turns</button>}
        </div>}
      </div>}
    </details>
  );
}
