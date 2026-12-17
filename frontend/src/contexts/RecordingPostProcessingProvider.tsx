'use client';

import React, { useEffect, useRef } from 'react';
import { listen } from '@tauri-apps/api/event';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { useRouter } from 'next/navigation';
import { toast } from 'sonner';
import { useSidebar } from '@/components/Sidebar/SidebarProvider';
import { indexedDBService } from '@/services/indexedDBService';
import { storageService } from '@/services/storageService';
import { applyPinnedSummaryLanguageToMeeting, detectAndCacheSummaryLanguage } from '@/lib/summary-language-preferences';
import { useRecordingStop } from '@/hooks/useRecordingStop';
import { useRecordingState } from '@/contexts/RecordingStateContext';
import type { Transcript } from '@/types';
import type { RecordingStoppedPayload } from '@/services/recordingService';

/**
 * RecordingPostProcessingProvider
 *
 * This provider handles post-processing when recording stops from any source:
 * - Tray menu stop
 * - Global keyboard shortcut
 * - Overlay stop button
 * - Main UI stop button
 *
 * It listens for the 'recording-stop-complete' event from Rust backend
 * and triggers the full post-processing flow (save to database, navigate, analytics)
 * regardless of which page the user is currently on.
 */
export function RecordingPostProcessingProvider({ children }: { children: React.ReactNode }) {
  const { refetchMeetings } = useSidebar();
  const router = useRouter();
  const { isStartingRecording, isProcessing, isSaving } = useRecordingState();
  const busy = useRef(false);
  busy.current = isStartingRecording || isProcessing || isSaving;
  const awaitingAck = useRef(new Set<string>());
  const refresh = useRef(refetchMeetings);
  refresh.current = refetchMeetings;
  // No-op functions since the global RecordingStateContext already handles state updates
  // These are only needed for the hook's local component state management
  const setIsRecording = () => { };
  const setIsRecordingDisabled = () => { };

  const {
    handleRecordingStop,
  } = useRecordingStop(setIsRecording, setIsRecordingDisabled);
  const stopHandler = useRef(handleRecordingStop);
  useEffect(() => { stopHandler.current = handleRecordingStop; }, [handleRecordingStop]);

  useEffect(() => {
    let disposed = false;
    let unlistenFn: (() => void) | undefined;

    const setupListener = async () => {
      try {
        // Listen for recording-stop-complete event from Rust
        const unlisten = await listen<boolean | RecordingStoppedPayload>('recording-stop-complete', ({ payload }) => {
          if (typeof payload === 'boolean') void stopHandler.current(payload);
          else if (payload) void stopHandler.current(true, payload);
        });
        if (disposed) unlisten();
        else unlistenFn = unlisten;

        console.log('[RecordingPostProcessing] Event listener set up successfully');
      } catch (error) {
        console.error('[RecordingPostProcessing] Failed to set up event listener:', error);
      }
    };

    setupListener();

    return () => {
      disposed = true;
      if (unlistenFn) {
        console.log('[RecordingPostProcessing] Cleaning up event listener');
        unlistenFn();
      }
    };
  }, []);

  useEffect(() => {
    if (!isTauri()) return;
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let draining = false;
    let requested = false;
    let retryTimer: number | undefined;
    const retryScheduled = new Set<string>();
    const drain = async () => {
      requested = true;
      if (draining) return;
      draining = true;
      try {
        while (requested && !disposed && !document.hidden) {
          requested = false;
          const results = await invoke<{ recordingId: string; meetingId: string | null }[]>('native_call_end_completions');
          for (const { recordingId, meetingId } of results) {
            if (disposed || document.hidden) return;
            if (!awaitingAck.current.has(recordingId)) {
              if (meetingId) {
                // Only mark this receipt's recovery entry; never clear the current session.
                try {
                  await indexedDBService.markMeetingSaved(`meeting-${recordingId}`, { requireCommit: true });
                  retryScheduled.delete(recordingId);
                } catch (error) {
                  console.error('Could not reconcile native recording recovery marker:', error);
                  if (!disposed && !retryScheduled.has(recordingId)) {
                    // One delayed retry per receipt; persistent failures wait for foreground/events.
                    retryScheduled.add(recordingId);
                    retryTimer ??= window.setTimeout(() => {
                      retryTimer = undefined;
                      void drain();
                    }, 1000);
                  }
                  continue;
                }
                if (disposed || document.hidden) return;
                try {
                  if (!(await applyPinnedSummaryLanguageToMeeting(meetingId))) {
                    const meeting = await storageService.getMeeting(meetingId);
                    await detectAndCacheSummaryLanguage(meetingId, (meeting.transcripts as Transcript[]).map(row => row.text));
                  }
                } catch (error) {
                  console.warn('Could not initialize summary language for the saved recording:', error);
                }

                // On foreground return there may be several receipts, or a newer recording.
                // Only the newest receipt may navigate automatically, and only when idle.
                const state = recordingId === results[results.length - 1]?.recordingId
                  ? await invoke<{ is_recording: boolean; native_call_completed_id?: string }>('get_recording_state').catch(() => null)
                  : null;
                if (disposed || document.hidden) return;

                const url = `/meeting-details?id=${encodeURIComponent(meetingId)}`;
                const recordingUrl = `${url}&source=recording`;
                const autoOpen = state?.is_recording === false && state.native_call_completed_id === recordingId && !busy.current;
                let openedFromRecording = false;
                const openMeeting = () => {
                  router.push(openedFromRecording ? url : recordingUrl);
                  openedFromRecording = true;
                };
                void refresh.current().catch(console.error);
                toast.success('Recording saved successfully!', {
                  id: recordingId,
                  action: { label: 'View Meeting', onClick: openMeeting },
                });
                // The normal meeting route owns Auto Summary, including consent and preflight.
                if (autoOpen) openMeeting();
              } else {
                toast.error('Could not finish saving the recording. Check the recording folder.', { id: recordingId });
              }
              awaitingAck.current.add(recordingId);
            }
            await invoke('acknowledge_native_call_end', { recordingId });
            awaitingAck.current.delete(recordingId);
          }
        }
      } catch (error) {
        console.error('Could not retrieve native recording completion:', error);
      } finally {
        draining = false;
      }
    };
    void listen('native-call-end-completed', drain).then(remove => {
      if (disposed) remove();
      else { unlisten = remove; void drain(); }
    }).catch(console.error);
    window.addEventListener('focus', drain);
    document.addEventListener('visibilitychange', drain);
    return () => {
      disposed = true;
      if (retryTimer !== undefined) window.clearTimeout(retryTimer);
      unlisten?.();
      window.removeEventListener('focus', drain);
      document.removeEventListener('visibilitychange', drain);
    };
  }, [router]);

  return <>{children}</>;
}
