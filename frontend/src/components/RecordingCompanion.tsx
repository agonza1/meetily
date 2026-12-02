'use client';

import { useEffect, useMemo, useRef, useState } from 'react';
import { useRouter } from 'next/navigation';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { emit, emitTo, listen, type UnlistenFn } from '@tauri-apps/api/event';
import { toast } from 'sonner';
import { CallEndPrompt } from '@/components/CallEndPrompt';
import { Button } from '@/components/ui/button';
import { useConfig } from '@/contexts/ConfigContext';
import { RecordingStatus, useRecordingState } from '@/contexts/RecordingStateContext';
import { useRecordingStart } from '@/hooks/useRecordingStart';
import { cachedDeviceLabel } from '@/lib/audioDevices';
import { recordingService } from '@/services/recordingService';
import { nativeKey, parseNative, publishNativeStatus, saveNative } from '@/lib/nativeCallDetection';
import { useNativeCalls } from '@/hooks/useNativeCalls';
import {
  COMPANION_ACTION, COMPANION_REQUEST, COMPANION_SNAPSHOT, COMPANION_WINDOW,
  isCompanionAction, type CompanionSnapshot,
} from '@/lib/recordingCompanion';

function read(key: string) {
  try { return localStorage.getItem(key); } catch { return null; }
}

export function RecordingCompanion() {
  const [isDesktop, setIsDesktop] = useState(false);
  useEffect(() => {
    setIsDesktop(isTauri());
  }, []);
  return isDesktop ? <DesktopRecordingControls /> : null;
}

