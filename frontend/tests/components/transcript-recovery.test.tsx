import React from 'react';
import { afterAll, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';

const modules = [
  '@tauri-apps/api/core',
  '../../src/services/storageService',
  '../../src/services/indexedDBService',
  '../../src/lib/summary-language-preferences',
];
const originals = await Promise.all(modules.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

const folderPath = '/tmp/recovery-test';
let audioStatus = 'success';
let hasTranscript = false;
let transcriptReadFailed = false;
const operations: string[] = [];

mock.module('@tauri-apps/api/core', () => ({
  invoke: async (command: string) => {
    operations.push(command);
    if (command === 'recover_audio_from_checkpoints') {
      return { status: audioStatus, audio_file_path: audioStatus === 'success' ? folderPath + '/audio.mp4' : undefined };
    }
  },
}));
mock.module('../../src/services/indexedDBService', () => ({
  indexedDBService: {
    getMeetingMetadata: async () => ({ title: 'Interrupted test', folderPath, nativeRecording: true }),
    getTranscripts: async () => {
      if (transcriptReadFailed) throw new Error('Synthetic IndexedDB read failure');
      return hasTranscript ? [{ id: 1, text: 'Synthetic transcript' }] : [];
    },
    markMeetingSaved: async () => { operations.push('mark-saved'); },
  },
}));
mock.module('../../src/services/storageService', () => ({
  storageService: {
    saveMeeting: async (_title: string, segments: unknown[], folder: string) => {
      expect(segments).toEqual(hasTranscript
        ? [expect.objectContaining({ text: 'Synthetic transcript' })]
        : []);
      expect(folder).toBe(folderPath);
      operations.push('save-meeting');
      return { meeting_id: 'saved-test' };
    },
  },
}));
mock.module('../../src/lib/summary-language-preferences', () => ({
  applyPinnedSummaryLanguageToMeeting: async () => {},
}));

const { useTranscriptRecovery } = await import('../../src/hooks/useTranscriptRecovery');

test('interrupted meetings with zero transcript segments save recovered audio before cleanup', async () => {
  let renderer: ReactTestRenderer | undefined;
  let recover: ReturnType<typeof useTranscriptRecovery>['recoverMeeting'] | undefined;
  function Probe() {
    recover = useTranscriptRecovery().recoverMeeting;
    return null;
  }
  try {
    await act(async () => { renderer = create(<Probe />); });
    await act(async () => {
      expect(await recover!('interrupted')).toMatchObject({ success: true, audioOnly: true, meetingId: 'saved-test' });
    });
    expect(operations).toEqual(['recover_audio_from_checkpoints', 'save-meeting', 'mark-saved', 'cleanup_checkpoints']);

    operations.length = 0;
    audioStatus = 'failed';
    await act(async () => {
      await expect(recover!('interrupted')).rejects.toThrow('checkpoints are still available to retry');
    });
    expect(operations).toEqual(['recover_audio_from_checkpoints']);

    operations.length = 0;
    hasTranscript = true;
    await act(async () => {
      expect(await recover!('interrupted')).toMatchObject({ success: true, audioOnly: false, meetingId: 'saved-test' });
    });
    expect(operations).toEqual(['recover_audio_from_checkpoints', 'save-meeting', 'mark-saved']);

    operations.length = 0;
    audioStatus = 'success';
    transcriptReadFailed = true;
    await act(async () => {
      await expect(recover!('interrupted')).rejects.toThrow('Could not read the saved transcript');
    });
    expect(operations).toEqual([]);
  } finally {
    if (renderer) await act(async () => renderer!.unmount());
  }
});
