import { expect, spyOn, test } from 'bun:test';
import * as tauri from '@tauri-apps/api/core';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import { useTranscriptRecovery } from '../../src/hooks/useTranscriptRecovery';
import { indexedDBService } from '../../src/services/indexedDBService';
import { storageService } from '../../src/services/storageService';

test('MLX save sends a native receipt instead of resubmitting transcript text', async () => {
  const invoke = spyOn(tauri, 'invoke').mockImplementation(async <T,>(): Promise<T> => (
    { meeting_id: 'final-meeting' } as T
  ));
  try {
    const result = await storageService.saveMlxFinalMeeting('Final', '/synthetic/final', 'native-receipt', true);
    expect(result).toEqual({ meeting_id: 'final-meeting' });
    expect(invoke).toHaveBeenCalledWith('api_save_transcript', {
      meetingTitle: 'Final', folderPath: '/synthetic/final', transcripts: [], mlxFinalReceipt: 'native-receipt', titleFromGoogle: true,
    });
  } finally {
    invoke.mockRestore();
  }
});

test('recovery retains the recording folder link but does not replace its native transcript', async () => {
  const meetingId = 'interrupted-meeting';
  const folderPath = '/synthetic/recording';
  const title = 'Interrupted meeting';
  const timestamp = '2026-11-29T00:00:00Z';
  const invoke = spyOn(tauri, 'invoke').mockImplementation(async <T,>(command: string): Promise<T> => {
    if (command === 'recover_audio_from_checkpoints') return { status: 'none' } as T;
    if (command === 'api_save_transcript') return { meeting_id: 'recovered-meeting' } as T;
    if (command === 'cleanup_checkpoints') return undefined as T;
    throw new Error(`Unexpected command: ${command}`);
  });
  const metadata = spyOn(indexedDBService, 'getMeetingMetadata').mockResolvedValue({
    meetingId, title, folderPath, startTime: 0, lastUpdated: 0,
    transcriptCount: 1, savedToSQLite: false, titleFromGoogle: true,
  });
  const transcripts = spyOn(indexedDBService, 'getTranscripts').mockResolvedValue([{
    meetingId, id: 42, sequenceId: 7, text: 'post gres shipped', timestamp, confidence: 0.875, storedAt: 0,
  }]);
  const markSaved = spyOn(indexedDBService, 'markMeetingSaved').mockResolvedValue(undefined);
  let recovery!: ReturnType<typeof useTranscriptRecovery>;
  let renderer: ReactTestRenderer | undefined;
  function Harness() {
    recovery = useTranscriptRecovery();
    return null;
  }

  try {
    await act(async () => { renderer = create(<Harness />); });
    await act(async () => {
      const result = await recovery.recoverMeeting(meetingId);
      expect(result).toMatchObject({ success: true, meetingId: 'recovered-meeting' });
    });
    expect(invoke).toHaveBeenCalledWith('api_save_transcript', expect.objectContaining({
      meetingTitle: title,
      folderPath,
      folderTranscriptMode: 'preserve',
      titleFromGoogle: true,
      transcripts: [expect.objectContaining({ id: '42', sequence_id: 7, text: 'post gres shipped', timestamp })],
    }));
    expect(markSaved).toHaveBeenCalledWith(meetingId);
  } finally {
    await act(async () => { renderer?.unmount(); });
    markSaved.mockRestore();
    transcripts.mockRestore();
    metadata.mockRestore();
    invoke.mockRestore();
  }
});
