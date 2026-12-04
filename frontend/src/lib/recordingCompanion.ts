import type { NativePrefs } from '@/lib/nativeCallDetection';

export const COMPANION_WINDOW = 'recording-panel';
export const COMPANION_SNAPSHOT = 'recording-companion-snapshot';
export const COMPANION_REQUEST = 'recording-companion-request';
export const COMPANION_ACTION = 'recording-companion-action';
export const COMPANION_VISIBLE_CALL = 'recording-companion-visible-call';

export type CompanionSnapshot = {
  phase: 'idle' | 'starting' | 'recording' | 'paused' | 'saving' | 'error';
  elapsedSeconds: number;
  microphone: string;
  systemAudio: string;
  microphoneAvailable?: boolean;
  systemAvailable?: boolean;
  native: NativePrefs;
  nativeStatus: string;
  nativeFamily: number | null;
  message?: string;
  busy: boolean;
};

export type CompanionAction =
  | { type: 'native-offer'; family: number; record: boolean }
  | { type: 'start' | 'pause' | 'resume' | 'stop' | 'settings' };

export function isCompanionAction(value: unknown): value is CompanionAction {
  if (!value || typeof value !== 'object' || !('type' in value)) return false;
  if (value.type === 'native-offer') return 'family' in value && typeof value.family === 'number' && 'record' in value && typeof value.record === 'boolean';


  return value.type === 'start' || value.type === 'pause' || value.type === 'resume' ||
    value.type === 'stop' ||
    value.type === 'settings';
}
