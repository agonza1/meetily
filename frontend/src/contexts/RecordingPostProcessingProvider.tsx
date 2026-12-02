'use client';

import React, { useEffect, useRef } from 'react';
import { listen } from '@tauri-apps/api/event';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { useRouter } from 'next/navigation';
import { toast } from 'sonner';
import { useSidebar } from '@/components/Sidebar/SidebarProvider';
import { indexedDBService } from '@/services/indexedDBService';
import { applyPinnedSummaryLanguageToMeeting } from '@/lib/summary-language-preferences';
import { useRecordingStop } from '@/hooks/useRecordingStop';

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
        const unlisten = await listen<boolean>('recording-stop-complete', (event) => {
          console.log('[RecordingPostProcessing] Received recording-stop-complete event:', event.payload);

          // Call the post-processing handler
          // event.payload is the callApi boolean (true for normal stops)
          void stopHandler.current(event.payload);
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
    const drain = async () => {
      requested = true;
      if (draining) return;
      draining = true;
      try {
        while (requested && !disposed) {
          requested = false;
          const results = await invoke<{ recordingId: string; meetingId: string | null }[]>('native_call_end_completions');
          for (const { recordingId, meetingId } of results) {
            if (disposed) return;
            if (meetingId) {
              // Do not touch a newer recording's recovery entry when the view resumes.
              await indexedDBService.markMeetingSaved(`meeting-${recordingId}`);
              await applyPinnedSummaryLanguageToMeeting(meetingId).catch(console.error);
              void refresh.current().catch(console.error);
              toast.success('Recording saved successfully!', {
                id: recordingId,
                action: { label: 'View Meeting', onClick: () => router.push(`/meeting-details?id=${meetingId}`) },
              });
            } else {
              toast.error('Could not finish saving the recording. Check the recording folder.', { id: recordingId });
            }
            await invoke('acknowledge_native_call_end', { recordingId });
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
      unlisten?.();
      window.removeEventListener('focus', drain);
      document.removeEventListener('visibilitychange', drain);
    };
  }, [router]);

  return <>{children}</>;
}
