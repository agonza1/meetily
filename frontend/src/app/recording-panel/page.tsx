'use client';

import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { emitTo, listen, type UnlistenFn } from '@tauri-apps/api/event';
import { AudioLines, CircleAlert, LoaderCircle, Mic, Pause, Play, Settings, Square, Volume2, X } from 'lucide-react';
import { Button } from '@/components/ui/button';
import { CallEndPrompt } from '@/components/CallEndPrompt';
import { NativeCallSettings } from '@/components/NativeCallSettings';
import { respondToNativeCallEnd, useNativeCallEnd } from '@/hooks/useNativeCallEnd';
import { saveNative } from '@/lib/nativeCallDetection';
import {
  COMPANION_ACTION,
  COMPANION_REQUEST,
  COMPANION_SNAPSHOT,
  COMPANION_VISIBLE_CALL,
  COMPANION_WINDOW,
  type CompanionAction,
  type CompanionSnapshot,
} from '@/lib/recordingCompanion';

const phases = {
  idle: { label: 'Ready to record', color: 'bg-slate-400' },
  starting: { label: 'Starting recording…', color: 'bg-blue-500' },
  recording: { label: 'Recording', color: 'bg-red-500' },
  paused: { label: 'Paused', color: 'bg-amber-500' },
  saving: { label: 'Saving recording…', color: 'bg-blue-500' },
  error: { label: 'Recording needs attention', color: 'bg-red-500' },
} satisfies Record<CompanionSnapshot['phase'], { label: string; color: string }>;

function formatElapsed(seconds: number) {
  const total = Math.max(0, Math.floor(seconds));
  const hours = Math.floor(total / 3600);
  const minutes = Math.floor(total / 60) % 60;
  const format = (part: number) => String(part).padStart(2, '0');

  return hours ? `${hours}:${format(minutes)}:${format(total % 60)}` : `${format(minutes)}:${format(total % 60)}`;
}

function hidePanel() {
  reportVisibleCall(null);
  void invoke('hide_recording_companion').catch(console.error);
}

function reportVisibleCall(family: number | null) {
  void emitTo('main', COMPANION_VISIBLE_CALL, family).catch(console.error);
}

