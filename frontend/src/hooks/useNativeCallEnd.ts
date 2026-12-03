import { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { recordingService } from '@/services/recordingService';

type EndOffer = { recordingId: string; seconds: number };

// Events invalidate the view, not the timer. Query on mount/focus as well, in
// case this WebView did not receive notifications while hidden.
export function useNativeCallEnd() {
  const [offer, setOffer] = useState<EndOffer | null>(null);
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    let revision = 0;
    const refresh = () => {
      const requested = ++revision;
      void invoke<EndOffer | null>('native_call_end_offer').then(next => {
        if (!disposed && requested === revision) setOffer(next);
      }).catch(console.error);
    };
    void listen('native-call-end-changed', refresh).then(remove => {
      if (disposed) remove();
      else { unlisten = remove; refresh(); }
    }).catch(console.error);
    window.addEventListener('focus', refresh);
    document.addEventListener('visibilitychange', refresh);
    return () => {
      disposed = true;
      unlisten?.();
      window.removeEventListener('focus', refresh);
      document.removeEventListener('visibilitychange', refresh);
    };
  }, []);
  return offer;
}

export function respondToNativeCallEnd(recordingId: string, save: boolean) {
  // Both actions go directly to native; the main WebView may be suspended.
  return save ? recordingService.stopRecording('', recordingId)
    : invoke('keep_native_call_recording', { recordingId });
}
