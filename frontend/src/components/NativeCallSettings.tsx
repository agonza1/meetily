import { useEffect, useState, useSyncExternalStore } from 'react';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { toast } from 'sonner';
import { Button } from '@/components/ui/button';
import { Switch } from '@/components/ui/switch';
import { getNativeStatus, nativeKey, parseNative, saveNative, subscribeNativeStatus, type NativePrefs } from '@/lib/nativeCallDetection';

export function NativeCallPreferences() {
  const [prefs, setPrefs] = useState<NativePrefs | null>(null);
  const status = useSyncExternalStore(subscribeNativeStatus, getNativeStatus, getNativeStatus);
  useEffect(() => {
    if (!isTauri()) return;
    const refresh = () => {
      try { setPrefs(parseNative(localStorage.getItem(nativeKey))); } catch { /* Storage unavailable. */ }
    };
    refresh();
    const onStorage = (event: StorageEvent) => { if (event.key === nativeKey) refresh(); };
    window.addEventListener(nativeKey, refresh);
    window.addEventListener('storage', onStorage);
    return () => {
      window.removeEventListener(nativeKey, refresh);
      window.removeEventListener('storage', onStorage);
    };
  }, []);
  if (!prefs) return null;

  return <NativeCallSettings prefs={prefs} status={status} showAutoStopHelp openPanel={() => {
    void invoke('open_recording_companion').catch(() => toast.error('Could not open the recording panel'));
  }} update={(key, value) => {
    void saveNative(key, value).catch(() => toast.error('Could not save call preferences'));
  }} />;
}

export function NativeCallSettings({ prefs, status, update, openPanel, showAutoStopHelp }: {
  prefs: NativePrefs; status: string; update: (key: keyof NativePrefs, value: boolean) => void; openPanel?: () => void;
  showAutoStopHelp?: boolean;
}) {
  return <section className="space-y-2 rounded-lg border bg-background p-3 text-sm">
    <div className="flex flex-wrap items-center justify-between gap-2">
      <h3 className="font-medium">Call detection</h3>
      {openPanel && <Button type="button" size="sm" variant="outline" onClick={openPanel}>Open recording panel</Button>}
    </div>
    <p>Uses microphone and speaker activity from meeting apps. Only record with consent.</p>
    <label className="flex items-center justify-between gap-2">Detect possible calls
      <Switch checked={prefs.enabled} onCheckedChange={v => update('enabled', v)} /></label>
    <label className="flex items-center justify-between gap-2">Start after visible countdown
      <Switch disabled={!prefs.enabled} checked={prefs.autoStart} onCheckedChange={v => update('autoStart', v)} /></label>
    <label className="flex items-center justify-between gap-2">Stop and save when a call ends
      <Switch disabled={!prefs.enabled} checked={prefs.autoStop} onCheckedChange={v => update('autoStop', v)} /></label>
    {showAutoStopHelp && prefs.autoStop && <p>Works for manual and automatic recordings linked to a detected call. After 15 seconds with neither call stream active, a 5-second countdown starts. Choose Keep recording to continue.</p>}
    <p role="status">{status}</p>
  </section>;
}