function DesktopRecordingControls() {
  const router = useRouter();
  const state = useRecordingState();
  const { selectedDevices } = useConfig();
  const { handleRecordingStart } = useRecordingStart(state.isRecording, () => {}, undefined, false);
  const [native, setNative] = useState(() => parseNative(read(nativeKey)));
  const [controlError, setControlError] = useState<string | null>(null);
  const [pending, setPending] = useState<'start' | 'stop' | 'pause' | null>(null);
  const inFlight = useRef(false);
  const companion = useRef<{ snapshot: CompanionSnapshot; handle: (action: unknown) => void } | null>(null);

  useEffect(() => {
    const refresh = () => setNative(parseNative(read(nativeKey)));
    window.addEventListener(nativeKey, refresh);
    return () => window.removeEventListener(nativeKey, refresh);
  }, []);

  const finalizing = state.isStopping || state.isProcessing || state.isSaving || pending === 'stop';
  const statusError = state.status === RecordingStatus.ERROR ? state.statusMessage : undefined;
  const busy = finalizing || state.isStartingRecording || state.status === RecordingStatus.COMPLETED || pending !== null;
  const callOwner = state.isRecording && !finalizing && !state.isPaused ? state.automaticCallOwner ?? undefined : undefined;
  const nativeCall = useNativeCalls(native, state.isRecording || busy, callOwner,
    (guard, automaticFamily) => void run('start', undefined, guard, automaticFamily),
    recordingId => { if (!busy) void run('stop', recordingId); });
  const nativeStatus = nativeCall.offer ? nativeCall.status : statusError ?? controlError ?? nativeCall.status;
  const nativeFamily = nativeCall.offer?.family ?? null;
  useEffect(() => publishNativeStatus(nativeStatus), [nativeStatus]);
  const endOffer = nativeCall.endOffer;
  const endingRecordingId = endOffer?.recordingId;
  useEffect(() => {
    if (endingRecordingId) void invoke('open_recording_companion').catch(console.error);
  }, [endingRecordingId]);

  function respondToEnd(recordingId: string, save: boolean) {
    if (recordingId !== endingRecordingId || busy || inFlight.current || !nativeCall.dismissEnd(recordingId)) return;
    if (save) void run('stop', recordingId);
  }

  async function run(action: 'start' | 'stop' | 'pause', recordingId?: string, guard?: () => Promise<boolean>, automaticFamily?: number) {
    if (inFlight.current) return;
    inFlight.current = true;
    setControlError(null);
    setPending(action);
    try {
      if (action === 'start') {
        await handleRecordingStart(automaticFamily, guard);
      } else if (action === 'stop') {
        if (await recordingService.stopRecording('', recordingId) === 'stopped') await emit('recording-stop-complete', true);
      } else if (action === 'pause') {
        if (endingRecordingId) nativeCall.dismissEnd(endingRecordingId);
        if (state.isPaused) await recordingService.resumeRecording();
        else await recordingService.pauseRecording();
      }
    } catch (err) {
      toast.error(`Could not ${action} recording`, { description: String(err) });
      if (action === 'stop') {
        setControlError('Could not finish saving the recording. Check the recording folder and restart Meetily if needed.');
        state.setStatus(RecordingStatus.ERROR);
      }
    } finally {
      inFlight.current = false;
      setPending(null);
    }
  }

  const active = Math.floor(state.activeDuration ?? 0);
  let phase: CompanionSnapshot['phase'] = 'idle';
  if (finalizing) phase = 'saving';
  else if (state.isStartingRecording || pending === 'start') phase = 'starting';
  else if (state.isRecording) phase = state.isPaused ? 'paused' : 'recording';
  else if (state.status === RecordingStatus.ERROR) phase = 'error';
  const microphone = selectedDevices?.micDevice ? cachedDeviceLabel(selectedDevices.micDevice) : 'Default';
  const systemAudio = selectedDevices?.systemDevice ? cachedDeviceLabel(selectedDevices.systemDevice) : 'Default';
  const { microphoneAvailable, systemAvailable } = state;
  const companionMessage = controlError ?? statusError ?? state.audioWarning ?? undefined;
  const snapshot = useMemo<CompanionSnapshot>(() => ({
    phase, elapsedSeconds: active, microphone, systemAudio, microphoneAvailable, systemAvailable,
    endOffer, message: companionMessage, busy,
    native, nativeFamily, nativeStatus,
  }), [phase, active, microphone, systemAudio, microphoneAvailable, systemAvailable,
    endOffer, companionMessage, busy, native, nativeFamily, nativeStatus]);

  useEffect(() => {
    companion.current = {
      snapshot,
      handle(action) {
        if (!isCompanionAction(action)) return;
        if (action.type === 'native-preference') {
          try { saveNative(action.key, action.value); } catch { setControlError('Could not save call preferences.'); }
          return;
        }
        if (action.type === 'native-offer') {
          if (nativeFamily === action.family && !busy) nativeCall.claim(action.family, action.record);
          return;
        }
        if (action.type === 'settings') {
          void invoke('open_recording_companion_settings')
            .then(() => router.push('/settings?tab=recording'))
            .catch(console.error);
          return;
        }
        if (action.type === 'native-end') {
          respondToEnd(action.recordingId, action.save);
          return;
        }
        if (busy || inFlight.current) return;
        switch (action.type) {
          case 'start':
            if (!state.isRecording) void run('start');
            break;
          case 'pause':
            if (state.isRecording && !state.isPaused) void run('pause');
            break;
          case 'resume':
            if (state.isRecording && state.isPaused) void run('pause');
            break;
          case 'stop':
            if (state.isRecording) void run('stop');
            break;
        }
      },
    };
  });

  useEffect(() => {
    let disposed = false;
    const unlisteners: UnlistenFn[] = [];
    function register(registration: Promise<UnlistenFn>) {
      void registration.then(unlisten => {
        if (disposed) unlisten();
        else unlisteners.push(unlisten);
      }).catch(console.error);
    }
    register(listen(COMPANION_REQUEST, () => {
      if (companion.current) {
        void emitTo(COMPANION_WINDOW, COMPANION_SNAPSHOT, companion.current.snapshot).catch(console.error);
      }
    }, { target: 'main' }));
    register(listen<unknown>(COMPANION_ACTION, ({ payload }) => companion.current?.handle(payload), { target: 'main' }));
    return () => {
      disposed = true;
      unlisteners.forEach(unlisten => unlisten());
    };
  }, []);

  useEffect(() => {
    void emitTo(COMPANION_WINDOW, COMPANION_SNAPSHOT, snapshot).catch(console.error);
  }, [snapshot]);

  const showSources = state.isRecording && !finalizing;
  if (!nativeCall.offer && !showSources && !finalizing && !state.isStartingRecording && !controlError && !statusError) return null;
  const duration = `${String(Math.floor(active / 60)).padStart(2, '0')}:${String(active % 60).padStart(2, '0')}`;
  const source = (name: string | null | undefined, available: boolean | undefined) =>
    `${name ? cachedDeviceLabel(name) : 'Default'} configured | ${available === undefined ? 'checking' : available ? 'stream open' : 'unavailable'}`;
  return (
    <aside aria-label="Meetily recording controls" className="fixed bottom-5 right-5 z-40 w-[min(24rem,calc(100vw-2.5rem))] space-y-2 rounded-lg border bg-background p-3 text-sm text-foreground shadow-lg">
      {finalizing && <p role="status" className="font-medium">Finalizing recording and transcript...</p>}
      {nativeFamily !== null && <div className="space-y-2"><p role="status">Possible call detected. {nativeStatus}</p>
        <p>Only record with participants&apos; consent.</p>
        <Button onClick={() => nativeCall.claim(nativeFamily, true)}>Start recording</Button>
        <Button variant="outline" onClick={() => nativeCall.claim(nativeFamily, false)}>Cancel</Button>
      </div>}
      {!finalizing && state.isStartingRecording && <p role="status">Starting recording...</p>}
      {showSources && <>
        <div className="flex items-center gap-2 font-medium">
          <span aria-hidden className={`size-2 rounded-full ${state.isPaused ? 'bg-amber-500' : 'bg-red-500'}`} />
          {state.isPaused ? 'Paused' : 'Recording'} <span className="ml-auto tabular-nums">{duration}</span>
        </div>
        <p className="break-words">Microphone: {source(selectedDevices?.micDevice, state.microphoneAvailable)}</p>
        <p className="break-words">System audio: {source(selectedDevices?.systemDevice, state.systemAvailable)}</p>
        {state.audioWarning && <p role="status" className="text-destructive">{state.audioWarning}. Some audio may be missing.</p>}
        <div className="flex gap-2">
          <Button size="sm" variant="outline" disabled={busy} onClick={() => void run('pause')}>{state.isPaused ? 'Resume' : 'Pause'}</Button>
          {!endOffer && <Button size="sm" variant="destructive" disabled={busy} onClick={() => void run('stop')}>Stop</Button>}
        </div>
        {endOffer && <CallEndPrompt seconds={endOffer.seconds} busy={busy} respond={save => respondToEnd(endOffer.recordingId, save)} />}
      </>}
      {controlError && <p role="alert" className="text-destructive">{controlError}</p>}
      {statusError && <p role="alert" className="text-destructive">{statusError}</p>}
    </aside>
  );
}
