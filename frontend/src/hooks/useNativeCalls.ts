import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { MAX_SAMPLE_GAP_MS, NativeCallEnd, NativeSessions, nativeKey, parseNative, type Activity, type CallEndOffer, type NativePrefs } from '@/lib/nativeCallDetection';

import type { AutomaticCallOwner } from '@/services/recordingService';

export function useNativeCalls(
  prefs: NativePrefs,
  occupied: boolean,
  owner: AutomaticCallOwner | undefined,
  start: (guard: () => Promise<boolean>, automaticFamily?: number) => void,
  stop: (recordingId: string) => boolean,
) {
  const tracker = useRef(new NativeSessions());
  const end = useRef(new NativeCallEnd());
  const [endOffer, setEndOffer] = useState<CallEndOffer | null>(null);
  const currentEndOffer = useRef<CallEndOffer | null>(null);
  function showEndOffer(offer: CallEndOffer | null) {
    if (currentEndOffer.current?.recordingId === offer?.recordingId && currentEndOffer.current?.seconds === offer?.seconds) return;
    currentEndOffer.current = offer;
    setEndOffer(offer);
  }
  function dismissEnd(recordingId: string) {
    if (!currentConsent().autoStart || currentEndOffer.current?.recordingId !== recordingId || latest.current.owner?.[1] !== recordingId) return false;
    end.current.dismiss(recordingId);
    showEndOffer(null);
    return true;
  }
  const focusEpoch = useRef(0);
  const [offer, setOffer] = useState<ReturnType<NativeSessions['sample']>>(null);
  const [error, setError] = useState('');
  const latest = useRef({ occupied, start, offer, owner, stop });
  latest.current = { occupied, start, offer, owner, stop };
  const currentConsent = () => {
    try { return parseNative(localStorage.getItem(nativeKey)); }
    catch { return parseNative(null); }
  };
  const claim = (family: number, record: boolean, automatic = false) => {
    if (!tracker.current.claim(family)) return;
    setOffer(null);
    // Bind automatic consent to the uninterrupted focus interval at expiry,
    // not the interval in which model preflight or the HAL read finishes.
    const epoch = focusEpoch.current;
    const stillAuthorized = () => !automatic ||
      (epoch === focusEpoch.current && document.hasFocus() && !document.hidden);
    if (record && !latest.current.occupied) latest.current.start(async () => {
      if (!stillAuthorized()) return false;
      const rows = await invoke<Activity[]>('native_call_activity');
      const consent = parseNative(localStorage.getItem(nativeKey));
      const same = rows.filter(row => row.family === family);
      return stillAuthorized() && consent.enabled && (!automatic || consent.autoStart) && same.some(row => row.input) && same.some(row => row.output);
    }, automatic ? family : undefined);
  };
  useEffect(() => {
    setOffer(null);
    setError('');
    showEndOffer(null);
    end.current.unknown();
    if (!prefs.enabled) { tracker.current = new NativeSessions(); return; }
    let alive = true;
    let timer: ReturnType<typeof setTimeout>;
    let presented: number | undefined;
    let endEpoch = 0;
    const resetEnd = () => {
      endEpoch++;
      end.current.unknown();
      showEndOffer(null);
    };
    const disarm = () => { focusEpoch.current++; tracker.current.disarm(); };
    window.addEventListener('blur', disarm);
    document.addEventListener('visibilitychange', disarm);
    window.addEventListener(nativeKey, resetEnd);
    const poll = async () => {
      const now = performance.now();
      const sampledOwner = latest.current.owner;
      const sampledEpoch = endEpoch;
      try {
        const rows = await invoke<Activity[]>('native_call_activity');
        if (!alive) return;
        const consent = currentConsent();
        const visible = document.hasFocus() && !document.hidden ? latest.current.offer?.family ?? null : null;
        const next = tracker.current.sample(rows, performance.now(), consent, latest.current.occupied, visible);
        const owner = latest.current.owner;
        if (!consent.autoStart || sampledEpoch !== endEpoch || sampledOwner?.[0] !== owner?.[0] ||
            sampledOwner?.[1] !== owner?.[1] || performance.now() - now > MAX_SAMPLE_GAP_MS) {
          resetEnd();
        } else {
          // Expiry only comes from a new snapshot requested at or after the deadline.
          const ending = end.current.sample(rows, now, owner);
          if (ending?.seconds === 0) {
            // A pause/resume command may be in flight; retry only on another fresh sample.
            if (latest.current.stop(ending.recordingId)) {
              end.current.dismiss(ending.recordingId);
              showEndOffer(null);
            }
          } else showEndOffer(ending);
        }
        setError('');
        setOffer(next);
        if (next && presented !== next.family) {
          // Bring the window that actually renders the cancel button forward.
          await invoke('open_recording_companion_settings');
        } else if (next?.seconds === 0) claim(next.family, true, true);
        presented = next?.family;
      } catch (err) {
        if (!alive) return;
        tracker.current.unknown();
        resetEnd();
        setOffer(null);
        setError(String(err));
      }
      if (alive) timer = setTimeout(poll, 1000);
    };
    void poll();
    return () => {
      alive = false; clearTimeout(timer); disarm();
      window.removeEventListener('blur', disarm);
      document.removeEventListener('visibilitychange', disarm);
      window.removeEventListener(nativeKey, resetEnd);
    };
  }, [prefs.enabled, prefs.autoStart]);
  const status = !prefs.enabled ? 'Native detection is off.' : error ? `${error} Manual recording remains available.` : offer ?
    !prefs.autoStart ? 'Possible call detected. Start recording?' : offer.seconds === null ? 'Focus Meetily to begin the countdown.' : `Recording starts in ${offer.seconds}s.` :
    occupied ? 'Recording controls own this session.' : 'Waiting for sustained input and output from one external app.';
  return {
    offer: prefs.enabled && !occupied ? offer : null,
    endOffer: prefs.autoStart && endOffer?.recordingId === owner?.[1] ? endOffer : null,
    status, claim, dismissEnd,
  };
}
