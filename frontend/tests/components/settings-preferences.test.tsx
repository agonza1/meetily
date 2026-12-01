import React from 'react';
import { afterAll, afterEach, expect, mock, test } from 'bun:test';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import type { NotificationSettings } from '../../src/contexts/ConfigContext';

const modules = [
  '@tauri-apps/api/core', '@tauri-apps/plugin-store', 'sonner',
  '../../src/contexts/ConfigContext', '../../src/contexts/RecordingStateContext',
  '../../src/lib/analytics', '../../src/components/AnalyticsConsentSwitch',
  '../../src/components/DeviceSelection', '../../src/components/NativeCallSettings',
];
const originals = await Promise.all(modules.map(async path => [path, { ...await import(path) }] as const));
afterAll(() => { for (const [path, exports] of originals) mock.module(path, () => exports); });

let notificationSettings: NotificationSettings | null = null;
const loadPreferences = mock(async () => {});
const updateNotificationSettings = mock(async (settings: NotificationSettings) => { notificationSettings = settings; });
const setSelectedDevices = mock(() => {});
const toastError = mock(() => {});
const toastSuccess = mock(() => {});
let storedRecording = {
  device_selection_version: [1, 1], auto_save: true, file_format: 'mp4', save_folder: '/synthetic',
  preferred_mic_device: 'Test microphone', preferred_system_device: null, system_audio_backend: 'coreaudio',
};
let rejectWrite = false;
let rejectRecordingRead = false;
const invoke = mock(async (command: string, args?: { preferences: typeof storedRecording }) => {
  if (command === 'get_recording_preferences') {
    if (rejectRecordingRead) throw new Error('Synthetic readback failure');
    return { ...storedRecording };
  }
  if (command === 'set_recording_preferences') {
    if (rejectWrite) throw new Error('Synthetic disk failure');
    storedRecording = args!.preferences;
    rejectRecordingRead = true;
    return { ...storedRecording };
  }
});
let cachedReminder: boolean | undefined = true;
const store = {
  get: async () => cachedReminder,
  set: async (_key: string, value: boolean) => { cachedReminder = value; },
  delete: async () => { cachedReminder = undefined; },
  save: async () => { if (rejectWrite) throw new Error('Synthetic disk failure'); },
};
mock.module('@tauri-apps/api/core', () => ({ invoke }));
mock.module('@tauri-apps/plugin-store', () => ({ Store: { load: async () => store } }));
mock.module('sonner', () => ({ toast: { error: toastError, success: toastSuccess } }));
mock.module('../../src/contexts/ConfigContext', () => ({ useConfig: () => ({
  notificationSettings, loadPreferences, updateNotificationSettings, setSelectedDevices,
}) }));
mock.module('../../src/contexts/RecordingStateContext', () => ({ useRecordingState: () => ({ isRecording: false }) }));
mock.module('../../src/lib/analytics', () => ({ default: { track: async () => {} } }));
mock.module('../../src/components/AnalyticsConsentSwitch', () => ({ default: () => null }));
mock.module('../../src/components/DeviceSelection', () => ({ DeviceSelection: () => null }));
mock.module('../../src/components/NativeCallSettings', () => ({ NativeCallPreferences: () => null }));

const { PreferenceSettings } = await import('../../src/components/PreferenceSettings');
const { RecordingSettings } = await import('../../src/components/RecordingSettings');
let renderer: ReactTestRenderer;
const mount = async (element: React.ReactElement) => {
  await act(async () => { renderer = create(element); });
};
const switchByLabel = (label: string) => renderer.root.findAllByType('button')
  .find(button => button.props['aria-label'] === label)!;
const toggle = (label: string) => act(async () => switchByLabel(label).props.onClick({
  defaultPrevented: false, stopPropagation() {}, isPropagationStopped: () => false,
}));
afterEach(async () => {
  await act(async () => renderer.unmount());
  rejectWrite = false;
  rejectRecordingRead = false;
  toastError.mockClear();
  toastSuccess.mockClear();
});

test('opening General preserves stored notification choices until a user changes them', async () => {
  notificationSettings = null;
  await mount(<PreferenceSettings />);
  expect(switchByLabel('Meeting notifications').props.disabled).toBe(true);
  expect(loadPreferences).toHaveBeenCalledTimes(1);
  await act(async () => renderer.root.findAllByType('button').find(button => button.props.children === 'Retry')!.props.onClick());
  expect(loadPreferences).toHaveBeenCalledTimes(2);
  notificationSettings = { notification_preferences: {
    show_recording_started: true, show_recording_stopped: false,
  } } as NotificationSettings;
  await act(async () => renderer.update(<PreferenceSettings />));
  expect(updateNotificationSettings).not.toHaveBeenCalled();
  await toggle('Meeting notifications');
  expect(updateNotificationSettings).toHaveBeenCalledTimes(1);
  expect(notificationSettings.notification_preferences.show_recording_stopped).toBe(true);
  expect(toastSuccess).toHaveBeenCalledWith('Preference saved');
});

test('recording preferences preserve recent settings and show the value saved on remount', async () => {
  await mount(<RecordingSettings />);
  storedRecording = { ...storedRecording, system_audio_backend: 'screencapturekit' };
  rejectWrite = true;
  await toggle('Save audio recordings');
  expect(switchByLabel('Save audio recordings').props['aria-checked']).toBe(true);
  expect(toastError).toHaveBeenCalled();
  rejectWrite = false;
  toastError.mockClear();
  await toggle('Save audio recordings');
  expect(toastError).not.toHaveBeenCalled();
  expect(setSelectedDevices).toHaveBeenLastCalledWith({ micDevice: 'Test microphone', systemDevice: null });
  expect(switchByLabel('Save audio recordings').props['aria-checked']).toBe(false);
  expect(storedRecording.system_audio_backend).toBe('screencapturekit');
  await act(async () => renderer.unmount());
  rejectRecordingRead = false;
  await mount(<RecordingSettings />);
  expect(switchByLabel('Save audio recordings').props['aria-checked']).toBe(false);
});

test('a failed reminder save preserves the cached and visible value', async () => {
  await mount(<RecordingSettings />);
  rejectWrite = true;
  await toggle('Recording start notification');
  expect(cachedReminder).toBe(true);
  expect(switchByLabel('Recording start notification').props['aria-checked']).toBe(true);
  expect(toastError).toHaveBeenCalled();
});
