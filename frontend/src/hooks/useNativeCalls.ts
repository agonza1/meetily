import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Window } from '@tauri-apps/api/window';
import { NativeSessions, nativeKey, parseNative, type Activity, type NativePrefs } from '@/lib/nativeCallDetection';
import { COMPANION_VISIBLE_CALL, COMPANION_WINDOW } from '@/lib/recordingCompanion';

const mainVisible = () => document.hasFocus() && !document.hidden;

async function panelVisible() {
  const panel = await Window.getByLabel(COMPANION_WINDOW);
  return !!panel && await panel.isVisible() && await panel.isFocused();
}

export function useNativeCalls(
  prefs: NativePrefs,
  occupied: boolean,
  usePanel: boolean,
  start: (guard: () => Promise<boolean>, automaticFamily?: number) => Promise<void>,
) {
  const tracker = useRef(new NativeSessions());
  const focusEpoch = useRef(0);
  const panelFamily = useRef<number | null>(null);
  const pendingAuto = useRef<{ family: number; canceled: boolean } | null>(null);
  const [offer, setOffer] = useState<ReturnType<NativeSessions['sample']>>(null);
  const [error, setError] = useState('');
  const latest = useRef({ occupied, start, offer });
  latest.current = { occupied, start, offer };
  const currentConsent = () => {
    try { return parseNative(localStorage.getItem(nativeKey)); }
    catch { return parseNative(null); }
  };
  const claim = (family: number, record: boolean, automatic = false) => {
    if (!record && pendingAuto.current?.family === family) {
      pendingAuto.current.canceled = true;
      return;
    }
    if (!tracker.current.claim(family)) return;
    setOffer(null);
    if (!record || latest.current.occupied) return;
    // Bind automatic consent to the uninterrupted focus interval at expiry,
    // not the interval in which model preflight or the HAL read finishes.
    const epoch = focusEpoch.current;
    const attempt = automatic && usePanel ? { family, canceled: false } : null;
    if (attempt) pendingAuto.current = attempt;
    const stillAuthorized = async () => !automatic ||
      ((usePanel ? panelFamily.current === family && await panelVisible() : mainVisible()) &&
        epoch === focusEpoch.current);
    void latest.current.start(async () => {
      if (!await stillAuthorized() || attempt?.canceled) return false;
      const rows = await invoke<Activity[]>('native_call_activity');
      if (!await stillAuthorized() || attempt?.canceled) return false;
      const consent = currentConsent();
      const same = rows.filter(row => row.family === family);
      return consent.enabled && (!automatic || consent.autoStart) && same.some(row => row.input) && same.some(row => row.output);
    }, automatic ? family : undefined).finally(() => {
      if (pendingAuto.current === attempt) pendingAuto.current = null;
    });
  };
  useEffect(() => {
    setOffer(null);
    setError('');
    if (!prefs.enabled) { tracker.current = new NativeSessions(); return; }
    let alive = true;
    let timer: ReturnType<typeof setTimeout>;
    let presented: number | undefined;
    const disarm = () => { focusEpoch.current++; tracker.current.disarm(); };
    panelFamily.current = null;
    let unlisten: (() => void) | undefined;
    if (usePanel) {
      void listen<number | null>(COMPANION_VISIBLE_CALL, ({ payload }) => {
        if (!alive || (payload !== null && payload !== latest.current.offer?.family)) return;
        if (payload !== panelFamily.current) disarm();
        panelFamily.current = payload;
      }, { target: 'main' }).then(remove => {
        if (alive) unlisten = remove;
        else remove();
      }).catch(console.error);
    } else {
      window.addEventListener('blur', disarm);
      document.addEventListener('visibilitychange', disarm);
    }
    const poll = async () => {
      try {
        const rows = await invoke<Activity[]>('native_call_activity');
        if (!alive) return;
        const visible = usePanel
          ? (panelFamily.current !== null && await panelVisible() ? panelFamily.current : null)
          : (mainVisible() ? latest.current.offer?.family ?? null : null);
        if (!alive) return;
        const consent = currentConsent();
        const next = tracker.current.sample(rows, performance.now(), consent, latest.current.occupied, visible);
        setError('');
        setOffer(next);
        if (next && presented !== next.family) {
          panelFamily.current = null;
          if (usePanel) await invoke('open_recording_companion', { focus: false });
          else await invoke('open_recording_companion_settings');
        } else if (next?.seconds === 0) claim(next.family, true, true);
        presented = next?.family;
      } catch (err) {
        if (!alive) return;
        tracker.current.unknown();
        setOffer(null);
        setError(String(err));
      }
      if (alive) timer = setTimeout(poll, 1000);
    };
    void poll();
    return () => {
      alive = false; clearTimeout(timer); disarm();
      unlisten?.();
      window.removeEventListener('blur', disarm);
      document.removeEventListener('visibilitychange', disarm);
    };
  }, [prefs.enabled, prefs.autoStart, usePanel]);
  const status = !prefs.enabled ? 'Native detection is off.' : error ? `${error} Manual recording remains available.` : offer ?
    !prefs.autoStart ? 'Possible call detected. Start recording?' : offer.seconds === null ? (usePanel ? 'Focus the recording panel to begin the countdown.' : 'Focus Meetily to begin the countdown.') : `Recording starts in ${offer.seconds}s.` :
    occupied ? 'Recording controls own this session.' : 'Waiting for sustained input and output from one external app.';
  return {
    offer: prefs.enabled && !occupied ? offer : null,
    status, claim,
  };
}
