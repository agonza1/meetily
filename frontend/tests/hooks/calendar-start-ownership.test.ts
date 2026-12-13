import { expect, spyOn, test } from 'bun:test';
import * as tauri from '@tauri-apps/api/core';
import { isRecordingStartPending, recordingService } from '../../src/services/recordingService';

test('rejecting one start does not clear another pending start or poison later stops', async () => {
  let finish!: () => void;
  const start = spyOn(tauri, 'invoke')
    .mockImplementationOnce(() => new Promise(resolve => { finish = () => resolve(undefined as never); }))
    .mockRejectedValueOnce(new Error('Already recording'));
  try {
    const first = recordingService.startRecording();
    expect(isRecordingStartPending()).toBe(true);
    await expect(recordingService.startRecording()).rejects.toThrow('Already recording');
    expect(isRecordingStartPending()).toBe(true);
    finish();
    await first;
    expect(isRecordingStartPending()).toBe(false);
  } finally {
    start.mockRestore();
  }
});
