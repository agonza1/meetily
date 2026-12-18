import { expect, spyOn, test } from 'bun:test';
import React from 'react';
import { act, create, type ReactTestRenderer } from 'react-test-renderer';
import * as tauri from '@tauri-apps/api/core';
import { GoogleCalendarSettings } from '../../src/components/GoogleCalendarSettings';

test.each([false, true])('Calendar connects only by action, saves multiple calendars, and disconnects offline (onboarding = %s)', async onboarding => {
  const oldPlatform = Object.getOwnPropertyDescriptor(navigator, 'platform');
  Object.defineProperty(navigator, 'platform', { configurable: true, value: 'MacIntel' });
  const desktop = spyOn(tauri, 'isTauri').mockReturnValue(true);
  const disconnected = { configured: true, connected: false, cleanupPending: false, selected: [], calendars: [], enabled: false };
  const connected = {
    ...disconnected, connected: true, account: 'primary@example.test',
    calendars: [
      { id: 'primary@example.test', summary: 'Primary calendar', primary: true },
      { id: 'shared@example.test', summary: 'Shared calendar', primary: false },
    ],
  };
  let current: typeof disconnected | typeof connected = disconnected;
  let failCleanup = true;
  let approveConsent: (() => void) | undefined;
  const invoke = spyOn(tauri, 'invoke').mockImplementation(async <T,>(command: string): Promise<T> => {
    switch (command) {
      case 'google_calendar_status': return current as T;
      case 'google_calendar_connect':
        return new Promise<T>(resolve => {
          approveConsent = () => { current = connected; resolve(current as T); };
        });
      case 'google_calendar_select': return undefined as T;
      case 'google_calendar_disconnect':
        if (failCleanup) {
          failCleanup = false;
          current = { ...disconnected, cleanupPending: true };
          throw 'Could not delete credential';
        }
        current = disconnected;
        return false as T;
      default: throw new Error(`Unexpected command: ${command}`);
    }
  });
  const busyChanges: boolean[] = [];
  let renderer: ReactTestRenderer | undefined;
  try {
    await act(async () => {
      renderer = create(<GoogleCalendarSettings onboarding={onboarding} onBusyChange={busy => busyChanges.push(busy)} />);
    });
    const root = renderer!.root;
    const click = async (label: string) => {
      const button = root.findAllByType('button').find(node => node.children.includes(label));
      expect(button).toBeDefined();
      await act(async () => { button!.props.onClick(); });
    };
    expect(invoke.mock.calls.map(([command]) => command)).toEqual(['google_calendar_status']);
    expect(busyChanges).toEqual([]);
    expect(root.findByType('h4').children.join('')).toBe(onboarding ? 'Google Calendar (optional)' : 'Google Calendar');
    await click('Connect Google Calendar');
    expect(busyChanges).toEqual([true]);
    const consent = 'Approve read-only Calendar access in your browser, then return to Meetily.';
    expect(root.findByProps({ role: 'status' }).children).toEqual([consent]);
    expect(root.findAllByType('input')).toHaveLength(0);
    expect(approveConsent).toBeDefined();
    await act(async () => approveConsent!());
    expect(root.findAllByProps({ role: 'status' })).toHaveLength(0);
    expect(busyChanges).toEqual([true, false]);
    const [primary, shared] = root.findAllByType('input').filter(node => node.props.onChange);
    await act(async () => primary.props.onChange({ currentTarget: { checked: true } }));
    await act(async () => shared.props.onChange({ currentTarget: { checked: true } }));
    expect(invoke).toHaveBeenLastCalledWith('google_calendar_select', {
      enabled: false, selected: ['primary@example.test', 'shared@example.test'],
    });
    await click('Disconnect');
    expect(root.findAllByType('input')).toHaveLength(0);
    await click('Retry removing credential');
    expect(JSON.stringify(renderer!.toJSON())).toContain('Disconnected locally');
  } finally {
    await act(async () => { renderer?.unmount(); });
    invoke.mockRestore();
    desktop.mockRestore();
    if (oldPlatform) Object.defineProperty(navigator, 'platform', oldPlatform);
    else Reflect.deleteProperty(navigator, 'platform');
  }
});

test('Calendar restores Keychain access on demand and only offers Google reconnect for a rejected grant', async () => {
  const oldPlatform = Object.getOwnPropertyDescriptor(navigator, 'platform');
  Object.defineProperty(navigator, 'platform', { configurable: true, value: 'MacIntel' });
  const desktop = spyOn(tauri, 'isTauri').mockReturnValue(true);
  const connected = {
    configured: true, connected: true, cleanupPending: false, enabled: true,
    account: 'primary@example.test', selected: ['primary@example.test', 'shared@example.test'],
    calendars: [
      { id: 'primary@example.test', summary: 'Primary calendar', primary: true },
      { id: 'shared@example.test', summary: 'Shared calendar', primary: false },
    ],
  };
  let current = {
    ...connected,
    calendars: [],
    problem: 'Google Calendar could not be reached. Try again later.',
    recovery: null as 'keychain' | 'reconnect' | null,
  };
  const invoke = spyOn(tauri, 'invoke').mockImplementation(async <T,>(command: string): Promise<T> => {
    if (command === 'google_calendar_status') return current as T;
    if (command === 'google_calendar_restore_keychain') return connected as T;
    throw new Error(`Unexpected command: ${command}`);
  });
  let renderer: ReactTestRenderer | undefined;
  try {
    await act(async () => { renderer = create(<GoogleCalendarSettings />); });
    const button = (label: string) => renderer!.root.findAllByType('button')
      .find(node => node.children.includes(label));
    const click = async (label: string) => {
      const target = button(label);
      expect(target).toBeDefined();
      await act(async () => { target!.props.onClick(); });
    };
    expect(invoke.mock.calls.map(([command]) => command)).toEqual(['google_calendar_status']);
    expect(button('Reconnect Google Calendar')).toBeUndefined();
    expect(button('Restore Calendar access')).toBeUndefined();

    current = { ...current, problem: 'Allow this build to use the saved connection.', recovery: 'keychain' };
    await click('Recheck');
    await click('Restore Calendar access');
    expect(invoke.mock.calls.map(([command]) => command)).toEqual([
      'google_calendar_status', 'google_calendar_status', 'google_calendar_restore_keychain',
    ]);
    expect(renderer!.root.findAllByType('input').filter(node => node.props.checked)).toHaveLength(2);
    expect(button('Reconnect Google Calendar')).toBeUndefined();

    current = { ...current, problem: 'Google Calendar access expired.', recovery: 'reconnect' };
    await click('Recheck');
    expect(button('Reconnect Google Calendar')).toBeDefined();
    expect(button('Restore Calendar access')).toBeUndefined();
  } finally {
    await act(async () => { renderer?.unmount(); });
    invoke.mockRestore();
    desktop.mockRestore();
    if (oldPlatform) Object.defineProperty(navigator, 'platform', oldPlatform);
    else Reflect.deleteProperty(navigator, 'platform');
  }
});
