export const nativeKey = 'native-call-detection-v1';
export type NativePrefs = { enabled: boolean; autoStart: boolean; autoStop: boolean };
export type Activity = { family: number; input: number; output: number };
export type OfferActivity = { rows: Activity[]; occupied: boolean; claim: [recordingId: string, family: number] | null };

export const MAX_SAMPLE_GAP_MS = 2500;
let status = 'Checking detection settings...';
export const getNativeStatus = () => status;
export function publishNativeStatus(value: string) {
  status = value;
  window.dispatchEvent(new Event('native-call-status'));
}
export function subscribeNativeStatus(listener: () => void) {
  window.addEventListener('native-call-status', listener);
  return () => window.removeEventListener('native-call-status', listener);
}

export function parseNative(value: string | null): NativePrefs {
  try {
    const prefs = JSON.parse(value ?? '{}');
    const enabled = prefs?.enabled === true;
    const autoStart = enabled && prefs?.autoStart === true;
    // Old opt-in enabled both features. An explicit false must survive migration.
    const autoStop = enabled && (prefs?.autoStop === true || (prefs?.autoStop === undefined && autoStart));
    return { enabled, autoStart, autoStop };
  } catch { return { enabled: false, autoStart: false, autoStop: false }; }
}

export async function syncNativePreferences(prefs: NativePrefs) {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke('set_native_call_end_enabled', { detect: prefs.enabled, autoStart: prefs.autoStart, enabled: prefs.autoStop });
}

export async function saveNative(key: keyof NativePrefs, value: boolean) {
  const { isTauri } = await import('@tauri-apps/api/core');
  const previous = parseNative(localStorage.getItem(nativeKey));
  const next = { ...previous, [key]: value };
  if (!next.enabled) next.autoStart = next.autoStop = false;
  if (isTauri()) await syncNativePreferences(next);
  localStorage.setItem(nativeKey, JSON.stringify(next));
  window.dispatchEvent(new Event(nativeKey));
}

// A failed snapshot is unknown, not a hang-up. Keep consumed sessions until
// both directions have been absent in consecutive successful observations.
export class NativeSessions {
  private sessions = new Map<number, { since: number; last: number; absent: number | null; claimed: boolean; countdown: number | null }>();
  private session(family: number, now: number) {
    let session = this.sessions.get(family);
    if (!session) {
      session = { since: Infinity, last: now, absent: null, claimed: false, countdown: null };
      this.sessions.set(family, session);
    }
    return session;
  }
  claimRecording(family: number, now: number) {
    this.session(family, now).claimed = true;
  }
  claim(family: number) {
    const session = this.sessions.get(family);
    if (!session || session.claimed) return false;
    session.claimed = true;
    return true;
  }
  disarm() { for (const s of this.sessions.values()) s.countdown = null; }
  unknown() { for (const s of this.sessions.values()) { s.since = Infinity; s.absent = null; s.countdown = null; } }
  sample(rows: Activity[], now: number, prefs: NativePrefs, occupied: boolean, visibleFamily: number | null) {
    if (!prefs.enabled) { this.unknown(); return null; }
    const unattributed = rows.some(r => r.family <= 0 && (r.input || r.output));
    const masks = new Map<number, number>();
    for (const r of rows) if (r.family > 0) masks.set(r.family, (masks.get(r.family) ?? 0) | (r.input ? 1 : 0) | (r.output ? 2 : 0));
    for (const id of masks.keys()) this.session(id, now);
    let offer = null;
    for (const [id, s] of this.sessions) {
      const gap = now - s.last > MAX_SAMPLE_GAP_MS;
      s.last = now;
      if (!masks.get(id)) {
        if (unattributed) s.absent = null;
        else {
          if (gap || s.absent === null) s.absent = now;
          if (now - s.absent >= 8000) this.sessions.delete(id);
        }
      } else s.absent = null;
      if (gap || masks.get(id) !== 3) { s.since = Infinity; s.countdown = null; continue; }
      if (s.since === Infinity) s.since = now;
      if (offer || s.claimed || occupied || now - s.since < 4000) { s.countdown = null; continue; }
      s.countdown = prefs.autoStart && visibleFamily === id ? s.countdown ?? now : null;
      offer = { family: id, seconds: s.countdown === null ? null : Math.max(0, Math.ceil((s.countdown + 4000 - now) / 1000)) };
    }
    return offer;
  }
}
