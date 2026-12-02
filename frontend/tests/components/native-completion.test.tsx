import React, { useEffect, useState } from 'react';
import { afterAll, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const paths = [
  'next/navigation', '@tauri-apps/api/core', '@tauri-apps/api/event', 'sonner',
  '../../src/contexts/ConfigContext', '../../src/contexts/RecordingStateContext',
  '../../src/components/Sidebar/SidebarProvider', '../../src/hooks/useRecordingStop',
  '../../src/services/indexedDBService', '../../src/lib/summary-language-preferences',
  '../../src/hooks/usePaginatedTranscripts', '../../src/app/meeting-details/page-content',
  '../../src/lib/analytics',
];
const originals = await Promise.all(paths.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const meeting = { id: 'saved-meeting', title: 'Synthetic meeting' };
const transcripts = [{ text: 'Synthetic transcript' }];
const pagination = { metadata: meeting, transcripts, isLoading: false };
const receipt = { recordingId: 'old-recording', meetingId: meeting.id };
let receipts: typeof receipt[];
let autoSummary: boolean;
let active: boolean;
let pinned: string | null;
let loseAck: boolean;
let search: URLSearchParams;
let viewMeeting: () => void;
const listeners = new Map<string, () => void>();
const push = mock((_url: string) => {});
const router = { push };
const refetch = mock(async () => {});
const setCurrentMeeting = () => {};
const legacyStop = mock(() => {});
const recover = mock(async (_id: string) => {});
const pinLanguage = mock(async (_id: string) => pinned);
const detectLanguage = mock(async (_id: string, _texts: string[]) => {});
const success = mock((_message: string, options: { action: { onClick: () => void } }) => {
  viewMeeting = options.action.onClick;
});
const invoke = mock(async (cmd: string, args?: { recordingId: string }) => {
  switch (cmd) {
    case 'native_call_end_completions': return [...receipts];
    case 'acknowledge_native_call_end':
      if (loseAck) { loseAck = false; throw new Error('Synthetic lost acknowledgment'); }
      receipts = receipts.filter(row => row.recordingId !== args?.recordingId);
      return;
    case 'get_recording_state': return { is_recording: active };
    case 'api_get_meeting': return { transcripts };
    case 'api_get_summary': return { status: 'idle', data: null };
    case 'chatgpt_plan_status': return null;
    case 'api_get_model_config': return { provider: 'ollama', model: 'synthetic' };
    default: throw new Error(`Unexpected IPC: ${cmd}`);
  }
});
mock.module('next/navigation', () => ({ useRouter: () => router, useSearchParams: () => search }));
mock.module('@tauri-apps/api/core', () => ({ ...originals[1][1], invoke, isTauri: () => true }));
mock.module('@tauri-apps/api/event', () => ({ ...originals[2][1], listen: async (event: string, callback: () => void) => {
  listeners.set(event, callback);
  return () => { listeners.delete(event); };
} }));
mock.module('sonner', () => ({ toast: { success } }));
mock.module('../../src/lib/analytics', () => ({ default: { trackPageView: () => {} } }));
mock.module('../../src/contexts/ConfigContext', () => ({ useConfig: () => ({ isAutoSummary: autoSummary }) }));
mock.module('../../src/contexts/RecordingStateContext', () => ({
  ...originals[5][1], useRecordingState: () => ({ isStartingRecording: false, isProcessing: false, isSaving: false }),
}));
mock.module('../../src/components/Sidebar/SidebarProvider', () => ({ useSidebar: () => ({ refetchMeetings: refetch, setCurrentMeeting }) }));
mock.module('../../src/hooks/useRecordingStop', () => ({ useRecordingStop: () => ({ handleRecordingStop: legacyStop }) }));
mock.module('../../src/services/indexedDBService', () => ({ indexedDBService: { markMeetingSaved: recover } }));
mock.module('../../src/lib/summary-language-preferences', () => ({ applyPinnedSummaryLanguageToMeeting: pinLanguage, detectAndCacheSummaryLanguage: detectLanguage }));
mock.module('../../src/hooks/usePaginatedTranscripts', () => ({ usePaginatedTranscripts: () => {
  const [loading, setLoading] = useState(true);
  useEffect(() => { setLoading(false); }, []);
  return { ...pagination, isLoading: loading };
} }));
mock.module('../../src/app/meeting-details/page-content', () => ({
  default: ({ shouldAutoGenerate }: { shouldAutoGenerate: boolean }) => <output data-auto={shouldAutoGenerate} />,
}));

const { RecordingPostProcessingProvider } = await import('../../src/contexts/RecordingPostProcessingProvider');
const { default: MeetingDetails } = await import('../../src/app/meeting-details/page');

for (const scenario of ['on', 'off', 'newer recording'] as const) {
  test(`native completion follow-up: ${scenario}`, async () => {
    for (const fn of [invoke, push, refetch, success, legacyStop, recover, pinLanguage, detectLanguage]) fn.mockClear();
    receipts = [receipt];
    autoSummary = scenario === 'on';
    active = scenario === 'newer recording';
    pinned = autoSummary ? null : 'en';
    loseAck = autoSummary;
    const win = Object.assign(new EventTarget(), { sessionStorage: { removeItem: mock(() => {}) } });
    const doc = Object.assign(new EventTarget(), { hidden: autoSummary });
    const globals = Object.getOwnPropertyDescriptors(globalThis);
    for (const [key, value] of Object.entries({ window: win, document: doc, sessionStorage: win.sessionStorage })) {
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    let renderer: ReactTestRenderer | undefined;
    try {
      await act(async () => { renderer = create(<RecordingPostProcessingProvider>{null}</RecordingPostProcessingProvider>); });
      if (autoSummary) {
        expect(push).not.toHaveBeenCalled();
        expect(receipts).toEqual([receipt]);
        doc.hidden = false;
        await act(async () => { doc.dispatchEvent(new Event('visibilitychange')); });
      }
      await act(async () => { listeners.get('native-call-end-completed')?.(); win.dispatchEvent(new Event('focus')); });
      expect(receipts).toEqual([]);
      expect(success).toHaveBeenCalledTimes(1);
      expect(recover.mock.calls).toEqual([['meeting-old-recording']]);
      expect(win.sessionStorage.removeItem).not.toHaveBeenCalled();
      expect(legacyStop).not.toHaveBeenCalled();
      expect(pinLanguage.mock.calls).toEqual([[meeting.id]]);
      expect(detectLanguage.mock.calls).toEqual(autoSummary ? [[meeting.id, ['Synthetic transcript']]] : []);
      if (active) {
        expect(push).not.toHaveBeenCalled();
        viewMeeting();
      }
      expect(push.mock.calls).toEqual([['/meeting-details?id=saved-meeting&source=recording']]);
      search = new URL(push.mock.calls[0][0], 'https://synthetic.invalid').searchParams;
      await act(async () => { renderer!.update(<MeetingDetails />); });
      expect(renderer!.root.findByType('output').props['data-auto']).toBe(autoSummary);
      expect(invoke.mock.calls.filter(([cmd]) => cmd === 'api_get_model_config')).toHaveLength(autoSummary ? 1 : 0);
      expect(invoke.mock.calls.some(([cmd]) => ['api_save_transcript', 'api_process_transcript'].includes(cmd))).toBe(false);
      viewMeeting();
      expect(push).toHaveBeenLastCalledWith('/meeting-details?id=saved-meeting');
    } finally {
      if (renderer) await act(async () => { renderer!.unmount(); });
      for (const key of ['window', 'document', 'sessionStorage']) {
        if (globals[key]) Object.defineProperty(globalThis, key, globals[key]);
        else Reflect.deleteProperty(globalThis, key);
      }
    }
  });
}