function useRecordingLevels(recording: boolean): [number, number] {
  const [levels, setLevels] = useState<[number, number]>([0, 0]);
  useEffect(() => {
    if (!recording) {
      setLevels([0, 0]);
      return;
    }
    let stopped = false;
    let timer: number | undefined;
    const poll = async () => {
      try {
        if (!document.hidden) {
          const next = await invoke<[number, number]>('get_recording_audio_levels');
          if (!stopped) setLevels(next);
        }
      } catch {
        if (!stopped) setLevels([0, 0]);
      }
      if (!stopped) timer = window.setTimeout(poll, 150);
    };
    void poll();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [recording]);

  return recording ? levels : [0, 0];
}

function CaptureMeter({ label, rms, color }: { label: string; rms: number; color: string }) {
  const percent = Math.round(100 * Math.log10(1 + 9 * Math.min(1, Math.max(0, rms))));
  return (
    <div className="flex items-center gap-1.5">
      <span className="w-8 text-right text-[10px] font-medium leading-none text-slate-600">{label}</span>
      <div role="meter" aria-label={label === 'Mic' ? 'Microphone level' : 'System audio level'} aria-valuemin={0} aria-valuemax={100} aria-valuenow={percent}
        className="h-1.5 w-9 overflow-hidden rounded-full bg-slate-200">
        <div aria-hidden className={color + ' h-full rounded-full motion-safe:transition-[width] motion-safe:duration-150'} style={{ width: percent + '%' }} />
      </div>
    </div>
  );
}

function AudioSource({ kind, device, available, receiving, paused }: {
  kind: 'microphone' | 'system';
  device: string;
  available?: boolean;
  receiving: boolean;
  paused: boolean;
}) {
  const Icon = kind === 'microphone' ? Mic : Volume2;
  const label = kind === 'microphone' ? 'Microphone' : 'System audio';
  const status = paused ? 'Paused' : !available ? 'Unavailable' : receiving ? 'Receiving audio' : 'Quiet';
  const statusColor = paused || (available && !receiving) ? 'text-slate-500' : !available ? 'text-red-700' :
    kind === 'microphone' ? 'text-blue-700' : 'text-emerald-700';
  return (
    <div className="flex min-w-0 items-center gap-2.5 py-1.5">
      <span className="grid size-8 shrink-0 place-items-center rounded-lg bg-slate-100 text-slate-600">
        <Icon aria-hidden className="size-4" />
      </span>
      <div className="min-w-0 flex-1 leading-tight">
        <div className="text-[11px] font-medium text-slate-500">{label}</div>
        <div className="truncate text-sm text-slate-900" title={device}>{device || 'Default'}</div>
      </div>
      {available !== undefined && (
        <span className={'shrink-0 text-[11px] font-medium ' + statusColor}>{status}</span>
      )}
    </div>
  );
}

export default function RecordingCompanionPage() {
  const [snapshot, setSnapshot] = useState<CompanionSnapshot | null>(null);
  const [waiting, setWaiting] = useState(true);
  const [deliveryError, setDeliveryError] = useState(false);

  useEffect(() => {
    let disposed = false;
    let unlisten: UnlistenFn | undefined;
    const request = () => void emitTo('main', COMPANION_REQUEST).catch(console.error);
    const timeout = window.setTimeout(() => setWaiting(false), 1800);

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') hidePanel();
    };

    void listen<CompanionSnapshot>(COMPANION_SNAPSHOT, ({ payload }) => {
      if (!disposed) {
        setSnapshot(payload);
        setWaiting(false);
      }
    }, { target: COMPANION_WINDOW }).then(removeListener => {
      if (disposed) {
        removeListener();
        return;
      }
      unlisten = removeListener;
      request();
      window.addEventListener('focus', request);
    }).catch(() => {
      if (!disposed) setWaiting(false);
    });

    window.addEventListener('keydown', onKeyDown);
    return () => {
      disposed = true;
      unlisten?.();
      window.clearTimeout(timeout);
      window.removeEventListener('focus', request);
      window.removeEventListener('keydown', onKeyDown);
    };
  }, []);

  useEffect(() => {
    const family = snapshot?.native.autoStart ? snapshot.nativeFamily : null;
    const report = () => {
      if (document.hidden) reportVisibleCall(null);
      else if (family !== null) reportVisibleCall(family);
    };
    report();
    document.addEventListener('visibilitychange', report);
    return () => document.removeEventListener('visibilitychange', report);
  }, [snapshot?.native.autoStart, snapshot?.nativeFamily]);

  function send(action: CompanionAction) {
    setDeliveryError(false);
    void emitTo('main', COMPANION_ACTION, action).catch(() => setDeliveryError(true));
  }

  const phase = snapshot ? phases[snapshot.phase] : null;
  const active = snapshot?.phase === 'recording' || snapshot?.phase === 'paused';
  const transitioning = snapshot?.phase === 'starting' || snapshot?.phase === 'saving';
  const endOffer = useNativeCallEnd();
  const [micLevel, systemLevel] = useRecordingLevels(snapshot?.phase === 'recording');
  const paused = snapshot?.phase === 'paused';
  // Ignore the near-silent floor while keeping speech and quiet playback visible.
  const micSignal = micLevel >= 0.003 ? micLevel : 0;
  const systemSignal = systemLevel >= 0.003 ? systemLevel : 0;

  return (
    <main className="h-screen overflow-y-auto bg-slate-50 text-slate-950">
      <header className="flex h-[54px] items-center gap-2.5 border-b border-slate-200 bg-white px-4">
        <div aria-hidden className="grid size-8 place-items-center rounded-lg bg-slate-900 text-white">
          <AudioLines className="size-[17px]" />
        </div>
        <h1 className="flex-1 text-base font-semibold tracking-tight">Meetily</h1>
        {active && (
          <div className="space-y-1.5">
            <CaptureMeter label="Mic" rms={micSignal} color="bg-blue-600" />
            <CaptureMeter label="System" rms={systemSignal} color="bg-emerald-600" />
          </div>
        )}
        <Button type="button" size="sm" variant="ghost" disabled={!snapshot} onClick={() => send({ type: 'settings' })}>
          <Settings aria-hidden className="size-4" /> Settings
        </Button>
        <Button type="button" size="icon" variant="ghost" className="size-7 text-slate-500" aria-label="Close recording panel" onClick={hidePanel}>
          <X aria-hidden />
        </Button>
      </header>

      {snapshot && phase ? (
        <div className="space-y-3 p-4">
          <section aria-label="Recording" className="space-y-2.5 rounded-xl border border-slate-200 bg-white p-3.5">
            <div className="flex flex-wrap items-center justify-between gap-1.5">
              <div role="status" className="flex min-w-0 items-center gap-2 text-base font-semibold">
                {transitioning ? (
                  <LoaderCircle aria-hidden className="size-4 shrink-0 animate-spin text-blue-600 motion-reduce:animate-none" />
                ) : <span aria-hidden className={`size-2 shrink-0 rounded-full ${phase.color}`} />}
                {phase.label}
              </div>
              {(active || snapshot.phase === 'saving') && (
                <span aria-label="Elapsed recording time" className="font-mono text-sm font-medium tabular-nums text-slate-600">{formatElapsed(snapshot.elapsedSeconds)}</span>
              )}
            </div>
            {snapshot.message && <p className="break-words text-xs leading-snug text-slate-600">{snapshot.message}</p>}
            {active && (
              <div className="flex gap-2">
                <Button type="button" size="sm" variant="outline" className="flex-1" disabled={snapshot.busy} onClick={() => send({ type: snapshot.phase === 'paused' ? 'resume' : 'pause' })}>
                  {snapshot.phase === 'paused' ? <><Play aria-hidden /> Resume</> : <><Pause aria-hidden /> Pause</>}
                </Button>
                {!endOffer && (
                  <Button type="button" size="sm" variant="destructive" className="flex-1" disabled={snapshot.busy} onClick={() => send({ type: 'stop' })}>
                    <Square aria-hidden /> Stop
                  </Button>
                )}
              </div>
            )}
            {snapshot.nativeFamily !== null && <div className="space-y-2"><p>Possible call detected. {snapshot.nativeStatus}</p>
              <Button onClick={() => send({ type: 'native-offer', family: snapshot.nativeFamily!, record: true })}>Start recording</Button>
              <Button variant="outline" onClick={() => send({ type: 'native-offer', family: snapshot.nativeFamily!, record: false })}>Cancel</Button>
            </div>}
            {!active && !transitioning && snapshot.nativeFamily === null && (
              <Button type="button" size="sm" variant="destructive" className="w-full" disabled={snapshot.busy} onClick={() => send({ type: 'start' })}>
                <Mic aria-hidden /> Start recording
              </Button>
            )}
            {deliveryError && (
              <div role="alert" className="flex items-start gap-1.5 text-xs text-red-700">
                <CircleAlert aria-hidden className="size-3.5 shrink-0" /> Could not reach Meetily. Try opening the panel again.
              </div>
            )}
          </section>

          <section aria-label="Audio sources" className="divide-y divide-slate-100 rounded-xl border border-slate-200 bg-white px-3 py-0.5">
            <AudioSource kind="microphone" device={snapshot.microphone} available={active ? snapshot.microphoneAvailable : undefined} receiving={micSignal > 0} paused={paused} />
            <AudioSource kind="system" device={snapshot.systemAudio} available={active ? snapshot.systemAvailable : undefined} receiving={systemSignal > 0} paused={paused} />
          </section>

          <NativeCallSettings prefs={snapshot.native} status={snapshot.nativeStatus} update={(key, value) => {
            void saveNative(key, value).catch(() => setDeliveryError(true));
          }} />
        </div>
      ) : (
        <div className="space-y-3 p-4">
          <p role="status" className="flex items-center gap-2 text-sm text-slate-600">
            {waiting && <LoaderCircle aria-hidden className="size-4 animate-spin motion-reduce:animate-none" />}
            {waiting ? 'Connecting to Meetily…' : 'Open Meetily to finish setup or reconnect.'}
          </p>
          {!waiting && (
            <Button type="button" size="sm" variant="outline" onClick={() => {
              setDeliveryError(false);
              void invoke('open_recording_companion_settings').catch(() => setDeliveryError(true));
            }}>
              Open Meetily
            </Button>
          )}
          {deliveryError && <p role="alert" className="text-xs text-red-700">Could not open Meetily.</p>}
        </div>
      )}
      {endOffer && <section className="p-4" aria-label="Detected call ended">
        <CallEndPrompt seconds={endOffer.seconds} busy={false} respond={save => {
          setDeliveryError(false);
          void respondToNativeCallEnd(endOffer.recordingId, save).catch(() => setDeliveryError(true));
        }} />
      </section>}
    </main>
  );
}
